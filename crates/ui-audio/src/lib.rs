//! Audio waveform / spectrum panel (`egui 0.37`) built on [`audio_peaks`], [`audio_view`],
//! [`timing_controller`], [`karaoke_timing`], and [`theme::Palette`].
//!
//! Mirrors Aegisub 3.2.2 / 3.5.1 `src/audio_display.cpp` & `src/audio_box.cpp`:
//! - Dark top time ruler with Aegisub labels (`0:05:12`, then `13`, `14`, ...).
//! - Waveform or Aegisub spectrum palette (dark blue background, cyan/white energy) rendered into
//!   a cached [`egui::TextureHandle`] with strict dirty-key tracking (0 re-uploads when idle).
//! - Dark horizontal scrollbar under the waveform/spectrum with a draggable blue thumb.
//! - Right-hand 3 aligned vertical sliders (H-zoom, V-zoom, Volume) with blue thumbs + pink/red
//!   `Link` toggle button directly below them.
//! - ~20 coloured 16×16 Aegisub audio toolbar icons & toggles (prev/next line, play selection,
//!   play line, stop, play before/after start, first/last 500 ms, play to end, commit ✓, go to
//!   next, lead-in/out, auto-commit, auto-next, auto-scroll, spectrum, karaoke, timing options).

#![forbid(unsafe_code)]
#![allow(clippy::cast_precision_loss)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use audio_peaks::PeakBucket;
use audio_view::{
    AudioFrameInput, AudioFrameLayout, AudioViewport, ColorRole, HitTarget, TimelineMarkerIndex,
    build_frame_layout, compute_ruler_ticks,
};
use egui::{
    Align2, Color32, ColorImage, FontId, Galley, Pos2, Rect, Sense, Stroke, TextureHandle,
    TextureOptions, Ui, Vec2,
};
use i18n_catalog::Catalog;
pub use karaoke_timing::KaraokeTimingController;
pub use spectrum::TilePcmReader;
pub mod gpu_spectrum;
mod spectrum_worker;
pub use gpu_spectrum::{GpuTileDraw, SpectrumGpuCallback};
pub use spectrum::SpectrumFreqScale;
use spectrum::{ColorLut, RealtimeSpectrumRenderer, SpectrumColorScheme, SpectrumViewportSpec};
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::ops::Range;
use std::sync::Arc;
use theme::{Palette, Rgba8};
use timing_controller::{
    DialogueTimingController, DragTarget, PlayRangeKind, TimeRangeMs, threshold_ms_from_px,
};
use ui_theme::{rgba, snap_px};

/// Trait supplying waveform peak columns (and optional mono PCM samples for the real FFT
/// spectrogram) for a requested `[start_ms, end_ms]` range into caller-owned buffers, and
/// optionally pre-rendered STFT spectrum pixels.
pub trait AudioColumnProvider {
    /// Total audio duration in milliseconds.
    fn duration_ms(&self) -> i64;
    /// Populates `out` with `width_px` [`PeakBucket`]s covering `[start_ms, end_ms]`.
    fn query_columns_into(
        &self,
        start_ms: i64,
        end_ms: i64,
        width_px: usize,
        out: &mut Vec<PeakBucket>,
    );
    /// Optional spectrum renderer writing `width_px * height_px` row-major [`Color32`] pixels
    /// for `[start_ms, end_ms]` into `out`. Returns `true` if filled, else falls back to peaks.
    fn render_spectrum_into(
        &self,
        _start_ms: i64,
        _end_ms: i64,
        _width_px: usize,
        _height_px: usize,
        _palette: &Palette,
        _out: &mut Vec<Color32>,
    ) -> bool {
        false
    }
    /// Sample rate in Hz (`0` when raw PCM is unavailable, falling back to the provider's own
    /// spectrum renderer / peak columns).
    fn sample_rate(&self) -> u32 {
        0
    }
    /// Optional PCM source for off-thread spectrum refresh.
    fn background_spectrum(&self) -> Option<&TilePcmReader> {
        None
    }
    /// Gives the decoder the center of a newly requested spectrum viewport.
    fn request_spectrum_audio(&self, _center_ms: i64) {}
    /// Reads up to `count` mono `i16` PCM samples starting at `start_sample` into `out`.
    fn read_mono_i16(&self, _start_sample: usize, _count: usize, out: &mut Vec<i16>) {
        out.clear();
    }
}

/// Action emitted by the audio panel toolbar or mouse interactions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioPanelAction {
    PrevLine,
    NextLine,
    Play(PlayRangeKind),
    PlayToEnd,
    Stop,
    Commit,
    CommitAndNext,
    AddLeadIn,
    AddLeadOut,
    OpenTimingOptions,
    SelectionChanged(TimeRangeMs),
    PlayRange(TimeRangeMs),
    KaraokeCommit,
    KaraokeCancel,
}

/// Active magnetic snap target shown while dragging a timing boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SnapHint {
    pub time_ms: i64,
    pub is_keyframe: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TextureCacheKey {
    start_ms: i64,
    end_ms: i64,
    width_px: usize,
    height_px: usize,
    sample_rate: u32,
    spectrum_mode: bool,
    freq_scale: SpectrumFreqScale,
    v_zoom_bits: u32,
    ms_per_px_bits: u64,
    palette_rev: u64,
}

/// Baked ruler tick texture cache key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RulerCacheKey {
    start_ms: i64,
    end_ms: i64,
    phys_w: usize,
    phys_h: usize,
    palette_rev: u64,
    ppp_bits: u32,
}

/// Ruler label cache key; `generation` is the [`ui_theme::GalleyEpoch`] generation so labels laid
/// out before an atlas reset are never reused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RulerLabelKey {
    start_ms: i64,
    end_ms: i64,
    ms_per_px_bits: u64,
    width_bits: u32,
    ppp_bits: u32,
    generation: u64,
}

/// Persistent UI state + cached waveform texture + reusable scratch buffers for the audio panel.
#[allow(clippy::struct_excessive_bools)]
pub struct AudioPanelState {
    pub viewport: AudioViewport,
    pub spectrum_mode: bool,
    pub spectrum_freq_scale: SpectrumFreqScale,
    pub karaoke_mode: bool,
    pub auto_commit: bool,
    pub auto_next: bool,
    pub auto_scroll: bool,
    pub auto_snap_keyframes: bool,
    pub snap_to_lines: bool,
    pub snap_distance_px: f32,
    pub h_zoom: f32,
    pub v_zoom: f32,
    pub volume: f32,
    pub link_zoom_volume: bool,
    pub play_cursor_ms: Option<i64>,
    pub user_scrolled_during_playback: bool,
    pub video_marker_ms: Option<i64>,
    pub active_selection: TimeRangeMs,
    pub inactive_spans: Vec<TimeRangeMs>,
    pub dragging: Option<DragTarget>,
    pub karaoke_dragging_boundary: Option<usize>,
    pub active_snap_hint: Option<SnapHint>,
    /// Keyframe timestamp (ms) that `active_selection.start_ms` snapped to during click/drag, if any.
    pub start_snapped_keyframe_ms: Option<i64>,
    /// Keyframe timestamp (ms) that `active_selection.end_ms` snapped to during click/drag, if any.
    pub end_snapped_keyframe_ms: Option<i64>,
    // Cached GPU texture + dirty key + ring-buffer head (0 re-uploads when unchanged,
    // partial-strip set_partial on horizontal scroll instead of full-buffer clone).
    texture: Option<TextureHandle>,
    cache_key: Option<TextureCacheKey>,
    ring_head: usize,
    texture_uploads: u64,
    // Cached physical-resolution time ruler tick texture (0 per-frame tick line segments).
    ruler_texture: Option<TextureHandle>,
    ruler_cache_key: Option<RulerCacheKey>,
    ruler_pixel_buf: Vec<Color32>,
    // Reusable scratch buffers (0 heap allocations in steady state).
    columns_buf: Vec<PeakBucket>,
    partial_columns_buf: Vec<PeakBucket>,
    prev_columns_buf: Vec<PeakBucket>,
    /// Bounded LRU of fixed-width (`PEAK_TILE_COLS`) peak tiles keyed by `(ms_per_px_bits, tile_idx)`
    /// so waveform jumps reuse previously computed peaks instead of rescanning PCM.
    peak_tile_cache: VecDeque<((u64, i64), Vec<PeakBucket>)>,
    peak_tile_scratch: Vec<PeakBucket>,
    waveform_bg_lut: Vec<Color32>,
    pixel_buf: Vec<Color32>,
    partial_pixel_buf: Vec<Color32>,
    spectrum_renderer: RealtimeSpectrumRenderer,
    pub gpu_tile_lru: spectrum::TiledSpectrumLru,
    pub gpu_tile_worker: spectrum::AsyncSpectrumTileWorker,
    pub use_gpu_spectrum: bool,
    /// Last `(duration_ms, zoom_bucket)` queued for whole-file background tile precompute.
    bg_precompute_key: Option<(i64, u8)>,
    spectrum_lut: Option<(u64, ColorLut)>,
    spectrum_rgba_buf: Vec<Rgba8>,
    spectrum_resample_scratch: Vec<Color32>,
    spectrum_col_map: Vec<usize>,
    /// Next column index to refine incrementally after a zoom or jump (`usize::MAX` = complete).
    spectrum_refine_cursor: usize,
    needs_spectrum_calibration: bool,
    spectrum_worker: spectrum_worker::SpectrumWorker,
    frame_layout: AudioFrameLayout,
    ruler_buf: String,
    last_computed_columns: usize,
    total_computed_columns: u64,
    galley_epoch: ui_theme::GalleyEpoch,
    ruler_key: Option<RulerLabelKey>,
    ruler_ticks: Vec<(f32, Arc<Galley>)>,
    ruler_sec_galleys: Vec<Option<Arc<Galley>>>,
    ruler_sec_key: (Color32, u64),
    freq_scale_galleys: [Option<Arc<Galley>>; 3],
    freq_scale_galley_key: (Color32, u64),
}

impl Default for AudioPanelState {
    fn default() -> Self {
        Self::new(60_000)
    }
}

impl AudioPanelState {
    /// Clears all cached GPU spectrum tiles and cancels any pending background tile jobs.
    pub fn clear_gpu_tiles(&mut self) {
        self.gpu_tile_worker.cancel_pending();
        self.gpu_tile_lru.clear();
        self.bg_precompute_key = None;
    }

    /// Starts low-priority background precomputation of all spectrum tiles for the current zoom
    /// bucket across the whole audio file (`0..duration_ms`). Cancels stale jobs on bucket change.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    pub fn ensure_background_tile_precompute(
        &mut self,
        duration_ms: i64,
        sample_rate: u32,
        reader: &spectrum::TilePcmReader,
    ) {
        if duration_ms <= 0 || sample_rate == 0 {
            return;
        }
        let bucket = spectrum::zoom_bucket_for(self.viewport.ms_per_px, sample_rate);
        if self.bg_precompute_key == Some((duration_ms, bucket)) {
            return;
        }
        self.gpu_tile_worker.cancel_pending();
        self.bg_precompute_key = Some((duration_ms, bucket));
        let hop = spectrum::hop_samples_for_bucket(bucket) as f64;
        let tile_ms = (spectrum::GPU_TILE_COLS as f64 * hop * 1_000.0) / f64::from(sample_rate);
        if tile_ms <= 0.0 {
            return;
        }
        let total_tiles = ((duration_ms as f64) / tile_ms).ceil() as u32;
        let max_tiles = total_tiles.min(512);
        for tidx in 0..max_tiles {
            let key = spectrum::GpuTileKey {
                zoom_bucket: bucket,
                tile_idx: tidx,
            };
            if self.gpu_tile_lru.get(key).is_none() {
                self.gpu_tile_worker.request_background_tile(
                    key,
                    sample_rate,
                    std::sync::Arc::clone(reader),
                );
            }
        }
    }

    /// Requests high-priority spectrum tiles covering `[start_ms, end_ms]` for the active zoom
    /// bucket (used to prefetch tiles around the previous/next subtitle lines).
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    pub fn prefetch_tiles_for_range(
        &mut self,
        start_ms: i64,
        end_ms: i64,
        sample_rate: u32,
        reader: &spectrum::TilePcmReader,
    ) {
        if sample_rate == 0 || end_ms <= start_ms {
            return;
        }
        let bucket = spectrum::zoom_bucket_for(self.viewport.ms_per_px, sample_rate);
        let hop = spectrum::hop_samples_for_bucket(bucket) as f64;
        let tile_ms = (spectrum::GPU_TILE_COLS as f64 * hop * 1_000.0) / f64::from(sample_rate);
        if tile_ms <= 0.0 {
            return;
        }
        let t0 = ((start_ms.max(0) as f64) / tile_ms).floor() as u32;
        let t1 = ((end_ms.max(0) as f64) / tile_ms).floor() as u32;
        for tidx in t0..=t1.min(t0.saturating_add(4)) {
            let key = spectrum::GpuTileKey {
                zoom_bucket: bucket,
                tile_idx: tidx,
            };
            if self.gpu_tile_lru.get(key).is_none() {
                self.gpu_tile_worker
                    .request_tile(key, sample_rate, std::sync::Arc::clone(reader));
            }
        }
    }
    /// Drops the cached waveform/spectrum texture so the next frame re-queries the provider
    /// (call when more decoded audio became available for the already visible range).
    pub fn invalidate_texture(&mut self) {
        self.cache_key = None;
        self.spectrum_refine_cursor = usize::MAX;
        self.spectrum_worker.invalidate();
        self.peak_tile_cache.clear();
        self.prev_columns_buf.clear();
        self.spectrum_renderer.reset_calibration();
        self.needs_spectrum_calibration = true;
    }

    /// Invalidates the waveform tiles and any visible spectrum that intersects new PCM.
    pub fn invalidate_decoded_range(&mut self, start_ms: i64, end_ms: i64) {
        let visible = self.viewport.visible_range_ms();
        if self.spectrum_mode && (end_ms <= visible.start_ms || start_ms >= visible.end_ms) {
            self.peak_tile_cache.clear();
        } else {
            self.invalidate_texture();
        }
    }

    fn show_background_spectrum(
        &mut self,
        ui: &Ui,
        key: TextureCacheKey,
        provider: &dyn AudioColumnProvider,
        reader: &TilePcmReader,
        palette: &Palette,
    ) {
        self.last_computed_columns = 0;
        if let Some(result) = self.spectrum_worker.poll(key) {
            self.ring_head = 0;
            self.last_computed_columns = key.width_px;
            self.total_computed_columns += key.width_px as u64;
            self.texture_uploads += 1;
            if let Some(texture) = &mut self.texture {
                texture.set(result.image, TextureOptions::NEAREST);
            } else {
                self.texture = Some(ui.ctx().load_texture(
                    "hlouis_audio_waveform",
                    result.image,
                    TextureOptions::NEAREST,
                ));
            }
            if result.current {
                self.cache_key = Some(key);
                self.needs_spectrum_calibration = false;
            }
        }
        if (self.cache_key == Some(key) && self.spectrum_worker.displays(key))
            || self.spectrum_worker.busy()
        {
            return;
        }
        provider.request_spectrum_audio(key.start_ms + (key.end_ms - key.start_ms) / 2);
        let spec = SpectrumViewportSpec {
            width_px: key.width_px,
            height_px: key.height_px,
            start_ms: key.start_ms,
            end_ms: key.end_ms,
            sample_rate: provider.sample_rate(),
            v_zoom: f32::from_bits(key.v_zoom_bits),
            freq_scale: key.freq_scale,
        };
        let job = spectrum_worker::Job {
            key,
            spec,
            reader: Arc::clone(reader),
            lut: ColorLut::build(SpectrumColorScheme::ThemePalette, palette),
            calibrate: self.needs_spectrum_calibration || self.texture.is_none(),
        };
        self.spectrum_worker.request(job, ui.ctx());
    }

    /// Creates an audio panel state initialized for `duration_ms`.
    #[must_use]
    pub fn new(duration_ms: i64) -> Self {
        Self {
            viewport: AudioViewport::new(800.0, 140.0, duration_ms.max(1_000)),
            spectrum_mode: true,
            spectrum_freq_scale: SpectrumFreqScale::Linear,
            karaoke_mode: false,
            auto_commit: false,
            auto_next: true,
            auto_scroll: true,
            auto_snap_keyframes: true,
            snap_to_lines: true,
            snap_distance_px: 10.0,
            // Matches the viewport default of 10 ms/px through `ms_per_px = 12 / h_zoom`.
            h_zoom: 3.2,
            v_zoom: 1.4,
            volume: 1.2,
            link_zoom_volume: true,
            play_cursor_ms: None,
            user_scrolled_during_playback: false,
            video_marker_ms: None,
            active_selection: TimeRangeMs {
                start_ms: 0,
                end_ms: 2_000,
            },
            inactive_spans: Vec::with_capacity(4),
            dragging: None,
            karaoke_dragging_boundary: None,
            active_snap_hint: None,
            start_snapped_keyframe_ms: None,
            end_snapped_keyframe_ms: None,
            texture: None,
            cache_key: None,
            ring_head: 0,
            texture_uploads: 0,
            ruler_texture: None,
            ruler_cache_key: None,
            ruler_pixel_buf: Vec::with_capacity(2048 * 32),
            columns_buf: Vec::with_capacity(2048),
            partial_columns_buf: Vec::with_capacity(256),
            prev_columns_buf: Vec::with_capacity(2048),
            peak_tile_cache: VecDeque::with_capacity(64),
            peak_tile_scratch: Vec::with_capacity(128),
            waveform_bg_lut: Vec::with_capacity(256),
            pixel_buf: Vec::with_capacity(2048 * 160),
            partial_pixel_buf: Vec::with_capacity(256 * 160),
            spectrum_renderer: RealtimeSpectrumRenderer::new(512),
            gpu_tile_lru: spectrum::TiledSpectrumLru::default(),
            gpu_tile_worker: spectrum::AsyncSpectrumTileWorker::new(),
            use_gpu_spectrum: false,
            bg_precompute_key: None,
            spectrum_lut: None,
            spectrum_rgba_buf: Vec::with_capacity(2048 * 160),
            spectrum_resample_scratch: Vec::with_capacity(2048 * 160),
            spectrum_col_map: Vec::with_capacity(2048),
            spectrum_refine_cursor: usize::MAX,
            needs_spectrum_calibration: true,
            spectrum_worker: spectrum_worker::SpectrumWorker::default(),
            frame_layout: AudioFrameLayout::with_capacity(2048),
            ruler_buf: String::with_capacity(16),
            last_computed_columns: 0,
            total_computed_columns: 0,
            galley_epoch: ui_theme::GalleyEpoch::default(),
            ruler_key: None,
            ruler_ticks: Vec::with_capacity(32),
            ruler_sec_galleys: vec![None; 60],
            ruler_sec_key: (Color32::TRANSPARENT, 0),
            freq_scale_galleys: std::array::from_fn(|_| None),
            freq_scale_galley_key: (Color32::TRANSPARENT, 0),
        }
    }

    /// Number of texture uploads performed so far (0 on idle/unchanged frames).
    #[inline]
    #[must_use]
    pub const fn texture_uploads(&self) -> u64 {
        self.texture_uploads
    }

    /// Number of audio columns computed during the most recent frame (`0` on idle frames,
    /// `N` on an `N`-pixel horizontal scroll).
    #[inline]
    #[must_use]
    pub const fn last_computed_columns(&self) -> usize {
        self.last_computed_columns
    }

    /// Cumulative count of audio columns computed across all frames.
    #[inline]
    #[must_use]
    pub const fn total_computed_columns(&self) -> u64 {
        self.total_computed_columns
    }

    /// Queries `width_px` peak columns for `[start_ms, end_ms]` into `self.columns_buf` (or
    /// `self.partial_columns_buf` when `into_partial` is true), reusing aligned 128-column peak
    /// tiles across jumps and scrolls at the same `ms_per_px`.
    fn query_columns_cached(
        &mut self,
        provider: &dyn AudioColumnProvider,
        start_ms: i64,
        end_ms: i64,
        width_px: usize,
        into_partial: bool,
    ) {
        const PEAK_TILE_COLS: usize = 128;
        const PEAK_TILE_COLS_I64: i64 = 128;
        const MAX_PEAK_TILES: usize = 64;

        let ms_per_px = self.viewport.ms_per_px;
        let span_ms = (end_ms - start_ms).max(1) as f64;
        let col_ms = span_ms / (width_px.max(1) as f64);
        // Use tile cache only when column width matches viewport ms_per_px and range is non-negative.
        let can_tile = width_px > 0
            && start_ms >= 0
            && ms_per_px > 0.0
            && (col_ms - ms_per_px).abs() <= ms_per_px * 0.05;
        if !can_tile {
            let out = if into_partial {
                &mut self.partial_columns_buf
            } else {
                &mut self.columns_buf
            };
            provider.query_columns_into(start_ms, end_ms, width_px, out);
            return;
        }

        let zoom_bits = ms_per_px.to_bits();
        let tile_ms = (PEAK_TILE_COLS as f64) * ms_per_px;
        #[allow(clippy::cast_possible_truncation)]
        let first_col = ((start_ms as f64) / ms_per_px).floor() as i64;
        let last_col = first_col.saturating_add(i64::try_from(width_px).unwrap_or(0));
        let first_tile = first_col.div_euclid(PEAK_TILE_COLS_I64);
        let last_tile = (last_col - 1).div_euclid(PEAK_TILE_COLS_I64);

        // Ensure every tile covering the visible slice is cached.
        for tidx in first_tile..=last_tile {
            let key = (zoom_bits, tidx);
            if let Some(pos) = self.peak_tile_cache.iter().position(|(k, _)| *k == key) {
                if pos + 1 != self.peak_tile_cache.len()
                    && let Some(entry) = self.peak_tile_cache.remove(pos)
                {
                    self.peak_tile_cache.push_back(entry);
                }
            } else {
                #[allow(clippy::cast_possible_truncation)]
                let t_start = ((tidx as f64) * tile_ms).round() as i64;
                #[allow(clippy::cast_possible_truncation)]
                let t_end = (((tidx + 1) as f64) * tile_ms)
                    .round()
                    .max(t_start as f64 + 1.0) as i64;
                provider.query_columns_into(
                    t_start,
                    t_end,
                    PEAK_TILE_COLS,
                    &mut self.peak_tile_scratch,
                );
                if self.peak_tile_cache.len() >= MAX_PEAK_TILES {
                    self.peak_tile_cache.pop_front();
                }
                self.peak_tile_cache
                    .push_back((key, self.peak_tile_scratch.clone()));
            }
        }

        let out = if into_partial {
            &mut self.partial_columns_buf
        } else {
            &mut self.columns_buf
        };
        out.clear();
        out.reserve(width_px);
        for x in 0..width_px {
            let gcol = first_col.saturating_add(i64::try_from(x).unwrap_or(0));
            let tidx = gcol.div_euclid(PEAK_TILE_COLS_I64);
            #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
            let off = gcol.rem_euclid(PEAK_TILE_COLS_I64) as usize;
            let key = (zoom_bits, tidx);
            let bucket = self
                .peak_tile_cache
                .iter()
                .rev()
                .find(|(k, _)| *k == key)
                .and_then(|(_, cols)| cols.get(off).copied())
                .unwrap_or(PeakBucket {
                    min: 0,
                    max: 0,
                    rms: 0,
                });
            out.push(bucket);
        }
    }

    fn ensure_spectrum_lut(&mut self, palette: &Palette, palette_rev: u64) {
        if self
            .spectrum_lut
            .as_ref()
            .is_none_or(|(r, _)| *r != palette_rev)
        {
            let lut = ColorLut::build(SpectrumColorScheme::Perceptual, palette);
            self.spectrum_lut = Some((palette_rev, lut));
        }
    }

    /// Rasterizes the full `0..width_px` waveform or fallback spectrum into `self.pixel_buf`
    /// without allocating once sized.
    pub fn rasterize_columns(&mut self, width_px: usize, height_px: usize, palette: &Palette) {
        self.rasterize_columns_range(width_px, height_px, 0..width_px, palette);
    }

    /// Rasterizes only the columns in `col_range` into `self.pixel_buf` (anti-aliased min/max
    /// waveform with RMS layer, subtle vertical gradient, and clear zero line; or perceptual
    /// spectrum fallback when raw PCM is unavailable). Zero heap allocations once sized.
    #[allow(clippy::too_many_lines)]
    pub fn rasterize_columns_range(
        &mut self,
        width_px: usize,
        height_px: usize,
        col_range: Range<usize>,
        palette: &Palette,
    ) {
        let total = width_px.saturating_mul(height_px);
        let bg_base = if self.spectrum_mode {
            Color32::from_rgb(11, 15, 26)
        } else {
            rgba(palette.audio_bg)
        };
        if self.pixel_buf.len() != total {
            self.pixel_buf.resize(total, bg_base);
        }
        if width_px == 0 || height_px == 0 {
            return;
        }
        let c0 = col_range.start.min(width_px);
        let c1 = col_range.end.min(width_px);
        if c0 >= c1 {
            return;
        }

        let mid_y_idx = height_px / 2;
        let mid_y = (height_px as f32) * 0.5;
        let wave_peak = rgba(palette.audio_waveform);
        let wave_rms = brighten_color(wave_peak, 34);
        let zero_line_col = blend_color(bg_base, rgba(palette.border), 0.42);

        // Eye-comfort high-contrast stops matching the STFT spectrum palette.
        let stops: [Color32; 5] = [
            Color32::from_rgb(10, 18, 42),
            Color32::from_rgb(20, 68, 122),
            Color32::from_rgb(56, 182, 188),
            Color32::from_rgb(164, 232, 208),
            Color32::from_rgb(242, 244, 210),
        ];

        let max_y_f = (height_px - 1) as f32;
        let inv_mid = 1.0 / mid_y.max(1.0);

        if !self.spectrum_mode {
            self.waveform_bg_lut.clear();
            self.waveform_bg_lut.reserve(height_px);
            for y in 0..height_px {
                let dist = ((y as f32) - mid_y).abs() * inv_mid;
                #[allow(clippy::cast_possible_truncation)]
                let delta = (6.0 - dist * 12.0) as i16;
                self.waveform_bg_lut.push(if y == mid_y_idx {
                    zero_line_col
                } else {
                    shade_color(bg_base, delta)
                });
            }
        }

        for x in c0..c1 {
            let col = self.columns_buf.get(x).copied().unwrap_or(PeakBucket {
                min: 0,
                max: 0,
                rms: 0,
            });
            if self.spectrum_mode {
                for y in 0..height_px {
                    self.pixel_buf[y * width_px + x] = bg_base;
                }
                let max_f = f32::from(col.max) / 32_768.0;
                let min_f = f32::from(col.min) / 32_768.0;
                let amp = (max_f.abs().max(min_f.abs()) * self.v_zoom).clamp(0.0, 1.0);
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let bar_h = ((amp * (height_px as f32)) as usize).min(height_px);
                for dy in 0..bar_h {
                    let y = height_px - 1 - dy;
                    let t = (dy as f32) / (height_px.max(1) as f32);
                    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                    let stop_idx = ((t * 4.0) as usize).min(4);
                    self.pixel_buf[y * width_px + x] = stops[stop_idx];
                }
            } else {
                // Subtle vertical background gradient + clear horizontal zero line.
                for y in 0..height_px {
                    self.pixel_buf[y * width_px + x] = self.waveform_bg_lut[y];
                }

                // Anti-aliased min/max peak envelope (no horizontal smoothing so transients stay sharp).
                let max_f = (f32::from(col.max) / 32_768.0 * self.v_zoom).clamp(-1.0, 1.0);
                let min_f = (f32::from(col.min) / 32_768.0 * self.v_zoom).clamp(-1.0, 1.0);
                let y_hi = (mid_y - max_f * (mid_y - 1.0)).clamp(0.0, max_y_f);
                let y_lo = (mid_y - min_f * (mid_y - 1.0)).clamp(0.0, max_y_f);
                let y_top_f = y_hi.min(y_lo);
                let y_bot_f = y_hi.max(y_lo);

                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let top_i = (y_top_f.floor() as usize).min(height_px - 1);
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let bot_i = (y_bot_f.floor() as usize).min(height_px - 1);

                if top_i == bot_i {
                    let cov = (y_bot_f - y_top_f).clamp(0.35, 1.0);
                    let bg_px = self.pixel_buf[top_i * width_px + x];
                    self.pixel_buf[top_i * width_px + x] = blend_color(bg_px, wave_peak, cov);
                } else {
                    let top_cov = (1.0 - (y_top_f - top_i as f32)).clamp(0.0, 1.0);
                    let bot_cov = (y_bot_f - bot_i as f32).clamp(0.0, 1.0);
                    let bg_top = self.pixel_buf[top_i * width_px + x];
                    self.pixel_buf[top_i * width_px + x] = blend_color(bg_top, wave_peak, top_cov);
                    for y in (top_i + 1)..bot_i {
                        let dist = ((y as f32) - mid_y).abs() * inv_mid;
                        let col_y = blend_color(wave_peak, wave_rms, dist * 0.35);
                        self.pixel_buf[y * width_px + x] = col_y;
                    }
                    let bg_bot = self.pixel_buf[bot_i * width_px + x];
                    self.pixel_buf[bot_i * width_px + x] = blend_color(bg_bot, wave_peak, bot_cov);
                }

                // Inner RMS energy layer (brighter core with anti-aliased edges).
                let rms_f = (f32::from(col.rms) / 32_768.0 * self.v_zoom).clamp(0.0, 1.0);
                if rms_f > 0.002 {
                    let r_top_f = (mid_y - rms_f * (mid_y - 1.0)).clamp(0.0, max_y_f);
                    let r_bot_f = (mid_y + rms_f * (mid_y - 1.0)).clamp(0.0, max_y_f);
                    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                    let r_top = (r_top_f.floor() as usize).min(height_px - 1);
                    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                    let r_bot = (r_bot_f.floor() as usize).min(height_px - 1);
                    if r_top < r_bot {
                        let tc = (1.0 - (r_top_f - r_top as f32)).clamp(0.0, 1.0);
                        let bc = (r_bot_f - r_bot as f32).clamp(0.0, 1.0);
                        let p_top = self.pixel_buf[r_top * width_px + x];
                        self.pixel_buf[r_top * width_px + x] =
                            blend_color(p_top, wave_rms, tc * 0.85);
                        for y in (r_top + 1)..r_bot {
                            self.pixel_buf[y * width_px + x] = wave_rms;
                        }
                        let p_bot = self.pixel_buf[r_bot * width_px + x];
                        self.pixel_buf[r_bot * width_px + x] =
                            blend_color(p_bot, wave_rms, bc * 0.85);
                    }
                }
            }
        }
    }
}

/// Applies magnetic keyframe / neighbouring-line snapping to `raw_ms` unless `shift_held` is true.
#[must_use]
pub fn apply_snap(
    raw_ms: i64,
    shift_held: bool,
    state: &AudioPanelState,
    markers: &TimelineMarkerIndex,
) -> (i64, Option<SnapHint>) {
    if shift_held || (!state.auto_snap_keyframes && !state.snap_to_lines) {
        return (raw_ms, None);
    }
    let threshold_ms = threshold_ms_from_px(state.snap_distance_px, state.viewport.ms_per_px);
    if let Some((snapped_ms, is_keyframe)) = markers.snap_target(
        raw_ms,
        threshold_ms,
        state.auto_snap_keyframes,
        state.snap_to_lines,
    ) {
        (
            snapped_ms,
            Some(SnapHint {
                time_ms: snapped_ms,
                is_keyframe,
            }),
        )
    } else {
        (raw_ms, None)
    }
}

#[inline]
fn blend_color(bg: Color32, fg: Color32, alpha: f32) -> Color32 {
    let a = alpha.clamp(0.0, 1.0);
    let inv = 1.0 - a;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let r = (f32::from(bg.r()) * inv + f32::from(fg.r()) * a).clamp(0.0, 255.0) as u8;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let g = (f32::from(bg.g()) * inv + f32::from(fg.g()) * a).clamp(0.0, 255.0) as u8;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let b = (f32::from(bg.b()) * inv + f32::from(fg.b()) * a).clamp(0.0, 255.0) as u8;
    Color32::from_rgb(r, g, b)
}

#[inline]
fn shade_color(c: Color32, delta: i16) -> Color32 {
    let r = (i16::from(c.r()) + delta).clamp(0, 255);
    let g = (i16::from(c.g()) + delta).clamp(0, 255);
    let b = (i16::from(c.b()) + delta).clamp(0, 255);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    Color32::from_rgb(r as u8, g as u8, b as u8)
}

#[inline]
fn brighten_color(c: Color32, amount: u8) -> Color32 {
    Color32::from_rgb(
        c.r().saturating_add(amount),
        c.g().saturating_add(amount),
        c.b().saturating_add(amount),
    )
}

#[inline]
fn role_color(role: ColorRole, pal: &Palette) -> Color32 {
    match role {
        ColorRole::SelectionFill => {
            // Use `grid_bg` luminance to detect light theme consistently: dark spectra use a
            // translucent indigo-violet highlight; light spectra use a crisp low-alpha sky tint
            // so the spectrum contrast is never washed out by a lavender veil.
            let is_light =
                u16::from(pal.grid_bg.r) + u16::from(pal.grid_bg.g) + u16::from(pal.grid_bg.b)
                    > 384;
            if is_light {
                Color32::from_rgba_unmultiplied(45, 118, 224, 24)
            } else {
                Color32::from_rgba_unmultiplied(96, 68, 198, 102)
            }
        }
        ColorRole::VideoFrameArea => rgba(pal.audio_selection),
        ColorRole::InactiveFill => {
            let c = rgba(pal.audio_inactive);
            Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), 64)
        }
        ColorRole::InactiveBoundary => rgba(pal.audio_inactive),
        ColorRole::SelectionStartMarker => Color32::from_rgb(238, 72, 72),
        ColorRole::SelectionEndMarker => Color32::from_rgb(64, 148, 255),
        ColorRole::LineBoundary => rgba(pal.audio_line_boundary),
        // Bright pink/magenta keyframe line, clearly visible over waveform, spectrum, and selection
        // in Light, Dark, and EyeComfort themes.
        ColorRole::KeyframeLine => Color32::from_rgb(196, 68, 228),
        ColorRole::PlayCursor => rgba(pal.audio_play_cursor),
        ColorRole::VideoCursor => rgba(pal.audio_video_marker),
        ColorRole::KaraokeBoundary
        | ColorRole::KaraokeLabelBg
        | ColorRole::KaraokeLabelActiveBg => rgba(pal.audio_karaoke_label),
        ColorRole::WaveformPeak | ColorRole::WaveformRms => rgba(pal.audio_waveform),
    }
}

#[allow(clippy::too_many_arguments)]
fn ensure_ruler_texture(
    state: &mut AudioPanelState,
    ctx: &egui::Context,
    start_ms: i64,
    end_ms: i64,
    phys_w: usize,
    phys_h: usize,
    ppp: f32,
    palette: &Palette,
    palette_rev: u64,
) {
    let max_side = ctx.input(|i| i.max_texture_side).max(1);
    let phys_w = phys_w.min(max_side);
    let phys_h = phys_h.min(max_side);
    let key = RulerCacheKey {
        start_ms,
        end_ms,
        phys_w,
        phys_h,
        palette_rev,
        ppp_bits: ppp.to_bits(),
    };
    if state.ruler_cache_key == Some(key) && state.ruler_texture.is_some() {
        return;
    }

    let is_light =
        u16::from(palette.grid_bg.r) + u16::from(palette.grid_bg.g) + u16::from(palette.grid_bg.b)
            > 384;
    let bg = if is_light {
        Color32::from_rgb(22, 26, 34)
    } else {
        shade_color(rgba(palette.panel_bg), -8)
    };
    let border_col = Color32::from_rgb(104, 152, 214);
    let minor_col = Color32::from_rgb(112, 138, 174);
    let medium_col = Color32::from_rgb(142, 178, 224);
    let major_col = Color32::from_rgb(184, 212, 248);

    let total = phys_w.saturating_mul(phys_h);
    if state.ruler_pixel_buf.len() == total {
        state.ruler_pixel_buf.fill(bg);
    } else {
        state.ruler_pixel_buf.resize(total, bg);
    }

    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let tick_w = (ppp.round() as usize).clamp(1, 4);
    let span_ms = (end_ms - start_ms).max(1) as f64;
    let spec = compute_ruler_ticks(state.viewport.ms_per_px);

    // Bottom horizontal baseline.
    let base_y0 = phys_h.saturating_sub(tick_w);
    for y in base_y0..phys_h {
        let row = y * phys_w;
        state.ruler_pixel_buf[row..row + phys_w].fill(border_col);
    }

    // Adaptive minor (0.10 s) / medium (0.50 s) / major (1.00 s) vertical ticks baked into texture.
    let first_tick = if start_ms >= 0 {
        ((start_ms + spec.minor_ms - 1) / spec.minor_ms) * spec.minor_ms
    } else {
        (start_ms / spec.minor_ms) * spec.minor_ms
    };
    let mut t = first_tick;
    let minor_h = ((phys_h * 26) / 100).max(tick_w + 1);
    let medium_h = ((phys_h * 44) / 100).max(minor_h + 1);
    let major_h = ((phys_h * 66) / 100).max(medium_h + 1);

    while t <= end_ms {
        let frac = ((t - start_ms) as f64 / span_ms).clamp(0.0, 1.0);
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let x0 = ((frac * (phys_w.saturating_sub(1) as f64)).round() as usize).min(phys_w - 1);
        let (th, col) = if t % spec.major_ms == 0 {
            (major_h, major_col)
        } else if t % spec.medium_ms == 0 {
            (medium_h, medium_col)
        } else {
            (minor_h, minor_col)
        };
        let y0 = phys_h.saturating_sub(th);
        let x1 = (x0 + tick_w).min(phys_w);
        for y in y0..phys_h {
            let row = y * phys_w;
            state.ruler_pixel_buf[(row + x0)..(row + x1)].fill(col);
        }
        t = t.saturating_add(spec.minor_ms);
    }

    let img = ColorImage {
        size: [phys_w, phys_h],
        source_size: Vec2::new(phys_w as f32, phys_h as f32),
        pixels: state.ruler_pixel_buf.clone(),
    };
    if let Some(ref mut tex) = state.ruler_texture {
        tex.set(img, TextureOptions::NEAREST);
    } else {
        state.ruler_texture =
            Some(ctx.load_texture("hlouis_audio_ruler", img, TextureOptions::NEAREST));
    }
    state.ruler_cache_key = Some(key);
}

/// Custom aligned vertical slider matching Aegisub: thin light track + short wide blue bar thumb.
fn vertical_blue_slider(
    ui: &mut Ui,
    value: &mut f32,
    range: std::ops::RangeInclusive<f32>,
    height: f32,
    pal: &Palette,
    tooltip: &str,
) -> bool {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(16.0, height), Sense::click_and_drag());
    let mut changed = false;
    let min_v = *range.start();
    let max_v = *range.end();
    if (resp.clicked() || resp.dragged())
        && let Some(pos) = resp.interact_pointer_pos()
    {
        let frac = 1.0 - ((pos.y - rect.top()) / rect.height().max(1.0)).clamp(0.0, 1.0);
        *value = (min_v + frac * (max_v - min_v)).clamp(min_v, max_v);
        changed = true;
    }
    let frac = ((*value - min_v) / (max_v - min_v).max(f32::EPSILON)).clamp(0.0, 1.0);
    let is_light =
        u16::from(pal.grid_bg.r) + u16::from(pal.grid_bg.g) + u16::from(pal.grid_bg.b) > 384;
    let p = ui.painter();
    let track = Rect::from_center_size(rect.center(), Vec2::new(3.5, (height - 4.0).max(8.0)));
    let track_bg = if is_light {
        Color32::from_rgb(232, 234, 238)
    } else {
        rgba(pal.grid_bg)
    };
    p.rect_filled(track, 1.0, track_bg);
    p.rect_stroke(
        track,
        1.0,
        Stroke::new(0.8, rgba(pal.border)),
        egui::StrokeKind::Inside,
    );
    let thumb_y = rect.bottom() - 5.0 - frac * (height - 10.0).max(1.0);
    let thumb = Rect::from_center_size(Pos2::new(rect.center().x, thumb_y), Vec2::new(14.0, 7.0));
    let thumb_fill = if is_light {
        Color32::from_rgb(0, 120, 215)
    } else {
        Color32::from_rgb(76, 146, 224)
    };
    let thumb_bd = if is_light {
        Color32::from_rgb(0, 90, 168)
    } else {
        Color32::from_rgb(48, 104, 174)
    };
    p.rect_filled(thumb, 0.5, thumb_fill);
    p.rect_stroke(
        thumb,
        0.5,
        Stroke::new(0.8, thumb_bd),
        egui::StrokeKind::Inside,
    );
    let _ = resp.on_hover_text(tooltip);
    changed
}

#[derive(Clone, Copy)]
enum AudioToolIcon {
    PrevLine,
    NextLine,
    PlaySel,
    PlayLine,
    Stop,
    PlayBeforeStart,
    PlayAfterStart,
    PlayFirst500,
    PlayLast500,
    PlayBeforeEnd,
    PlayAfterEnd,
    PlayToEnd,
    Commit,
    CommitNext,
    LeadIn,
    LeadOut,
    AutoCommit,
    AutoNext,
    AutoScroll,
    Spectrum,
    Karaoke,
    OptionsWrench,
}

/// Paints a solid horizontal triangle using 4 thin vertical `rect_filled` bars (0 heap
/// allocations per frame vs `Shape::convex_polygon(vec![...])`).
#[inline]
fn paint_triangle_icon(
    p: &egui::Painter,
    x_base: f32,
    x_tip: f32,
    cy: f32,
    half_h: f32,
    color: Color32,
) {
    const STEPS: usize = 3;
    let dx = (x_tip - x_base) / (STEPS as f32);
    for i in 0..STEPS {
        let t0 = (i as f32) / (STEPS as f32);
        let t1 = ((i + 1) as f32) / (STEPS as f32);
        let h = half_h * (1.0 - f32::midpoint(t0, t1));
        let xa = x_base + dx * (i as f32);
        let xb = x_base + dx * ((i + 1) as f32);
        let min_x = xa.min(xb);
        let max_x = xa.max(xb).max(min_x + 1.0);
        p.rect_filled(
            Rect::from_min_max(Pos2::new(min_x, cy - h), Pos2::new(max_x, cy + h)),
            0.0,
            color,
        );
    }
}

#[allow(clippy::too_many_lines)]
fn audio_tool_button(
    ui: &mut Ui,
    icon: AudioToolIcon,
    active: bool,
    pal: &Palette,
    tooltip: &str,
) -> bool {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(19.0), Sense::click());
    let p = ui.painter();
    let hovered = resp.hovered();
    if active || hovered {
        let bg = if active {
            Color32::from_rgb(198, 224, 250)
        } else {
            rgba(pal.hover)
        };
        p.rect_filled(rect, 2.0, bg);
        p.rect_stroke(
            rect,
            2.0,
            Stroke::new(
                1.0,
                if active {
                    Color32::from_rgb(56, 132, 220)
                } else {
                    rgba(pal.border)
                },
            ),
            egui::StrokeKind::Inside,
        );
    }
    let c = rect.center();
    let blue = Color32::from_rgb(42, 120, 214);
    let green = Color32::from_rgb(38, 168, 84);
    let red = Color32::from_rgb(218, 62, 62);
    let pink = Color32::from_rgb(218, 92, 162);
    let amber = Color32::from_rgb(214, 152, 26);
    let fg = rgba(pal.text_primary);

    match icon {
        AudioToolIcon::PrevLine => {
            paint_triangle_icon(p, c.x + 4.0, c.x - 4.5, c.y, 4.5, blue);
        }
        AudioToolIcon::NextLine => {
            paint_triangle_icon(p, c.x - 4.0, c.x + 4.5, c.y, 4.5, blue);
        }
        AudioToolIcon::PlaySel => {
            paint_triangle_icon(p, c.x - 4.0, c.x + 5.0, c.y, 5.0, green);
        }
        AudioToolIcon::PlayLine => {
            p.rect_stroke(
                Rect::from_center_size(c, Vec2::new(12.0, 10.0)),
                1.0,
                Stroke::new(1.2, blue),
                egui::StrokeKind::Inside,
            );
            paint_triangle_icon(p, c.x - 2.5, c.x + 3.5, c.y, 3.5, green);
        }
        AudioToolIcon::Stop => {
            p.rect_filled(Rect::from_center_size(c, Vec2::splat(8.0)), 1.0, red);
        }
        AudioToolIcon::PlayBeforeStart => {
            p.line_segment(
                [
                    Pos2::new(c.x + 4.0, c.y - 5.0),
                    Pos2::new(c.x + 4.0, c.y + 5.0),
                ],
                Stroke::new(1.8, red),
            );
            paint_triangle_icon(p, c.x - 4.5, c.x + 2.0, c.y, 4.0, green);
        }
        AudioToolIcon::PlayAfterStart | AudioToolIcon::PlayFirst500 => {
            p.line_segment(
                [
                    Pos2::new(c.x - 4.0, c.y - 5.0),
                    Pos2::new(c.x - 4.0, c.y + 5.0),
                ],
                Stroke::new(1.8, red),
            );
            paint_triangle_icon(p, c.x - 2.0, c.x + 4.5, c.y, 4.0, green);
        }
        AudioToolIcon::PlayLast500 | AudioToolIcon::PlayBeforeEnd => {
            p.line_segment(
                [
                    Pos2::new(c.x + 4.0, c.y - 5.0),
                    Pos2::new(c.x + 4.0, c.y + 5.0),
                ],
                Stroke::new(1.8, pink),
            );
            paint_triangle_icon(p, c.x - 4.5, c.x + 2.0, c.y, 4.0, green);
        }
        AudioToolIcon::PlayAfterEnd => {
            p.line_segment(
                [
                    Pos2::new(c.x - 4.0, c.y - 5.0),
                    Pos2::new(c.x - 4.0, c.y + 5.0),
                ],
                Stroke::new(1.8, pink),
            );
            paint_triangle_icon(p, c.x - 2.0, c.x + 4.5, c.y, 4.0, green);
        }
        AudioToolIcon::PlayToEnd => {
            paint_triangle_icon(p, c.x - 5.0, c.x + 1.0, c.y, 4.0, green);
            p.line_segment(
                [Pos2::new(c.x + 2.5, c.y), Pos2::new(c.x + 5.5, c.y)],
                Stroke::new(1.6, blue),
            );
        }
        AudioToolIcon::Commit => {
            p.line_segment(
                [
                    Pos2::new(c.x - 5.0, c.y + 0.5),
                    Pos2::new(c.x - 1.5, c.y + 4.0),
                ],
                Stroke::new(2.0, green),
            );
            p.line_segment(
                [
                    Pos2::new(c.x - 1.5, c.y + 4.0),
                    Pos2::new(c.x + 5.0, c.y - 4.0),
                ],
                Stroke::new(2.0, green),
            );
        }
        AudioToolIcon::CommitNext => {
            p.line_segment(
                [
                    Pos2::new(c.x - 5.5, c.y + 0.5),
                    Pos2::new(c.x - 2.5, c.y + 3.5),
                ],
                Stroke::new(1.8, green),
            );
            p.line_segment(
                [
                    Pos2::new(c.x - 2.5, c.y + 3.5),
                    Pos2::new(c.x + 1.5, c.y - 3.5),
                ],
                Stroke::new(1.8, green),
            );
            paint_triangle_icon(p, c.x + 2.0, c.x + 6.0, c.y, 3.0, blue);
        }
        AudioToolIcon::LeadIn => {
            p.line_segment(
                [
                    Pos2::new(c.x + 4.0, c.y - 5.0),
                    Pos2::new(c.x + 4.0, c.y + 5.0),
                ],
                Stroke::new(1.6, red),
            );
            p.line_segment(
                [Pos2::new(c.x - 5.0, c.y), Pos2::new(c.x + 2.0, c.y)],
                Stroke::new(1.6, blue),
            );
        }
        AudioToolIcon::LeadOut => {
            p.line_segment(
                [
                    Pos2::new(c.x - 4.0, c.y - 5.0),
                    Pos2::new(c.x - 4.0, c.y + 5.0),
                ],
                Stroke::new(1.6, pink),
            );
            p.line_segment(
                [Pos2::new(c.x - 2.0, c.y), Pos2::new(c.x + 5.0, c.y)],
                Stroke::new(1.6, blue),
            );
        }
        AudioToolIcon::AutoCommit => {
            let st = Stroke::new(1.5, green);
            p.line_segment(
                [
                    Pos2::new(c.x - 4.5, c.y + 0.5),
                    Pos2::new(c.x - 1.5, c.y + 3.5),
                ],
                st,
            );
            p.line_segment(
                [
                    Pos2::new(c.x - 1.5, c.y + 3.5),
                    Pos2::new(c.x + 4.5, c.y - 3.5),
                ],
                st,
            );
            p.circle_filled(Pos2::new(c.x - 4.0, c.y - 3.5), 1.5, blue);
        }
        AudioToolIcon::AutoNext => {
            let st = Stroke::new(1.5, blue);
            p.line_segment([Pos2::new(c.x - 4.5, c.y), Pos2::new(c.x + 4.0, c.y)], st);
            p.line_segment(
                [Pos2::new(c.x + 4.0, c.y), Pos2::new(c.x + 1.0, c.y - 3.0)],
                st,
            );
            p.line_segment(
                [Pos2::new(c.x + 4.0, c.y), Pos2::new(c.x + 1.0, c.y + 3.0)],
                st,
            );
            p.circle_filled(Pos2::new(c.x - 4.0, c.y - 4.0), 1.5, green);
        }
        AudioToolIcon::AutoScroll => {
            let st = Stroke::new(1.4, amber);
            p.line_segment(
                [
                    Pos2::new(c.x - 5.0, c.y - 2.0),
                    Pos2::new(c.x + 4.5, c.y - 2.0),
                ],
                st,
            );
            p.line_segment(
                [
                    Pos2::new(c.x + 4.5, c.y - 2.0),
                    Pos2::new(c.x + 2.0, c.y - 4.5),
                ],
                st,
            );
            p.line_segment(
                [
                    Pos2::new(c.x - 4.5, c.y + 2.5),
                    Pos2::new(c.x + 5.0, c.y + 2.5),
                ],
                st,
            );
            p.line_segment(
                [
                    Pos2::new(c.x - 4.5, c.y + 2.5),
                    Pos2::new(c.x - 2.0, c.y + 5.0),
                ],
                st,
            );
        }
        AudioToolIcon::Spectrum => {
            for (dx, h, col) in [
                (-4.0, 4.0, Color32::from_rgb(36, 158, 206)),
                (-1.0, 9.0, Color32::from_rgb(132, 232, 245)),
                (2.0, 7.0, Color32::from_rgb(36, 158, 206)),
                (5.0, 5.0, Color32::from_rgb(20, 96, 180)),
            ] {
                p.line_segment(
                    [
                        Pos2::new(c.x + dx, c.y + 5.0),
                        Pos2::new(c.x + dx, c.y + 5.0 - h),
                    ],
                    Stroke::new(2.0, col),
                );
            }
        }
        AudioToolIcon::Karaoke => {
            let purple = Color32::from_rgb(164, 72, 206);
            p.circle_filled(Pos2::new(c.x - 2.5, c.y + 3.5), 2.3, purple);
            p.line_segment(
                [
                    Pos2::new(c.x - 0.5, c.y + 3.0),
                    Pos2::new(c.x - 0.5, c.y - 5.0),
                ],
                Stroke::new(1.5, purple),
            );
            p.line_segment(
                [
                    Pos2::new(c.x - 0.5, c.y - 5.0),
                    Pos2::new(c.x + 4.5, c.y - 3.0),
                ],
                Stroke::new(1.5, purple),
            );
        }
        AudioToolIcon::OptionsWrench => {
            p.circle_stroke(Pos2::new(c.x - 2.0, c.y - 2.0), 3.0, Stroke::new(1.5, fg));
            p.line_segment(
                [
                    Pos2::new(c.x + 0.5, c.y + 0.5),
                    Pos2::new(c.x + 5.0, c.y + 5.0),
                ],
                Stroke::new(2.0, amber),
            );
        }
    }
    resp.on_hover_text(tooltip).clicked()
}

/// Renders the full Aegisub 3.5.1 audio panel (dark time ruler + waveform/spectrum canvas +
/// dark horizontal scrollbar with blue thumb + 3 aligned vertical sliders with blue thumbs +
/// pink/red Link toggle + ~20 coloured Aegisub audio toolbar icons) into `ui`.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub fn show_audio_panel(
    ui: &mut Ui,
    state: &mut AudioPanelState,
    provider: &dyn AudioColumnProvider,
    markers: &TimelineMarkerIndex,
    timing: Option<&mut DialogueTimingController>,
    mut karaoke: Option<&mut KaraokeTimingController>,
    palette: &Palette,
    palette_rev: u64,
    _catalog: &Catalog,
) -> Option<AudioPanelAction> {
    let mut action: Option<AudioPanelAction> = None;
    let ppp = ui.ctx().pixels_per_point();

    let ruler_h = 16.0;
    let kara_bar_h = if state.karaoke_mode && karaoke.is_some() {
        22.0
    } else {
        0.0
    };
    let scrollbar_h = 11.0;
    let toolbar_h = 24.0;
    let slider_strip_w = 56.0;
    let total_canvas_h = (ui.available_height() - toolbar_h).max(76.0);
    let wave_h = (total_canvas_h - ruler_h - kara_bar_h - scrollbar_h).max(44.0);
    let canvas_w = (ui.available_width() - slider_strip_w - 6.0).max(100.0);

    ui.horizontal(|ui| {
        // Left: dark time ruler + waveform/spectrum canvas + dark horizontal scrollbar.
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 0.0;

            // 1. Dark top time ruler with physical-resolution baked 0.10 s / 0.50 s / 1.00 s ticks;
            //    second labels come from a galley cache validated by `GalleyEpoch`.
            let (ruler_rect, _) =
                ui.allocate_exact_size(Vec2::new(canvas_w, ruler_h), Sense::hover());

            state.viewport.width_px = canvas_w.max(1.0);
            state.viewport.height_px = wave_h.max(1.0);
            let vis = state.viewport.visible_range_ms();
            let span_ms = (vis.end_ms - vis.start_ms).max(100);

            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let ruler_phys_w = ((ruler_rect.width() * ppp).round() as usize).clamp(1, 8192);
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let ruler_phys_h = ((ruler_rect.height() * ppp).round() as usize).clamp(1, 128);
            ensure_ruler_texture(
                state,
                ui.ctx(),
                vis.start_ms,
                vis.end_ms,
                ruler_phys_w,
                ruler_phys_h,
                ppp,
                palette,
                palette_rev,
            );

            let rp = ui.painter_at(ruler_rect);
            if let Some(ref rtex) = state.ruler_texture {
                rp.image(
                    rtex.id(),
                    ruler_rect,
                    Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                    Color32::WHITE,
                );
            } else {
                rp.rect_filled(ruler_rect, 0.0, Color32::from_rgb(22, 26, 34));
            }

            // Non-overlapping second labels over the baked tick texture (cached galleys).
            let tick_font = FontId::proportional(9.5);
            let tick_col = Color32::from_rgb(164, 206, 250);
            let generation = state.galley_epoch.sync(ui.ctx());
            let rkey = RulerLabelKey {
                start_ms: vis.start_ms,
                end_ms: vis.end_ms,
                ms_per_px_bits: state.viewport.ms_per_px.to_bits(),
                width_bits: canvas_w.to_bits(),
                ppp_bits: ppp.to_bits(),
                generation,
            };
            if state.ruler_key != Some(rkey) {
                state.ruler_ticks.clear();
                let step_ms = compute_ruler_ticks(state.viewport.ms_per_px).major_ms;
                let first_label = if vis.start_ms >= 0 {
                    ((vis.start_ms + step_ms - 1) / step_ms) * step_ms
                } else {
                    (vis.start_ms / step_ms) * step_ms
                };
                let mut t_ms = first_label;
                let mut tick_idx = 0usize;
                let mut last_label_right = -100.0f32;
                while t_ms <= vis.end_ms {
                    let frac = (t_ms - vis.start_ms) as f32 / span_ms as f32;
                    let rel_x = frac * ruler_rect.width();
                    let total_s = (t_ms / 1_000).max(0);
                    let h = total_s / 3600;
                    let m = (total_s / 60) % 60;
                    let s = total_s % 60;
                    state.ruler_buf.clear();
                    let is_full = tick_idx == 0 || s == 0;
                    if is_full {
                        let _ = write!(state.ruler_buf, "{h}:{m:02}:{s:02}");
                    } else {
                        let _ = write!(state.ruler_buf, "{s:02}");
                    }
                    let est_w = if is_full { 44.0 } else { 20.0 };
                    if rel_x >= last_label_right + 6.0 && rel_x + est_w <= ruler_rect.width() + 4.0
                    {
                        let g = if !is_full && (0..60).contains(&s) {
                            let sk = (tick_col, generation);
                            if state.ruler_sec_key != sk {
                                for slot in &mut state.ruler_sec_galleys {
                                    *slot = None;
                                }
                                state.ruler_sec_key = sk;
                            }
                            #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
                            let sidx = s as usize;
                            if let Some(ref existing) = state.ruler_sec_galleys[sidx] {
                                Arc::clone(existing)
                            } else {
                                let built = ui.fonts_mut(|f| {
                                    f.layout_no_wrap(
                                        state.ruler_buf.clone(),
                                        tick_font.clone(),
                                        tick_col,
                                    )
                                });
                                state.ruler_sec_galleys[sidx] = Some(Arc::clone(&built));
                                built
                            }
                        } else {
                            ui.fonts_mut(|f| {
                                f.layout_no_wrap(
                                    state.ruler_buf.clone(),
                                    tick_font.clone(),
                                    tick_col,
                                )
                            })
                        };
                        state.ruler_ticks.push((rel_x, g));
                        last_label_right = rel_x + est_w;
                    }
                    t_ms = t_ms.saturating_add(step_ms);
                    tick_idx += 1;
                }
                state.ruler_key = Some(rkey);
            }
            for (rel_x, g) in &state.ruler_ticks {
                let tx = snap_px(ruler_rect.left() + *rel_x, ppp);
                rp.galley(
                    Pos2::new(tx + 2.0, ruler_rect.top() + 1.0),
                    Arc::clone(g),
                    tick_col,
                );
            }

            // 2. Main waveform / spectrum canvas.
            let (rect, resp) =
                ui.allocate_exact_size(Vec2::new(canvas_w, wave_h), Sense::click_and_drag());

            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let tex_w = (rect.width().round() as usize).clamp(1, 4096);
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let tex_h = (rect.height().round() as usize).clamp(1, 512);

            let sr = provider.sample_rate();
            let key = TextureCacheKey {
                start_ms: vis.start_ms,
                end_ms: vis.end_ms,
                width_px: tex_w,
                height_px: tex_h,
                sample_rate: sr,
                spectrum_mode: state.spectrum_mode,
                freq_scale: state.spectrum_freq_scale,
                v_zoom_bits: state.v_zoom.to_bits(),
                ms_per_px_bits: state.viewport.ms_per_px.to_bits(),
                palette_rev,
            };

            let spectrum_cols_per_frame: usize = 32;
            let background_pcm = provider
                .background_spectrum()
                .filter(|_| state.spectrum_mode && sr > 0 && state.spectrum_worker.available());
            if background_pcm.is_none() {
                state.spectrum_worker.forget_displayed();
            }
            if let Some(reader) = background_pcm {
                state.show_background_spectrum(ui, key, provider, reader, palette);
            } else if state.cache_key == Some(key) {
                if state.spectrum_refine_cursor < tex_w
                    && state.spectrum_mode
                    && sr > 0
                    && state.texture.is_some()
                {
                    let c0 = state.spectrum_refine_cursor;
                    let c1 = (c0 + spectrum_cols_per_frame).min(tex_w);
                    let d = c1 - c0;
                    state.ensure_spectrum_lut(palette, palette_rev);
                    let total = tex_w.saturating_mul(tex_h);
                    if state.spectrum_rgba_buf.len() != total {
                        state
                            .spectrum_rgba_buf
                            .resize(total, Rgba8::rgb(11, 15, 26));
                    }
                    let spec = SpectrumViewportSpec {
                        width_px: tex_w,
                        height_px: tex_h,
                        start_ms: vis.start_ms,
                        end_ms: vis.end_ms,
                        sample_rate: sr,
                        v_zoom: state.v_zoom,
                        freq_scale: state.spectrum_freq_scale,
                    };
                    if let Some((_, ref lut)) = state.spectrum_lut {
                        let _trace = perf_metrics::frame_trace::span("ui.spectrum_fft");
                        state.spectrum_renderer.render_columns_range_with(
                            spec,
                            c0..c1,
                            lut,
                            |s0, count, buf| provider.read_mono_i16(s0, count, buf),
                            &mut state.spectrum_rgba_buf,
                        );
                    }
                    let strip_total = d.saturating_mul(tex_h);
                    state.partial_pixel_buf.resize(strip_total, Color32::BLACK);
                    for y in 0..tex_h {
                        let src_row = y * tex_w + c0;
                        let dst_row = y * d;
                        for lx in 0..d {
                            let c = state.spectrum_rgba_buf[src_row + lx];
                            let col32 = Color32::from_rgb(c.r, c.g, c.b);
                            state.partial_pixel_buf[dst_row + lx] = col32;
                            if src_row + lx < state.pixel_buf.len() {
                                state.pixel_buf[src_row + lx] = col32;
                            }
                        }
                    }
                    if let Some(ref mut tex) = state.texture {
                        let img = ColorImage {
                            size: [d, tex_h],
                            source_size: Vec2::new(d as f32, tex_h as f32),
                            pixels: state.partial_pixel_buf[..strip_total].to_vec(),
                        };
                        tex.set_partial([c0, 0], img, TextureOptions::NEAREST);
                    }
                    state.spectrum_refine_cursor = if c1 >= tex_w { usize::MAX } else { c1 };
                    state.texture_uploads += 1;
                    state.last_computed_columns = d;
                    state.total_computed_columns += d as u64;
                    if state.spectrum_refine_cursor < tex_w {
                        ui.ctx()
                            .request_repaint_after(std::time::Duration::from_millis(8));
                    }
                } else {
                    state.last_computed_columns = 0;
                }
            } else {
                // Detect pure horizontal scroll by N pixels -> ring-buffer set_partial of ONLY N
                // columns (zero full-buffer copy_within, zero full-texture clone/upload).
                let scroll_shift: Option<isize> = state.cache_key.and_then(|prev| {
                    if state.texture.is_some()
                        && (!key.spectrum_mode || sr > 0)
                        && prev.width_px == key.width_px
                        && prev.height_px == key.height_px
                        && prev.spectrum_mode == key.spectrum_mode
                        && prev.freq_scale == key.freq_scale
                        && prev.v_zoom_bits == key.v_zoom_bits
                        && prev.ms_per_px_bits == key.ms_per_px_bits
                        && prev.palette_rev == key.palette_rev
                        && prev.start_ms != key.start_ms
                    {
                        let d_f = (key.start_ms - prev.start_ms) as f64
                            / state.viewport.ms_per_px.max(f64::EPSILON);
                        #[allow(clippy::cast_possible_truncation)]
                        let d = d_f.round() as isize;
                        let max_sync_shift = if key.spectrum_mode && sr > 0 {
                            spectrum_cols_per_frame
                        } else {
                            tex_w.saturating_sub(1)
                        };
                        if d != 0 && d.unsigned_abs() <= max_sync_shift {
                            return Some(d);
                        }
                    }
                    None
                });

                if let Some(delta_px) = scroll_shift {
                    let d = delta_px.unsigned_abs();
                    let (dirty_range, write_x) = if delta_px > 0 {
                        // Scrolled right: overwrite old leftmost d cols at ring_head, advance head.
                        let wx = state.ring_head;
                        state.ring_head = (state.ring_head + d) % tex_w;
                        ((tex_w - d)..tex_w, wx)
                    } else {
                        // Scrolled left: step head back by d, overwrite those d cols.
                        state.ring_head = (state.ring_head + tex_w - d) % tex_w;
                        (0..d, state.ring_head)
                    };

                    let strip_total = d.saturating_mul(tex_h);
                    state.partial_pixel_buf.resize(strip_total, Color32::BLACK);

                    if state.spectrum_mode && sr > 0 {
                        state.ensure_spectrum_lut(palette, palette_rev);
                        let total = tex_w.saturating_mul(tex_h);
                        if state.spectrum_rgba_buf.len() != total {
                            state
                                .spectrum_rgba_buf
                                .resize(total, Rgba8::rgb(11, 15, 26));
                        }
                        let spec = SpectrumViewportSpec {
                            width_px: tex_w,
                            height_px: tex_h,
                            start_ms: vis.start_ms,
                            end_ms: vis.end_ms,
                            sample_rate: sr,
                            v_zoom: state.v_zoom,
                            freq_scale: state.spectrum_freq_scale,
                        };
                        if let Some((_, ref lut)) = state.spectrum_lut {
                            let _trace = perf_metrics::frame_trace::span("ui.spectrum_fft");
                            state.spectrum_renderer.render_columns_range_with(
                                spec,
                                dirty_range.clone(),
                                lut,
                                |s0, count, buf| provider.read_mono_i16(s0, count, buf),
                                &mut state.spectrum_rgba_buf,
                            );
                        }
                        for y in 0..tex_h {
                            let src_row = y * tex_w + dirty_range.start;
                            let dst_row = y * d;
                            for i in 0..d {
                                let c = state.spectrum_rgba_buf[src_row + i];
                                state.partial_pixel_buf[dst_row + i] =
                                    Color32::from_rgb(c.r, c.g, c.b);
                            }
                        }
                    } else {
                        let span_f = (vis.end_ms - vis.start_ms).max(1) as f64;
                        #[allow(clippy::cast_possible_truncation)]
                        let sub_s = vis.start_ms
                            + ((dirty_range.start as f64 / tex_w as f64) * span_f).round() as i64;
                        #[allow(clippy::cast_possible_truncation)]
                        let sub_e = vis.start_ms
                            + ((dirty_range.end as f64 / tex_w as f64) * span_f).round() as i64;
                        state.query_columns_cached(provider, sub_s, sub_e.max(sub_s + 1), d, true);
                        // Swap scratch buffers briefly to rasterize only the d-wide strip.
                        std::mem::swap(&mut state.columns_buf, &mut state.partial_columns_buf);
                        std::mem::swap(&mut state.pixel_buf, &mut state.partial_pixel_buf);
                        state.rasterize_columns_range(d, tex_h, 0..d, palette);
                        std::mem::swap(&mut state.columns_buf, &mut state.partial_columns_buf);
                        std::mem::swap(&mut state.pixel_buf, &mut state.partial_pixel_buf);
                    }

                    if let Some(ref mut tex) = state.texture {
                        let first_w = d.min(tex_w - write_x);
                        let second_w = d - first_w;
                        if second_w == 0 {
                            let img = ColorImage {
                                size: [d, tex_h],
                                source_size: Vec2::new(d as f32, tex_h as f32),
                                pixels: state.partial_pixel_buf[..strip_total].to_vec(),
                            };
                            tex.set_partial([write_x, 0], img, TextureOptions::NEAREST);
                        } else {
                            let mut p1 = Vec::with_capacity(first_w * tex_h);
                            let mut p2 = Vec::with_capacity(second_w * tex_h);
                            for y in 0..tex_h {
                                let row = y * d;
                                p1.extend_from_slice(
                                    &state.partial_pixel_buf[row..(row + first_w)],
                                );
                                p2.extend_from_slice(
                                    &state.partial_pixel_buf[(row + first_w)..(row + d)],
                                );
                            }
                            tex.set_partial(
                                [write_x, 0],
                                ColorImage {
                                    size: [first_w, tex_h],
                                    source_size: Vec2::new(first_w as f32, tex_h as f32),
                                    pixels: p1,
                                },
                                TextureOptions::NEAREST,
                            );
                            tex.set_partial(
                                [0, 0],
                                ColorImage {
                                    size: [second_w, tex_h],
                                    source_size: Vec2::new(second_w as f32, tex_h as f32),
                                    pixels: p2,
                                },
                                TextureOptions::NEAREST,
                            );
                        }
                    }

                    state.spectrum_refine_cursor = usize::MAX;
                    state.cache_key = Some(key);
                    state.texture_uploads += 1;
                    state.last_computed_columns = d;
                    state.total_computed_columns += d as u64;
                } else {
                    let prev_key = state.cache_key;
                    let prev_ring = state.ring_head;
                    state.ring_head = 0;
                    let mut computed_cols = tex_w;
                    let mut skip_full_upload = false;
                    if state.spectrum_mode && sr > 0 {
                        state.ensure_spectrum_lut(palette, palette_rev);
                        let total = tex_w.saturating_mul(tex_h);
                        if state.spectrum_rgba_buf.len() != total {
                            state
                                .spectrum_rgba_buf
                                .resize(total, Rgba8::rgb(11, 15, 26));
                        }
                        let bg32 = state.spectrum_lut.as_ref().map_or(
                            Color32::from_rgb(11, 15, 26),
                            |(_, l)| {
                                let b = l.normal[0];
                                Color32::from_rgb(b.r, b.g, b.b)
                            },
                        );
                        let incremental =
                            state.texture.is_some() && tex_w > spectrum_cols_per_frame;
                        if incremental {
                            // Instant rescaled preview from cached columns on zoom/overlap, or
                            // clean dark floor on disjoint line jumps; then refine incrementally.
                            let can_resample = prev_key.is_some_and(|pk| {
                                pk.width_px == tex_w
                                    && pk.height_px == tex_h
                                    && pk.spectrum_mode
                                    && pk.freq_scale == key.freq_scale
                                    && pk.ms_per_px_bits != key.ms_per_px_bits
                                    && state.pixel_buf.len() == total
                                    && pk.end_ms > key.start_ms
                                    && pk.start_ms < key.end_ms
                            });
                            if can_resample && let Some(pk) = prev_key {
                                state.spectrum_resample_scratch.resize(total, bg32);
                                let old_span = (pk.end_ms - pk.start_ms).max(1) as f64;
                                let new_span = (key.end_ms - key.start_ms).max(1) as f64;
                                let inv_old_span = (tex_w as f64) / old_span;
                                let w_f = tex_w as f64;
                                state.spectrum_col_map.clear();
                                state.spectrum_col_map.resize(tex_w, usize::MAX);
                                for (x, dst_col) in state.spectrum_col_map.iter_mut().enumerate() {
                                    let t_ms =
                                        key.start_ms as f64 + ((x as f64 + 0.5) / w_f) * new_span;
                                    let ox = ((t_ms - pk.start_ms as f64) * inv_old_span).floor();
                                    if ox >= 0.0 {
                                        #[allow(
                                            clippy::cast_possible_truncation,
                                            clippy::cast_sign_loss
                                        )]
                                        let oi = ox as usize;
                                        if oi < tex_w {
                                            *dst_col = (oi + prev_ring) % tex_w;
                                        }
                                    }
                                }
                                for y in 0..tex_h {
                                    let row = y * tex_w;
                                    for (x, &sx) in state.spectrum_col_map.iter().enumerate() {
                                        state.spectrum_resample_scratch[row + x] =
                                            if sx == usize::MAX {
                                                bg32
                                            } else {
                                                state.pixel_buf[row + sx]
                                            };
                                    }
                                }
                                std::mem::swap(
                                    &mut state.pixel_buf,
                                    &mut state.spectrum_resample_scratch,
                                );
                            } else if prev_key.is_some_and(|pk| {
                                pk.width_px == tex_w
                                    && pk.height_px == tex_h
                                    && pk.spectrum_mode
                                    && pk.freq_scale == key.freq_scale
                                    && pk.v_zoom_bits == key.v_zoom_bits
                                    && pk.palette_rev == key.palette_rev
                            }) {
                                // Large line jump (e.g. selection click): skip 400 KB pixel_buf
                                // fill/clone/upload on frame 0; incremental refinement starts on next frame.
                                skip_full_upload = true;
                            } else {
                                state.pixel_buf.resize(total, bg32);
                                state.pixel_buf.fill(bg32);
                            }
                            // Defer FFT refinement to the next frame so selection_click jumps
                            // never stall the UI thread with synchronous FFTs.
                            state.spectrum_refine_cursor = 0;
                            computed_cols = 0;
                            ui.ctx()
                                .request_repaint_after(std::time::Duration::from_millis(8));
                        } else {
                            if state.pixel_buf.len() != total {
                                state.pixel_buf.resize(total, bg32);
                            }
                            let spec = SpectrumViewportSpec {
                                width_px: tex_w,
                                height_px: tex_h,
                                start_ms: vis.start_ms,
                                end_ms: vis.end_ms,
                                sample_rate: sr,
                                v_zoom: state.v_zoom,
                                freq_scale: state.spectrum_freq_scale,
                            };
                            if let Some((_, ref lut)) = state.spectrum_lut {
                                let _trace = perf_metrics::frame_trace::span("ui.spectrum_fft");
                                state.spectrum_renderer.render_columns_range_with(
                                    spec,
                                    0..tex_w,
                                    lut,
                                    |s0, count, buf| provider.read_mono_i16(s0, count, buf),
                                    &mut state.spectrum_rgba_buf,
                                );
                            }
                            for y in 0..tex_h {
                                let row = y * tex_w;
                                for x in 0..tex_w {
                                    let c = state.spectrum_rgba_buf[row + x];
                                    state.pixel_buf[row + x] = Color32::from_rgb(c.r, c.g, c.b);
                                }
                            }
                            state.spectrum_refine_cursor = usize::MAX;
                        }
                    } else {
                        // No raw PCM: use the provider's own spectrum renderer (e.g. the native
                        // STFT) in spectrum mode, otherwise (or on failure) the peak columns.
                        let spectrum_ok = state.spectrum_mode
                            && provider.render_spectrum_into(
                                vis.start_ms,
                                vis.end_ms,
                                tex_w,
                                tex_h,
                                palette,
                                &mut state.pixel_buf,
                            )
                            && state.pixel_buf.len() == tex_w.saturating_mul(tex_h);
                        if !spectrum_ok {
                            state.query_columns_cached(
                                provider,
                                vis.start_ms,
                                vis.end_ms,
                                tex_w,
                                false,
                            );
                            let same_waveform = state.texture.is_some()
                                && prev_ring == 0
                                && prev_key.is_some_and(|pk| {
                                    pk.width_px == tex_w
                                        && pk.height_px == tex_h
                                        && !pk.spectrum_mode
                                        && pk.v_zoom_bits == key.v_zoom_bits
                                        && pk.palette_rev == key.palette_rev
                                })
                                && state.columns_buf == state.prev_columns_buf;
                            if same_waveform {
                                skip_full_upload = true;
                                computed_cols = 0;
                            } else {
                                state.rasterize_columns_range(tex_w, tex_h, 0..tex_w, palette);
                                state.prev_columns_buf.clone_from(&state.columns_buf);
                            }
                        }
                    }

                    if !skip_full_upload {
                        let img = ColorImage {
                            size: [tex_w, tex_h],
                            source_size: Vec2::new(tex_w as f32, tex_h as f32),
                            pixels: state.pixel_buf.clone(),
                        };
                        if let Some(ref mut tex) = state.texture {
                            tex.set(img, TextureOptions::NEAREST);
                        } else {
                            state.texture = Some(ui.ctx().load_texture(
                                "hlouis_audio_waveform",
                                img,
                                TextureOptions::NEAREST,
                            ));
                        }
                        state.texture_uploads += 1;
                    }
                    state.cache_key = Some(key);
                    state.last_computed_columns = computed_cols;
                    state.total_computed_columns += computed_cols as u64;
                }
            }

            let painter = ui.painter_at(rect);
            let mut painted_gpu = false;
            if state.use_gpu_spectrum && state.spectrum_mode && sr > 0 {
                state.gpu_tile_worker.poll_ready(&mut state.gpu_tile_lru);
                let bucket = spectrum::zoom_bucket_for(state.viewport.ms_per_px, sr);
                let hop = spectrum::hop_samples_for_bucket(bucket) as f64;
                let tile_ms =
                    (spectrum::GPU_TILE_COLS as f64 * hop * 1_000.0) / f64::from(sr.max(1));
                let span_ms = (vis.end_ms - vis.start_ms).max(1) as f64;
                if tile_ms > 0.0 {
                    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                    let t0 = ((vis.start_ms.max(0) as f64) / tile_ms).floor() as u32;
                    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                    let t1 = ((vis.end_ms.max(0) as f64) / tile_ms).floor() as u32;
                    let mut draws = Vec::new();
                    let (fl, cl) = state.spectrum_renderer.auto_db_range();
                    for tidx in t0..=t1.min(t0.saturating_add(8)) {
                        let tk = spectrum::GpuTileKey {
                            zoom_bucket: bucket,
                            tile_idx: tidx,
                        };
                        if let Some((tile, sub_u0, sub_u_span)) =
                            state.gpu_tile_lru.get_with_fallback(tk)
                        {
                            let ts0 = f64::from(tidx) * tile_ms;
                            let ts1 = ts0 + tile_ms;
                            let vis0 = ts0.max(vis.start_ms as f64);
                            let vis1 = ts1.min(vis.end_ms as f64);
                            if vis1 > vis0 {
                                #[allow(clippy::cast_possible_truncation)]
                                let rel_u0 = ((vis0 - ts0) / tile_ms).clamp(0.0, 1.0) as f32;
                                #[allow(clippy::cast_possible_truncation)]
                                let rel_u_span = ((vis1 - vis0) / tile_ms).clamp(0.001, 1.0) as f32;
                                let u0 = (sub_u0 + rel_u0 * sub_u_span).clamp(0.0, 1.0);
                                let u_span = (rel_u_span * sub_u_span).clamp(0.0001, 1.0);
                                #[allow(clippy::cast_possible_truncation)]
                                let x0_frac =
                                    ((vis0 - vis.start_ms as f64) / span_ms).clamp(0.0, 1.0) as f32;
                                #[allow(clippy::cast_possible_truncation)]
                                let x1_frac =
                                    ((vis1 - vis.start_ms as f64) / span_ms).clamp(0.0, 1.0) as f32;
                                draws.push(GpuTileDraw {
                                    tile,
                                    uniforms: spectrum::SpectrumShaderUniforms::from_params(
                                        u0,
                                        u_span,
                                        state.v_zoom,
                                        fl,
                                        cl,
                                        state.spectrum_freq_scale,
                                        sr,
                                    ),
                                    x0_frac,
                                    x1_frac,
                                });
                            }
                        }
                    }
                    if !draws.is_empty() {
                        state.ensure_spectrum_lut(palette, palette_rev);
                        if let Some((_, ref lut)) = state.spectrum_lut {
                            let cb = SpectrumGpuCallback {
                                palette_rev,
                                lut_rgba: SpectrumGpuCallback::pack_lut_rgba(lut),
                                draws,
                            };
                            painter.add(cb.into_paint_callback(rect));
                            painted_gpu = true;
                        }
                    }
                }
            }
            if painted_gpu {
                // Rendered directly on GPU via WGSL tile shader + 1D LUT.
            } else if let Some(ref tex) = state.texture
                && (background_pcm.is_none() || state.spectrum_worker.displays(key))
            {
                if state.ring_head == 0 || state.ring_head >= tex_w {
                    painter.image(
                        tex.id(),
                        rect,
                        Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                        Color32::WHITE,
                    );
                } else {
                    let u_split = state.ring_head as f32 / tex_w as f32;
                    let left_frac = (tex_w - state.ring_head) as f32 / tex_w as f32;
                    let x_split = rect.left() + left_frac * rect.width();
                    painter.image(
                        tex.id(),
                        Rect::from_min_max(rect.min, Pos2::new(x_split, rect.bottom())),
                        Rect::from_min_max(Pos2::new(u_split, 0.0), Pos2::new(1.0, 1.0)),
                        Color32::WHITE,
                    );
                    painter.image(
                        tex.id(),
                        Rect::from_min_max(Pos2::new(x_split, rect.top()), rect.max),
                        Rect::from_min_max(Pos2::ZERO, Pos2::new(u_split, 1.0)),
                        Color32::WHITE,
                    );
                }
            } else {
                painter.rect_filled(rect, 0.0, Color32::from_rgb(11, 15, 26));
            }

            let kara_bounds = karaoke
                .as_deref()
                .map_or(&[][..], KaraokeTimingController::boundaries_ms);
            let active_kara_syl = if state.karaoke_mode {
                karaoke
                    .as_deref()
                    .map(KaraokeTimingController::active_syllable)
            } else {
                None
            };
            let input = AudioFrameInput {
                viewport: state.viewport,
                selection: state.active_selection,
                inactive_spans: &state.inactive_spans,
                markers,
                play_cursor_ms: state.play_cursor_ms,
                video_marker: state.video_marker_ms.map(|ms| {
                    timing_controller::VideoPositionMarker {
                        position_ms: ms,
                        frame_start_ms: ms,
                        frame_end_ms: ms,
                    }
                }),
                karaoke_boundaries_ms: if state.karaoke_mode { kara_bounds } else { &[] },
                active_karaoke_syllable: active_kara_syl,
            };
            build_frame_layout(&input, None, &mut state.frame_layout);

            if resp.hovered() {
                let (wheel_x, wheel_y, ctrl, shift) = ui.input(|i| {
                    let mut mw_ctrl = i.modifiers.ctrl;
                    let mut mw_shift = i.modifiers.shift;
                    let mut raw_x = 0.0_f32;
                    let mut raw_y = 0.0_f32;
                    for ev in &i.events {
                        if let egui::Event::MouseWheel {
                            unit,
                            delta,
                            modifiers,
                            ..
                        } = ev
                        {
                            mw_ctrl |= modifiers.ctrl;
                            mw_shift |= modifiers.shift;
                            let scale = match unit {
                                egui::MouseWheelUnit::Point => 1.0,
                                egui::MouseWheelUnit::Line => 40.0,
                                egui::MouseWheelUnit::Page => 240.0,
                            };
                            raw_x += delta.x * scale;
                            raw_y += delta.y * scale;
                        }
                    }
                    let rx = if raw_x.abs() > 0.01 {
                        raw_x
                    } else {
                        i.smooth_scroll_delta.x
                    };
                    let ry = if raw_y.abs() > 0.01 {
                        raw_y
                    } else {
                        i.smooth_scroll_delta.y
                    };
                    (rx, ry, mw_ctrl, mw_shift)
                });
                let max_scroll = (provider.duration_ms().max(1) as f64
                    - f64::from(state.viewport.width_px) * state.viewport.ms_per_px)
                    .max(0.0);
                let shift_delta = if wheel_y.abs() > 0.1 {
                    wheel_y
                } else {
                    wheel_x
                };
                if ctrl && wheel_y.abs() > 0.1 {
                    let factor = if wheel_y > 0.0 { 1.15 } else { 1.0 / 1.15 };
                    state.h_zoom = (state.h_zoom * factor).clamp(0.25, 8.0);
                    state.viewport.ms_per_px = (12.0 / f64::from(state.h_zoom)).clamp(0.5, 200.0);
                } else if shift && shift_delta.abs() > 0.1 {
                    let factor = if shift_delta > 0.0 { 1.15 } else { 1.0 / 1.15 };
                    state.v_zoom = (state.v_zoom * factor).clamp(0.25, 4.0);
                    if state.link_zoom_volume {
                        state.volume = (state.v_zoom / 2.0).clamp(0.0, 2.0);
                    }
                } else {
                    let combined = if wheel_x.abs() > 0.1 {
                        -wheel_x
                    } else {
                        -wheel_y
                    };
                    if combined.abs() > 0.1 {
                        let delta_ms = f64::from(combined) * state.viewport.ms_per_px * 2.5;
                        let next_scroll =
                            (state.viewport.scroll_ms + delta_ms).clamp(0.0, max_scroll);
                        state.viewport.scroll_ms = next_scroll;
                        state.viewport.target_scroll_ms = next_scroll;
                        if state.play_cursor_ms.is_some() {
                            state.user_scrolled_during_playback = true;
                        }
                    }
                }
            }

            for span in &state.frame_layout.spans {
                let sr = Rect::from_min_max(
                    Pos2::new(rect.left() + span.rect.x0, rect.top() + span.rect.y0),
                    Pos2::new(rect.left() + span.rect.x1, rect.top() + span.rect.y1),
                );
                painter.rect_filled(sr, 0.0, role_color(span.role, palette));
            }

            // Pass 1: subtle line boundaries and video cursor.
            let thin_w = 1.0 / ppp.max(0.5);
            for m in &state.frame_layout.markers {
                if matches!(
                    m.role,
                    ColorRole::KeyframeLine
                        | ColorRole::SelectionStartMarker
                        | ColorRole::SelectionEndMarker
                        | ColorRole::PlayCursor
                        | ColorRole::KaraokeBoundary
                ) {
                    continue;
                }
                let sx = snap_px(rect.left() + m.x, ppp);
                painter.line_segment(
                    [Pos2::new(sx, rect.top()), Pos2::new(sx, rect.bottom())],
                    Stroke::new(thin_w, role_color(m.role, palette)),
                );
            }

            // Pass 2: bright pink/magenta full-height keyframes drawn over waveform, spectrum & selection.
            let kf_w = (1.5 / ppp.max(0.5)).max(1.0);
            for m in &state.frame_layout.markers {
                if m.role != ColorRole::KeyframeLine {
                    continue;
                }
                let sx = snap_px(rect.left() + m.x, ppp);
                painter.line_segment(
                    [Pos2::new(sx, rect.top()), Pos2::new(sx, rect.bottom())],
                    Stroke::new(kf_w, role_color(m.role, palette)),
                );
            }

            // Pass 2b: prominent karaoke syllable boundaries (golden vertical dividers + top notch).
            if state.karaoke_mode {
                let kara_col = Color32::from_rgb(245, 198, 66);
                let kara_w = (2.0 / ppp.max(0.5)).max(1.5);
                for m in &state.frame_layout.markers {
                    if m.role != ColorRole::KaraokeBoundary {
                        continue;
                    }
                    let sx = snap_px(rect.left() + m.x, ppp);
                    painter.line_segment(
                        [Pos2::new(sx, rect.top()), Pos2::new(sx, rect.bottom())],
                        Stroke::new(kara_w, kara_col),
                    );
                    painter.rect_filled(
                        Rect::from_center_size(
                            Pos2::new(sx, rect.top() + 3.0),
                            Vec2::new(5.0, 6.0),
                        ),
                        1.0,
                        kara_col,
                    );
                }
            }

            // Pass 3: active selection start/end boundary lines + crisp corner notches (no Vec alloc).
            let edge_w = (2.0 / ppp.max(0.5)).max(1.5);
            let is_on_kf = |ms: i64| -> bool {
                let kfs = &markers.keyframes_ms;
                if kfs.is_empty() {
                    return false;
                }
                let pos = kfs.partition_point(|&k| k < ms);
                let d_right = kfs.get(pos).map_or(i64::MAX, |&k| (k - ms).abs());
                let d_left = pos
                    .checked_sub(1)
                    .and_then(|i| kfs.get(i))
                    .map_or(i64::MAX, |&k| (k - ms).abs());
                d_right.min(d_left) <= 15
            };
            let start_on_kf = is_on_kf(state.active_selection.start_ms);
            let end_on_kf = is_on_kf(state.active_selection.end_ms);
            for m in &state.frame_layout.markers {
                if !matches!(
                    m.role,
                    ColorRole::SelectionStartMarker
                        | ColorRole::SelectionEndMarker
                        | ColorRole::PlayCursor
                ) {
                    continue;
                }
                let sx = snap_px(rect.left() + m.x, ppp);
                let snapped_to_kf = match m.role {
                    ColorRole::SelectionStartMarker => start_on_kf,
                    ColorRole::SelectionEndMarker => end_on_kf,
                    _ => false,
                };
                let col = if snapped_to_kf {
                    Color32::from_rgb(230, 64, 245)
                } else {
                    role_color(m.role, palette)
                };
                let w = if m.role == ColorRole::PlayCursor {
                    thin_w
                } else if snapped_to_kf {
                    (2.5 / ppp.max(0.5)).max(2.0)
                } else {
                    edge_w
                };
                painter.line_segment(
                    [Pos2::new(sx, rect.top()), Pos2::new(sx, rect.bottom())],
                    Stroke::new(w, col),
                );
                if m.role == ColorRole::SelectionStartMarker {
                    painter.rect_filled(
                        Rect::from_min_size(Pos2::new(sx, rect.top()), Vec2::new(4.0, 4.0)),
                        0.0,
                        col,
                    );
                    painter.rect_filled(
                        Rect::from_min_size(
                            Pos2::new(sx, rect.bottom() - 4.0),
                            Vec2::new(4.0, 4.0),
                        ),
                        0.0,
                        col,
                    );
                } else if m.role == ColorRole::SelectionEndMarker {
                    painter.rect_filled(
                        Rect::from_min_size(Pos2::new(sx - 4.0, rect.top()), Vec2::new(4.0, 4.0)),
                        0.0,
                        col,
                    );
                    painter.rect_filled(
                        Rect::from_min_size(
                            Pos2::new(sx - 4.0, rect.bottom() - 4.0),
                            Vec2::new(4.0, 4.0),
                        ),
                        0.0,
                        col,
                    );
                }
            }

            // Interaction (Aegisub 3.5.1 semantics: audio_timing_dialogue.cpp & audio_timing_karaoke.cpp):
            // - Left click: in dialogue mode sets selection start (snapped unless Shift held);
            //   in karaoke mode selects & plays the clicked syllable (Ctrl+Left splits it).
            // - Right click / right drag: in dialogue mode sets selection end (snapped); in karaoke
            //   mode plays the clicked syllable (Ctrl+Right joins with next syllable).
            // - Middle click: plays active selection (or from clicked position to end).
            // - Left drag: drags karaoke syllable boundary, start/end marker, Ctrl+drag slides both
            //   start & end preserving duration, or sweeps selection. Shift disables snapping.
            if state.karaoke_mode
                && let Some(hover_pos) = resp.hover_pos()
                && let Some(ref k) = karaoke
            {
                let hx = hover_pos.x - rect.left();
                let near_boundary = (0..k.syllable_count().saturating_sub(1)).any(|idx| {
                    k.syllable(idx)
                        .is_some_and(|s| (state.viewport.ms_to_x(s.end_ms) - hx).abs() <= 6.0)
                });
                if near_boundary {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
                }
            }
            let (shift_held, ctrl_held) = ui.input(|i| (i.modifiers.shift, i.modifiers.ctrl));
            if let Some(pos) = resp.interact_pointer_pos() {
                let local_x = pos.x - rect.left();
                let local_y = pos.y - rect.top();
                let raw_ms = state.viewport.x_to_ms(local_x).max(0);

                if resp.clicked_by(egui::PointerButton::Middle) {
                    let sel = state.active_selection;
                    let range = if raw_ms >= sel.start_ms
                        && raw_ms <= sel.end_ms
                        && sel.end_ms > sel.start_ms
                    {
                        sel
                    } else {
                        TimeRangeMs {
                            start_ms: raw_ms,
                            end_ms: (raw_ms + 5_000).min(provider.duration_ms().max(raw_ms)),
                        }
                    };
                    action = Some(AudioPanelAction::PlayRange(range));
                } else if resp.clicked_by(egui::PointerButton::Primary) {
                    let mut handled_kara = false;
                    if state.karaoke_mode
                        && let Some(k) = karaoke.as_deref_mut()
                    {
                        let count = k.syllable_count();
                        for idx in 0..count {
                            if let Some(syl) = k.syllable(idx)
                                && raw_ms >= syl.start_ms
                                && raw_ms <= syl.end_ms
                            {
                                let chars = syl.text.chars().count();
                                k.set_active_syllable(idx);
                                if ctrl_held {
                                    if chars >= 2 && k.split_at(idx, chars / 2).is_ok() {
                                        action = Some(AudioPanelAction::KaraokeCommit);
                                    }
                                } else if let Some((s, e)) = k.play_syllable_range(idx) {
                                    action = Some(AudioPanelAction::PlayRange(TimeRangeMs {
                                        start_ms: s,
                                        end_ms: e,
                                    }));
                                }
                                handled_kara = true;
                                break;
                            }
                        }
                    }
                    if !handled_kara {
                        let (ms, hint) = apply_snap(raw_ms, shift_held, state, markers);
                        state.active_selection.start_ms = ms;
                        if state.active_selection.end_ms < ms {
                            state.active_selection.end_ms = ms;
                        }
                        state.start_snapped_keyframe_ms =
                            hint.filter(|h| h.is_keyframe).map(|h| h.time_ms);
                        state.active_snap_hint = hint;
                        action = Some(AudioPanelAction::SelectionChanged(state.active_selection));
                    }
                } else if resp.clicked_by(egui::PointerButton::Secondary) {
                    let mut handled_kara = false;
                    if state.karaoke_mode
                        && let Some(k) = karaoke.as_deref_mut()
                    {
                        let count = k.syllable_count();
                        for idx in 0..count {
                            if let Some(syl) = k.syllable(idx)
                                && raw_ms >= syl.start_ms
                                && raw_ms <= syl.end_ms
                            {
                                k.set_active_syllable(idx);
                                if ctrl_held && idx + 1 < count {
                                    if k.join_range(idx, idx + 1).is_ok() {
                                        action = Some(AudioPanelAction::KaraokeCommit);
                                    }
                                } else if let Some((s, e)) = k.play_syllable_range(idx) {
                                    action = Some(AudioPanelAction::PlayRange(TimeRangeMs {
                                        start_ms: s,
                                        end_ms: e,
                                    }));
                                }
                                handled_kara = true;
                                break;
                            }
                        }
                    }
                    if !handled_kara {
                        let (ms, hint) = apply_snap(raw_ms, shift_held, state, markers);
                        state.active_selection.end_ms = ms;
                        if state.active_selection.start_ms > ms {
                            state.active_selection.start_ms = ms;
                        }
                        state.end_snapped_keyframe_ms =
                            hint.filter(|h| h.is_keyframe).map(|h| h.time_ms);
                        state.active_snap_hint = hint;
                        action = Some(AudioPanelAction::SelectionChanged(state.active_selection));
                    }
                }

                if resp.drag_started_by(egui::PointerButton::Secondary) && !state.karaoke_mode {
                    let (ms, hint) = apply_snap(raw_ms, shift_held, state, markers);
                    state.active_selection.end_ms = ms.max(state.active_selection.start_ms);
                    state.dragging = Some(DragTarget::End);
                    state.end_snapped_keyframe_ms =
                        hint.filter(|h| h.is_keyframe).map(|h| h.time_ms);
                    state.active_snap_hint = hint;
                    action = Some(AudioPanelAction::SelectionChanged(state.active_selection));
                } else if resp.drag_started_by(egui::PointerButton::Primary) {
                    let mut hit_kara: Option<usize> = None;
                    if state.karaoke_mode
                        && let Some(k) = karaoke.as_deref()
                    {
                        let bounds = k.boundaries_ms();
                        let mut best_dx = 7.0_f32;
                        for (b_idx, &b_ms) in bounds
                            .iter()
                            .enumerate()
                            .take(bounds.len().saturating_sub(1))
                            .skip(1)
                        {
                            let bx = state.viewport.ms_to_x(b_ms);
                            let dx = (local_x - bx).abs();
                            if dx < best_dx {
                                best_dx = dx;
                                hit_kara = Some(b_idx);
                            }
                        }
                    }
                    if let Some(b_idx) = hit_kara
                        && let Some(k) = karaoke.as_deref_mut()
                        && k.begin_drag_boundary(b_idx).is_ok()
                    {
                        state.karaoke_dragging_boundary = Some(b_idx);
                    } else if ctrl_held {
                        state.dragging = Some(DragTarget::Both {
                            anchor_offset_ms: raw_ms - state.active_selection.start_ms,
                        });
                    } else {
                        let k_bounds = karaoke
                            .as_deref()
                            .map_or(&[][..], KaraokeTimingController::boundaries_ms);
                        match state.frame_layout.hit_test(
                            local_x,
                            local_y,
                            6.0,
                            &state.viewport,
                            state.active_selection,
                            k_bounds,
                        ) {
                            HitTarget::StartMarker => state.dragging = Some(DragTarget::Start),
                            HitTarget::EndMarker => state.dragging = Some(DragTarget::End),
                            _ => {
                                let (ms, hint) = apply_snap(raw_ms, shift_held, state, markers);
                                state.active_selection.start_ms = ms;
                                if state.active_selection.end_ms < ms {
                                    state.active_selection.end_ms = ms;
                                }
                                state.dragging = Some(DragTarget::End);
                                state.active_snap_hint = hint;
                                action = Some(AudioPanelAction::SelectionChanged(
                                    state.active_selection,
                                ));
                            }
                        }
                    }
                }
                if resp.dragged() {
                    if state.karaoke_dragging_boundary.is_some()
                        && let Some(k) = karaoke.as_deref_mut()
                    {
                        #[allow(clippy::cast_possible_truncation)]
                        let snap_ms = (f64::from(state.snap_distance_px) * state.viewport.ms_per_px)
                            .round() as i64;
                        let _ = k.update_drag_boundary(
                            raw_ms,
                            &markers.keyframes_ms,
                            if state.auto_snap_keyframes {
                                snap_ms
                            } else {
                                0
                            },
                            shift_held,
                        );
                    } else if let Some(target) = state.dragging {
                        match target {
                            DragTarget::Start => {
                                let (ms, hint) = apply_snap(raw_ms, shift_held, state, markers);
                                state.active_snap_hint = hint;
                                state.start_snapped_keyframe_ms =
                                    hint.filter(|h| h.is_keyframe).map(|h| h.time_ms);
                                state.active_selection.start_ms =
                                    ms.min(state.active_selection.end_ms);
                            }
                            DragTarget::End => {
                                let (ms, hint) = apply_snap(raw_ms, shift_held, state, markers);
                                state.active_snap_hint = hint;
                                state.end_snapped_keyframe_ms =
                                    hint.filter(|h| h.is_keyframe).map(|h| h.time_ms);
                                state.active_selection.end_ms =
                                    ms.max(state.active_selection.start_ms);
                            }
                            DragTarget::Both { anchor_offset_ms } => {
                                let dur = (state.active_selection.end_ms
                                    - state.active_selection.start_ms)
                                    .max(0);
                                let wanted_start = (raw_ms - anchor_offset_ms).max(0);
                                let (snapped_start, hint) =
                                    apply_snap(wanted_start, shift_held, state, markers);
                                state.active_snap_hint = hint;
                                state.start_snapped_keyframe_ms =
                                    hint.filter(|h| h.is_keyframe).map(|h| h.time_ms);
                                state.end_snapped_keyframe_ms = None;
                                state.active_selection.start_ms = snapped_start.max(0);
                                state.active_selection.end_ms =
                                    state.active_selection.start_ms + dur;
                            }
                        }
                        action = Some(AudioPanelAction::SelectionChanged(state.active_selection));
                    }
                }
                if resp.drag_stopped() {
                    if state.karaoke_dragging_boundary.take().is_some()
                        && let Some(k) = karaoke.as_deref_mut()
                    {
                        k.end_drag_boundary();
                        action = Some(AudioPanelAction::KaraokeCommit);
                    }
                    state.dragging = None;
                    state.active_snap_hint = None;
                }
            } else if state.dragging.is_none() && state.karaoke_dragging_boundary.is_none() {
                state.active_snap_hint = None;
            }

            // 2b. Karaoke syllable bar (Aegisub-style `[✕][✓] | ta | da | bou | tto |` under audio):
            //     Cancel/Accept on the left, clickable syllables with blue dividers; clicking between
            //     letters in the active syllable splits it at that exact letter boundary.
            if kara_bar_h > 0.0
                && let Some(k) = karaoke.as_deref_mut()
            {
                let is_light_pal = u16::from(palette.grid_bg.r)
                    + u16::from(palette.grid_bg.g)
                    + u16::from(palette.grid_bg.b)
                    > 384;
                let (kbar_rect, kbar_resp) =
                    ui.allocate_exact_size(Vec2::new(canvas_w, kara_bar_h), Sense::click());
                let kp = ui.painter_at(kbar_rect);
                let bar_bg = if is_light_pal {
                    Color32::from_rgb(252, 253, 255)
                } else {
                    Color32::from_rgb(24, 28, 38)
                };
                let bar_border = if is_light_pal {
                    Color32::from_rgb(180, 192, 208)
                } else {
                    Color32::from_rgb(72, 82, 102)
                };
                kp.rect_filled(kbar_rect, 0.0, bar_bg);
                kp.rect_stroke(
                    kbar_rect,
                    0.0,
                    Stroke::new(1.0, bar_border),
                    egui::StrokeKind::Inside,
                );
                // Left-side [✕] Cancel and [✓] Accept buttons inside the syllable bar (matching Aegisub).
                let cancel_r = Rect::from_min_size(
                    Pos2::new(kbar_rect.left() + 2.0, kbar_rect.top() + 2.0),
                    Vec2::new(18.0, (kara_bar_h - 4.0).max(12.0)),
                );
                let accept_r = Rect::from_min_size(
                    Pos2::new(cancel_r.right() + 2.0, kbar_rect.top() + 2.0),
                    Vec2::new(18.0, (kara_bar_h - 4.0).max(12.0)),
                );
                kp.rect_stroke(
                    cancel_r,
                    2.0,
                    Stroke::new(1.0, bar_border),
                    egui::StrokeKind::Inside,
                );
                kp.text(
                    cancel_r.center(),
                    Align2::CENTER_CENTER,
                    "✕",
                    FontId::proportional(11.0),
                    Color32::from_rgb(212, 68, 68),
                );
                kp.rect_stroke(
                    accept_r,
                    2.0,
                    Stroke::new(1.0, bar_border),
                    egui::StrokeKind::Inside,
                );
                kp.text(
                    accept_r.center(),
                    Align2::CENTER_CENTER,
                    "✓",
                    FontId::proportional(11.0),
                    Color32::from_rgb(46, 168, 72),
                );
                if kbar_resp.clicked()
                    && let Some(cp) = kbar_resp.interact_pointer_pos()
                {
                    if cancel_r.contains(cp) {
                        action = Some(AudioPanelAction::KaraokeCancel);
                    } else if accept_r.contains(cp) {
                        action = Some(AudioPanelAction::KaraokeCommit);
                    }
                }
                let text_area = Rect::from_min_max(
                    Pos2::new(accept_r.right() + 4.0, kbar_rect.top() + 1.0),
                    Pos2::new(kbar_rect.right() - 2.0, kbar_rect.bottom() - 1.0),
                );
                let active_syl = k.active_syllable();
                let syl_count = k.syllable_count();
                let click_pos = if kbar_resp.clicked() {
                    kbar_resp.interact_pointer_pos()
                } else {
                    None
                };
                let divider_col = Color32::from_rgb(32, 128, 224);
                let text_col = if is_light_pal {
                    Color32::from_rgb(16, 18, 24)
                } else {
                    Color32::from_rgb(232, 236, 244)
                };
                let active_fill = if is_light_pal {
                    Color32::from_rgb(224, 240, 255)
                } else {
                    Color32::from_rgb(44, 62, 88)
                };
                let font_id = FontId::monospace(12.5);
                let kp_text = kp.with_clip_rect(text_area);
                let mut cur_x = text_area.left() + 4.0;
                let mut divider_xs: Vec<(usize, f32)> = Vec::with_capacity(syl_count);
                let mut syl_rects: Vec<(usize, Rect)> = Vec::with_capacity(syl_count);

                for idx in 0..syl_count {
                    let Some(syl) = k.syllable(idx) else {
                        continue;
                    };
                    let galley = ui.ctx().fonts_mut(|f| {
                        f.layout_no_wrap(syl.text.to_owned(), font_id.clone(), text_col)
                    });
                    let gw = galley.size().x.max(10.0);
                    let cell_w = gw + 8.0;
                    let srect = Rect::from_min_max(
                        Pos2::new(cur_x, text_area.top()),
                        Pos2::new(cur_x + cell_w, text_area.bottom()),
                    );
                    if idx == active_syl {
                        kp_text.rect_filled(srect, 0.0, active_fill);
                    }
                    kp_text.galley(
                        Pos2::new(srect.left() + 4.0, srect.center().y - galley.size().y * 0.5),
                        galley,
                        text_col,
                    );
                    syl_rects.push((idx, srect));
                    cur_x += cell_w;
                    if idx + 1 < syl_count {
                        let dx = snap_px(cur_x, ppp);
                        kp_text.line_segment(
                            [
                                Pos2::new(dx, text_area.top()),
                                Pos2::new(dx, text_area.bottom()),
                            ],
                            Stroke::new(1.5, divider_col),
                        );
                        divider_xs.push((idx, dx));
                    }
                }

                if let Some(cp) = click_pos
                    && text_area.contains(cp)
                {
                    // Clicking on a blue divider removes that split (joins idx with idx + 1).
                    if let Some((join_idx, _)) = divider_xs
                        .iter()
                        .copied()
                        .find(|&(_, dx)| (cp.x - dx).abs() <= 4.5)
                    {
                        let _ = k.join_range(join_idx, join_idx + 1);
                    } else if let Some((idx, srect)) =
                        syl_rects.iter().copied().find(|&(_, r)| r.contains(cp))
                        && let Some(syl) = k.syllable(idx)
                    {
                        let chars = syl.text.chars().count();
                        let inner_w = (srect.width() - 8.0).max(1.0);
                        let frac = ((cp.x - (srect.left() + 4.0)) / inner_w).clamp(0.0, 1.0);
                        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                        let split_char = (frac * chars as f32).round() as usize;
                        if chars >= 2 && split_char >= 1 && split_char < chars {
                            let _ = k.split_at(idx, split_char);
                            if let Some((ns, ne)) = k.play_syllable_range(idx) {
                                action = Some(AudioPanelAction::PlayRange(TimeRangeMs {
                                    start_ms: ns,
                                    end_ms: ne,
                                }));
                            }
                        } else {
                            k.set_active_syllable(idx);
                            if let Some((ns, ne)) = k.play_syllable_range(idx) {
                                state.active_selection = TimeRangeMs {
                                    start_ms: ns,
                                    end_ms: ne,
                                };
                                action = Some(AudioPanelAction::PlayRange(TimeRangeMs {
                                    start_ms: ns,
                                    end_ms: ne,
                                }));
                            }
                        }
                    }
                }
                // Next / Previous syllable keys (Left / Right) when not typing in a text field.
                if !ui.ctx().egui_wants_keyboard_input() && syl_count > 0 {
                    let (prev_k, next_k) = ui.input(|i| {
                        let no_mod = !i.modifiers.ctrl && !i.modifiers.alt && !i.modifiers.shift;
                        (
                            no_mod && i.key_pressed(egui::Key::ArrowLeft),
                            no_mod && i.key_pressed(egui::Key::ArrowRight),
                        )
                    });
                    if prev_k && active_syl > 0 {
                        let nidx = active_syl - 1;
                        k.set_active_syllable(nidx);
                        if let Some((s, e)) = k.play_syllable_range(nidx) {
                            action = Some(AudioPanelAction::PlayRange(TimeRangeMs {
                                start_ms: s,
                                end_ms: e,
                            }));
                        }
                    } else if next_k && active_syl + 1 < syl_count {
                        let nidx = active_syl + 1;
                        k.set_active_syllable(nidx);
                        if let Some((s, e)) = k.play_syllable_range(nidx) {
                            action = Some(AudioPanelAction::PlayRange(TimeRangeMs {
                                start_ms: s,
                                end_ms: e,
                            }));
                        }
                    }
                }
            }

            // Snap halo + "KF" badge ONLY while actively dragging (never in the static view).
            if state.dragging.is_some()
                && let Some(hint) = state.active_snap_hint
            {
                let hx = snap_px(rect.left() + state.viewport.ms_to_x(hint.time_ms), ppp);
                if hx >= rect.left() && hx <= rect.right() {
                    let halo_col = if hint.is_keyframe {
                        Color32::from_rgba_unmultiplied(255, 48, 200, 68)
                    } else {
                        Color32::from_rgba_unmultiplied(96, 184, 255, 68)
                    };
                    let badge_bg = if hint.is_keyframe {
                        Color32::from_rgb(214, 36, 168)
                    } else {
                        Color32::from_rgb(48, 122, 210)
                    };
                    painter.rect_filled(
                        Rect::from_center_size(
                            Pos2::new(hx, rect.center().y),
                            Vec2::new(7.0, rect.height()),
                        ),
                        0.0,
                        halo_col,
                    );
                    let badge_rect = Rect::from_min_size(
                        Pos2::new((hx + 3.0).min(rect.right() - 22.0), rect.top() + 3.0),
                        Vec2::new(20.0, 13.0),
                    );
                    painter.rect_filled(badge_rect, 2.0, badge_bg);
                    painter.text(
                        badge_rect.center(),
                        Align2::CENTER_CENTER,
                        if hint.is_keyframe { "KF" } else { "LN" },
                        FontId::proportional(8.5),
                        Color32::WHITE,
                    );
                }
            }

            // 3. Dark horizontal scrollbar under waveform/spectrum with draggable blue thumb.
            let (sb_rect, sb_resp) =
                ui.allocate_exact_size(Vec2::new(canvas_w, scrollbar_h), Sense::click_and_drag());
            let sbp = ui.painter_at(sb_rect);
            sbp.rect_filled(sb_rect, 0.0, Color32::from_rgb(24, 28, 36));
            let total_dur = provider.duration_ms().max(1) as f32;
            let vis_frac = (span_ms as f32 / total_dur).clamp(0.05, 1.0);
            let pos_frac = (vis.start_ms.max(0) as f32 / total_dur).clamp(0.0, 1.0 - vis_frac);
            let thumb_w = (sb_rect.width() * vis_frac).max(24.0);
            let thumb_x = sb_rect.left() + pos_frac * (sb_rect.width() - thumb_w).max(0.0);
            let thumb_rect = Rect::from_min_size(
                Pos2::new(thumb_x, sb_rect.top() + 1.5),
                Vec2::new(thumb_w, (scrollbar_h - 3.0).max(4.0)),
            );
            sbp.rect_filled(thumb_rect, 2.0, Color32::from_rgb(56, 136, 226));
            if (sb_resp.clicked() || sb_resp.dragged())
                && let Some(ppos) = sb_resp.interact_pointer_pos()
            {
                let frac = ((ppos.x - sb_rect.left()) / sb_rect.width().max(1.0)).clamp(0.0, 1.0);
                #[allow(clippy::cast_possible_truncation)]
                let new_start = (frac * total_dur) as i64;
                state.viewport.scroll_ms = new_start.max(0) as f64;
                state.viewport.target_scroll_ms = state.viewport.scroll_ms;
                if state.play_cursor_ms.is_some() {
                    state.user_scrolled_during_playback = true;
                }
            }
        });

        // Right-hand strip: 3 aligned vertical sliders (H-zoom, V-zoom, Volume) with blue bar
        // thumbs + pink Link icon toggle below them (matching Aegisub).
        ui.vertical(|ui| {
            let slider_h = (total_canvas_h - 20.0).max(44.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                if vertical_blue_slider(
                    ui,
                    &mut state.h_zoom,
                    0.25..=8.0,
                    slider_h,
                    palette,
                    "Horizontal zoom",
                ) {
                    state.viewport.ms_per_px = (12.0 / f64::from(state.h_zoom)).clamp(0.5, 200.0);
                }
                let prev_v = state.v_zoom;
                vertical_blue_slider(
                    ui,
                    &mut state.v_zoom,
                    0.25..=4.0,
                    slider_h,
                    palette,
                    "Vertical zoom",
                );
                if state.link_zoom_volume && (state.v_zoom - prev_v).abs() > f32::EPSILON {
                    state.volume = (state.v_zoom / 2.0).clamp(0.0, 2.0);
                }
                vertical_blue_slider(
                    ui,
                    &mut state.volume,
                    0.0..=2.0,
                    slider_h,
                    palette,
                    "Volume",
                );
            });

            // Pink Link toggle button with vector U-bracket icon (no text), aligned under sliders.
            let (lr, lresp) = ui.allocate_exact_size(Vec2::new(52.0, 16.0), Sense::click());
            let lp = ui.painter();
            let is_light = u16::from(palette.grid_bg.r)
                + u16::from(palette.grid_bg.g)
                + u16::from(palette.grid_bg.b)
                > 384;
            let lbg = if state.link_zoom_volume {
                if is_light {
                    Color32::from_rgb(245, 134, 134)
                } else {
                    Color32::from_rgb(176, 86, 98)
                }
            } else if is_light {
                Color32::from_rgb(240, 214, 218)
            } else {
                rgba(palette.toolbar_bg)
            };
            let lbd = if is_light {
                Color32::from_rgb(172, 72, 82)
            } else {
                rgba(palette.border)
            };
            lp.rect_filled(lr, 1.5, lbg);
            lp.rect_stroke(lr, 1.5, Stroke::new(1.0, lbd), egui::StrokeKind::Inside);

            // Vector U-bracket link icon (cyan core with crisp dark outline, like Aegisub).
            let lc = lr.center();
            let outline = Stroke::new(3.0, Color32::from_rgb(28, 42, 60));
            let core = Stroke::new(1.6, Color32::from_rgb(36, 178, 228));
            let u_segs = [
                [
                    Pos2::new(lc.x - 6.0, lc.y - 3.0),
                    Pos2::new(lc.x - 6.0, lc.y + 3.0),
                ],
                [
                    Pos2::new(lc.x - 6.0, lc.y + 3.0),
                    Pos2::new(lc.x + 6.0, lc.y + 3.0),
                ],
                [
                    Pos2::new(lc.x + 6.0, lc.y + 3.0),
                    Pos2::new(lc.x + 6.0, lc.y - 3.0),
                ],
            ];
            for seg in u_segs {
                lp.line_segment(seg, outline);
            }
            for seg in u_segs {
                lp.line_segment(seg, core);
            }
            if lresp
                .on_hover_text("Link vertical zoom and volume")
                .clicked()
            {
                state.link_zoom_volume = !state.link_zoom_volume;
            }
        });
    });

    // Bottom ~20-icon Aegisub audio toolbar (coloured icons + toggles, no text words).
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 1.5;
        if audio_tool_button(
            ui,
            AudioToolIcon::PrevLine,
            false,
            palette,
            "Previous line (Z)",
        ) {
            action = Some(AudioPanelAction::PrevLine);
        }
        if audio_tool_button(ui, AudioToolIcon::NextLine, false, palette, "Next line (X)") {
            action = Some(AudioPanelAction::NextLine);
        }
        ui.separator();
        if audio_tool_button(
            ui,
            AudioToolIcon::PlaySel,
            false,
            palette,
            "Play selection (S)",
        ) {
            action = Some(AudioPanelAction::Play(PlayRangeKind::Selection));
        }
        if audio_tool_button(
            ui,
            AudioToolIcon::PlayLine,
            false,
            palette,
            "Play current line (R)",
        ) {
            action = Some(AudioPanelAction::Play(PlayRangeKind::Selection));
        }
        if audio_tool_button(ui, AudioToolIcon::Stop, false, palette, "Stop audio (H)") {
            action = Some(AudioPanelAction::Stop);
        }
        ui.separator();
        if audio_tool_button(
            ui,
            AudioToolIcon::PlayBeforeStart,
            false,
            palette,
            "Play 500ms before start (Q)",
        ) {
            action = Some(AudioPanelAction::Play(PlayRangeKind::BeforeStart500ms));
        }
        if audio_tool_button(
            ui,
            AudioToolIcon::PlayAfterStart,
            false,
            palette,
            "Play 500ms after start (E)",
        ) {
            action = Some(AudioPanelAction::Play(PlayRangeKind::First500ms));
        }
        if audio_tool_button(
            ui,
            AudioToolIcon::PlayFirst500,
            false,
            palette,
            "Play first 500ms of selection",
        ) {
            action = Some(AudioPanelAction::Play(PlayRangeKind::First500ms));
        }
        if audio_tool_button(
            ui,
            AudioToolIcon::PlayLast500,
            false,
            palette,
            "Play last 500ms of selection (D)",
        ) {
            action = Some(AudioPanelAction::Play(PlayRangeKind::Last500ms));
        }
        if audio_tool_button(
            ui,
            AudioToolIcon::PlayBeforeEnd,
            false,
            palette,
            "Play 500ms before end",
        ) {
            action = Some(AudioPanelAction::Play(PlayRangeKind::Last500ms));
        }
        if audio_tool_button(
            ui,
            AudioToolIcon::PlayAfterEnd,
            false,
            palette,
            "Play 500ms after end (W)",
        ) {
            action = Some(AudioPanelAction::Play(PlayRangeKind::AfterEnd500ms));
        }
        if audio_tool_button(
            ui,
            AudioToolIcon::PlayToEnd,
            false,
            palette,
            "Play from selection to end of audio (T)",
        ) {
            action = Some(AudioPanelAction::PlayToEnd);
        }
        ui.separator();
        if audio_tool_button(
            ui,
            AudioToolIcon::Commit,
            false,
            palette,
            "Commit timing (G)",
        ) {
            action = Some(if state.karaoke_mode {
                AudioPanelAction::KaraokeCommit
            } else {
                AudioPanelAction::Commit
            });
        }
        if audio_tool_button(
            ui,
            AudioToolIcon::CommitNext,
            false,
            palette,
            "Commit and go to next line",
        ) {
            action = Some(AudioPanelAction::CommitAndNext);
        }
        if audio_tool_button(ui, AudioToolIcon::LeadIn, false, palette, "Add lead-in (C)") {
            if let Some(tc) = timing {
                tc.add_lead_in();
            }
            action = Some(AudioPanelAction::AddLeadIn);
        }
        if audio_tool_button(
            ui,
            AudioToolIcon::LeadOut,
            false,
            palette,
            "Add lead-out (V)",
        ) {
            action = Some(AudioPanelAction::AddLeadOut);
        }
        ui.separator();
        if audio_tool_button(
            ui,
            AudioToolIcon::AutoCommit,
            state.auto_commit,
            palette,
            "Auto-commit changes",
        ) {
            state.auto_commit = !state.auto_commit;
        }
        if audio_tool_button(
            ui,
            AudioToolIcon::AutoNext,
            state.auto_next,
            palette,
            "Auto-go to next line on commit",
        ) {
            state.auto_next = !state.auto_next;
        }
        if audio_tool_button(
            ui,
            AudioToolIcon::AutoScroll,
            state.auto_scroll,
            palette,
            "Auto-scroll audio to active line",
        ) {
            state.auto_scroll = !state.auto_scroll;
        }
        if audio_tool_button(
            ui,
            AudioToolIcon::Spectrum,
            state.spectrum_mode,
            palette,
            "Toggle Spectrum / Waveform display",
        ) {
            state.spectrum_mode = !state.spectrum_mode;
        }
        if state.spectrum_mode {
            let (frect, fresp) = ui.allocate_exact_size(Vec2::new(26.0, 19.0), Sense::click());
            let fp = ui.painter();
            if fresp.hovered() {
                fp.rect_filled(frect, 2.0, rgba(palette.hover));
                fp.rect_stroke(
                    frect,
                    2.0,
                    Stroke::new(1.0, rgba(palette.border)),
                    egui::StrokeKind::Inside,
                );
            }
            let fg = rgba(palette.text_primary);
            let fgen = state.galley_epoch.sync(ui.ctx());
            if state.freq_scale_galley_key != (fg, fgen) {
                state.freq_scale_galleys = std::array::from_fn(|_| None);
                state.freq_scale_galley_key = (fg, fgen);
            }
            let fidx = match state.spectrum_freq_scale {
                SpectrumFreqScale::Linear => 0,
                SpectrumFreqScale::Log => 1,
                SpectrumFreqScale::Mel => 2,
            };
            let galley = if let Some(ref existing) = state.freq_scale_galleys[fidx] {
                Arc::clone(existing)
            } else {
                let built = ui.fonts_mut(|f| {
                    f.layout_no_wrap(
                        state.spectrum_freq_scale.short_label().to_owned(),
                        FontId::proportional(10.0),
                        fg,
                    )
                });
                state.freq_scale_galleys[fidx] = Some(Arc::clone(&built));
                built
            };
            let gpos = frect.center() - galley.size() * 0.5;
            fp.galley(gpos, galley, fg);
            if fresp
                .on_hover_text("Spectrum frequency mapping (Linear / Log / Mel)")
                .clicked()
            {
                state.spectrum_freq_scale = state.spectrum_freq_scale.next();
            }
        }
        if audio_tool_button(
            ui,
            AudioToolIcon::Karaoke,
            state.karaoke_mode,
            palette,
            "Toggle Karaoke timing mode",
        ) {
            state.karaoke_mode = !state.karaoke_mode;
        }
        let _ = karaoke;
        if audio_tool_button(
            ui,
            AudioToolIcon::OptionsWrench,
            false,
            palette,
            "Audio timing options",
        ) {
            action = Some(AudioPanelAction::OpenTimingOptions);
        }
    });

    action
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui_kittest::Harness;
    use i18n_catalog::Locale;
    use theme::ThemeSpec;

    struct SineProvider;
    impl AudioColumnProvider for SineProvider {
        fn duration_ms(&self) -> i64 {
            120_000
        }
        fn query_columns_into(
            &self,
            start_ms: i64,
            end_ms: i64,
            width_px: usize,
            out: &mut Vec<PeakBucket>,
        ) {
            out.clear();
            let span = (end_ms - start_ms).max(1) as f32;
            for i in 0..width_px {
                let t = (start_ms as f32) + span * (i as f32 / width_px.max(1) as f32);
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let v = ((t * 0.02).sin().abs() * 20_000.0) as i16;
                out.push(PeakBucket {
                    min: -v,
                    max: v,
                    rms: v.unsigned_abs(),
                });
            }
        }
    }

    #[test]
    fn audio_panel_uploads_texture_once_and_zero_when_unchanged() {
        let mut state = AudioPanelState::new(120_000);
        let provider = SineProvider;
        let markers = TimelineMarkerIndex::new(vec![1000, 3000, 5000], vec![0, 2000, 4000]);
        let pal = theme::palette(ThemeSpec::Light);
        let cat = Catalog::for_locale(Locale::En);
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
        let mut inited = false;

        let mut harness = Harness::builder()
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                if !inited {
                    ui.ctx().set_fonts(fonts.clone());
                    inited = true;
                }
                let _ = show_audio_panel(
                    ui, &mut state, &provider, &markers, None, None, &pal, 1, &cat,
                );
                assert_eq!(state.texture_uploads(), 1);
            });
        harness.run();
        harness.step();
    }

    fn flatten(shape: &egui::epaint::Shape, out: &mut Vec<egui::epaint::Shape>) {
        if let egui::epaint::Shape::Vec(v) = shape {
            for s in v {
                flatten(s, out);
            }
        } else {
            out.push(shape.clone());
        }
    }

    /// The active-line selection overlay, its start/end markers and the keyframe lines must be
    /// painted over the decoded audio in both spectrum and waveform mode.
    #[test]
    fn selection_overlay_markers_and_keyframes_are_painted_in_both_modes() {
        let pal = theme::palette(ThemeSpec::Dark);
        let cat = Catalog::for_locale(Locale::En);
        let markers = TimelineMarkerIndex::new(vec![58_500, 59_700, 61_000], vec![57_900, 60_800]);
        for spectrum in [true, false] {
            let mut state = AudioPanelState::new(120_000);
            state.spectrum_mode = spectrum;
            state.viewport.scroll_ms = 55_000.0;
            state.active_selection = TimeRangeMs {
                start_ms: 57_900,
                end_ms: 60_800,
            };
            let ctx = egui::Context::default();
            ctx.set_fonts(ui_theme::build_font_definitions(
                &ui_theme::FontConfig::default(),
            ));
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 300.0))),
                ..Default::default()
            };
            let mut shapes = Vec::new();
            for _ in 0..2 {
                let mut out = ctx.run_ui(raw.clone(), |ui| {
                    let _ = show_audio_panel(
                        ui,
                        &mut state,
                        &SineProvider,
                        &markers,
                        None,
                        None,
                        &pal,
                        1,
                        &cat,
                    );
                });
                out.textures_delta.clear();
                shapes.clear();
                for cs in &out.shapes {
                    flatten(&cs.shape, &mut shapes);
                }
            }
            // Initial zoom shows several seconds, not a sliver.
            let vis = state.viewport.visible_range_ms();
            assert!(
                vis.end_ms - vis.start_ms >= 6_000,
                "visible span too small: {vis:?}"
            );
            let sel = role_color(ColorRole::SelectionFill, &pal);
            assert!(sel.a() >= 96, "selection overlay must be clearly visible");
            let has_fill = shapes.iter().any(|s| {
                matches!(s, egui::epaint::Shape::Rect(r) if r.fill == sel && r.rect.width() > 20.0)
            });
            assert!(
                has_fill,
                "selection overlay not painted (spectrum={spectrum})"
            );
            let line_colours: Vec<egui::Color32> = shapes
                .iter()
                .filter_map(|s| match s {
                    egui::epaint::Shape::LineSegment { stroke, .. } => Some(stroke.color),
                    _ => None,
                })
                .collect();
            // Bright pink keyframe lines (theme-independent so they stay visible over any audio).
            let key = Color32::from_rgb(196, 68, 228);
            assert!(
                line_colours.iter().filter(|&&c| c == key).count() >= 2,
                "keyframe lines not painted (spectrum={spectrum})"
            );
            for c in [
                Color32::from_rgb(238, 72, 72),
                Color32::from_rgb(64, 148, 255),
            ] {
                assert!(
                    line_colours.contains(&c),
                    "selection start/end marker {c:?} missing (spectrum={spectrum})"
                );
            }
        }
    }

    /// Regression: the cached ruler labels must never survive a font-atlas rebuild.
    #[test]
    fn ruler_galleys_are_fresh_after_atlas_rebuild() {
        let pal = theme::palette(ThemeSpec::Dark);
        let cat = Catalog::for_locale(Locale::En);
        let markers = TimelineMarkerIndex::new(vec![], vec![]);
        let mut state = AudioPanelState::new(120_000);
        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1000.0, 300.0))),
            ..Default::default()
        };
        let mut frame = |ctx: &egui::Context| {
            let mut out = ctx.run_ui(raw.clone(), |ui| {
                let _ = show_audio_panel(
                    ui,
                    &mut state,
                    &SineProvider,
                    &markers,
                    None,
                    None,
                    &pal,
                    1,
                    &cat,
                );
            });
            out.textures_delta.clear();
            let labels = ui_theme::galley_check::text_galleys(&out.shapes)
                .iter()
                .filter(|g| g.job.text.starts_with("0:00:"))
                .count();
            assert!(labels > 0, "ruler label missing");
            ui_theme::galley_check::count_stale(ctx, &out.shapes)
        };
        assert_eq!(frame(&ctx), 0);
        assert_eq!(frame(&ctx), 0);
        ctx.set_pixels_per_point(1.5);
        assert_eq!(frame(&ctx), 0);
        ctx.set_fonts(egui::FontDefinitions::default());
        assert_eq!(frame(&ctx), 0);
        assert_eq!(frame(&ctx), 0);
    }

    struct SpeechLikePcmProvider {
        samples: Vec<i16>,
        sr: u32,
    }
    impl SpeechLikePcmProvider {
        fn new(duration_ms: i64, sr: u32) -> Self {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let len = ((duration_ms.max(100) as u64 * u64::from(sr)) / 1_000) as usize;
            let mut samples = Vec::with_capacity(len);
            let mut rng = 0x1234_5678u32;
            for i in 0..len {
                rng = rng.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let noise = ((rng >> 16) as f32 / 32_768.0 - 1.0) * 0.015;
                let t = i as f32 / sr as f32;
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let env = if ((t * 2.5) as usize).is_multiple_of(3) {
                    0.05
                } else {
                    0.65
                };
                let s = noise
                    + env
                        * (0.5 * (std::f32::consts::TAU * 175.0 * t).sin()
                            + 0.3 * (std::f32::consts::TAU * 720.0 * t).sin()
                            + 0.2 * (std::f32::consts::TAU * 2_200.0 * t).sin());
                #[allow(clippy::cast_possible_truncation)]
                samples.push((s.clamp(-1.0, 1.0) * 30_000.0) as i16);
            }
            Self { samples, sr }
        }
    }
    impl AudioColumnProvider for SpeechLikePcmProvider {
        fn duration_ms(&self) -> i64 {
            #[allow(clippy::cast_possible_wrap)]
            let n = self.samples.len() as i64;
            (n * 1_000) / i64::from(self.sr.max(1))
        }
        fn sample_rate(&self) -> u32 {
            self.sr
        }
        fn read_mono_i16(&self, start_sample: usize, count: usize, out: &mut Vec<i16>) {
            out.clear();
            if start_sample >= self.samples.len() {
                return;
            }
            let end = (start_sample + count).min(self.samples.len());
            out.extend_from_slice(&self.samples[start_sample..end]);
        }
        fn query_columns_into(
            &self,
            start_ms: i64,
            end_ms: i64,
            width_px: usize,
            out: &mut Vec<PeakBucket>,
        ) {
            out.clear();
            let span = (end_ms - start_ms).max(1) as f64;
            let sr_f = f64::from(self.sr);
            let n = self.samples.len();
            for col in 0..width_px {
                let t0 = start_ms as f64 + (col as f64 / width_px.max(1) as f64) * span;
                let t1 = start_ms as f64 + ((col + 1) as f64 / width_px.max(1) as f64) * span;
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let s0 = ((t0.max(0.0) * sr_f) / 1_000.0) as usize;
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let s1 = (((t1.max(0.0) * sr_f) / 1_000.0) as usize).max(s0 + 1);
                if s0 >= n {
                    out.push(PeakBucket {
                        min: 0,
                        max: 0,
                        rms: 0,
                    });
                    continue;
                }
                let mut mn = i16::MAX;
                let mut mx = i16::MIN;
                let mut sq = 0u64;
                let slice = &self.samples[s0..s1.min(n)];
                for &s in slice {
                    mn = mn.min(s);
                    mx = mx.max(s);
                    let v = i64::from(s);
                    sq = sq.saturating_add((v * v).unsigned_abs());
                }
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let rms = ((sq as f64 / slice.len().max(1) as f64).sqrt()) as u16;
                out.push(PeakBucket {
                    min: mn,
                    max: mx,
                    rms,
                });
            }
        }
    }

    #[test]
    fn column_computation_counts_zero_on_idle_and_n_on_scroll() {
        let provider = SpeechLikePcmProvider::new(30_000, 16_000);
        let markers = TimelineMarkerIndex::new(vec![1_000, 2_500, 4_000], vec![500, 2_000]);
        let pal = theme::palette(ThemeSpec::Dark);
        let cat = Catalog::for_locale(Locale::En);
        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(600.0, 200.0))),
            ..Default::default()
        };

        let mut state = AudioPanelState::new(30_000);
        state.viewport.ms_per_px = 5.0; // 1 px = 5 ms
        state.spectrum_mode = true;

        // Frame 1: full screen computed.
        let mut out1 = ctx.run_ui(raw.clone(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let _ = show_audio_panel(
                    ui, &mut state, &provider, &markers, None, None, &pal, 1, &cat,
                );
            });
        });
        out1.textures_delta.clear();
        assert!(state.last_computed_columns() > 100);
        let uploads_after_first = state.texture_uploads();

        // Frame 2: idle -> 0 columns computed, 0 texture uploads.
        let mut out2 = ctx.run_ui(raw.clone(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let _ = show_audio_panel(
                    ui, &mut state, &provider, &markers, None, None, &pal, 1, &cat,
                );
            });
        });
        out2.textures_delta.clear();
        assert_eq!(state.last_computed_columns(), 0);
        assert_eq!(state.texture_uploads(), uploads_after_first);

        // Frame 3: scroll right by exactly 12 px (60 ms at 5 ms/px) -> computes only 12 columns.
        state.viewport.scroll_ms += 60.0;
        let mut out3 = ctx.run_ui(raw, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let _ = show_audio_panel(
                    ui, &mut state, &provider, &markers, None, None, &pal, 1, &cat,
                );
            });
        });
        out3.textures_delta.clear();
        assert_eq!(state.last_computed_columns(), 12);
    }

    #[test]
    fn snap_inside_outside_shift_and_zoom() {
        let mut state = AudioPanelState::new(30_000);
        state.auto_snap_keyframes = true;
        state.snap_to_lines = true;
        state.snap_distance_px = 10.0;
        state.viewport.ms_per_px = 5.0; // 10 px = 50 ms
        let markers = TimelineMarkerIndex::new(vec![2_000, 4_000], vec![1_500, 3_000]);

        // Inside 50 ms threshold -> snaps to keyframe 2000.
        let (ms, hint) = apply_snap(2_040, false, &state, &markers);
        assert_eq!(ms, 2_000);
        assert_eq!(
            hint,
            Some(SnapHint {
                time_ms: 2_000,
                is_keyframe: true,
            })
        );

        // Outside 50 ms threshold -> no snap.
        let (ms_out, hint_out) = apply_snap(2_060, false, &state, &markers);
        assert_eq!(ms_out, 2_060);
        assert_eq!(hint_out, None);

        // Shift held -> disables snap even inside threshold.
        let (ms_shift, hint_shift) = apply_snap(2_005, true, &state, &markers);
        assert_eq!(ms_shift, 2_005);
        assert_eq!(hint_shift, None);

        // Zoomed out (20 ms/px -> 10 px = 200 ms): 2_060 is now inside threshold.
        state.viewport.ms_per_px = 20.0;
        let (ms_z, hint_z) = apply_snap(2_060, false, &state, &markers);
        assert_eq!(ms_z, 2_000);
        assert!(hint_z.is_some_and(|h| h.is_keyframe));
    }

    #[test]
    fn audio_panel_renders_waveform_spectrum_and_snap_hint_all_themes_100_200_dpi() {
        let provider = SpeechLikePcmProvider::new(12_000, 16_000);
        let markers = TimelineMarkerIndex::new(vec![1_000, 2_500, 4_000], vec![500, 2_200, 3_800]);
        let cat = Catalog::for_locale(Locale::En);
        let themes = [
            ThemeSpec::Light,
            ThemeSpec::Dark,
            ThemeSpec::EyeComfort {
                base: theme::BaseTheme::Dark,
                strength: 65,
            },
        ];

        for spec in themes {
            let pal = theme::palette(spec);
            for ppp in [1.0f32, 2.0f32] {
                for spectrum_mode in [false, true] {
                    let mut state = AudioPanelState::new(12_000);
                    state.spectrum_mode = spectrum_mode;
                    state.viewport.ms_per_px = 5.0;
                    state.active_selection = TimeRangeMs {
                        start_ms: 1_000,
                        end_ms: 2_500,
                    };
                    state.inactive_spans.push(TimeRangeMs {
                        start_ms: 2_600,
                        end_ms: 3_800,
                    });
                    state.dragging = Some(DragTarget::Start);
                    state.active_snap_hint = Some(SnapHint {
                        time_ms: 1_000,
                        is_keyframe: true,
                    });
                    let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
                    let mut inited = false;
                    let mut harness = Harness::builder()
                        .with_size(Vec2::new(720.0, 220.0))
                        .with_pixels_per_point(ppp)
                        .with_accessibility_check(false)
                        .build_ui(|ui| {
                            if !inited {
                                ui.ctx().set_fonts(fonts.clone());
                                inited = true;
                            }
                            let _ = show_audio_panel(
                                ui, &mut state, &provider, &markers, None, None, &pal, 1, &cat,
                            );
                        });
                    harness.run();
                }
            }
        }
    }

    #[test]
    fn shift_wheel_zooms_vertical_and_freq_scale_re_renders_spectrum() {
        let mut state = AudioPanelState::new(30_000);
        state.spectrum_mode = true;
        state.spectrum_freq_scale = SpectrumFreqScale::Linear;
        let provider = SpeechLikePcmProvider::new(30_000, 16_000);
        let markers = TimelineMarkerIndex::new(vec![], vec![]);
        let pal = theme::palette(ThemeSpec::Dark);
        let cat = Catalog::for_locale(Locale::En);
        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        let start_v = state.v_zoom;
        let start_h = state.h_zoom;
        let start_scroll = state.viewport.scroll_ms;

        // Frame 1: renders initial spectrum and establishes hover rect.
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 200.0))),
            ..Default::default()
        };
        let mut out = ctx.run_ui(raw, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let _ = show_audio_panel(
                    ui, &mut state, &provider, &markers, None, None, &pal, 1, &cat,
                );
            });
        });
        out.textures_delta.clear();
        let uploads_1 = state.texture_uploads();

        // Hover waveform and send Shift+wheel up -> v_zoom increases, h_zoom/scroll unchanged.
        let mut raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 200.0))),
            ..Default::default()
        };
        raw.events
            .push(egui::Event::PointerMoved(Pos2::new(200.0, 80.0)));
        raw.events.push(egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: Vec2::new(0.0, 24.0),
            modifiers: egui::Modifiers::SHIFT,
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Unknown,
        });
        let mut out = ctx.run_ui(raw, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let _ = show_audio_panel(
                    ui, &mut state, &provider, &markers, None, None, &pal, 1, &cat,
                );
            });
        });
        out.textures_delta.clear();
        assert!(
            state.v_zoom > start_v,
            "expected Shift+wheel to raise v_zoom (was {start_v}, now {})",
            state.v_zoom
        );
        assert!((state.h_zoom - start_h).abs() < f32::EPSILON);
        assert!((state.viewport.scroll_ms - start_scroll).abs() < 1e-6);

        // Switching frequency scale triggers a fresh spectrum render.
        let uploads_before_scale = state.texture_uploads();
        state.spectrum_freq_scale = SpectrumFreqScale::Mel;
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 200.0))),
            ..Default::default()
        };
        let mut out = ctx.run_ui(raw, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let _ = show_audio_panel(
                    ui, &mut state, &provider, &markers, None, None, &pal, 1, &cat,
                );
            });
        });
        out.textures_delta.clear();
        assert!(
            state.texture_uploads() > uploads_before_scale && uploads_before_scale >= uploads_1
        );
    }

    #[test]
    fn waveform_jump_reuses_cached_peak_tiles() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingProvider {
            calls: AtomicUsize,
        }
        impl AudioColumnProvider for CountingProvider {
            fn duration_ms(&self) -> i64 {
                120_000
            }
            fn query_columns_into(
                &self,
                start_ms: i64,
                end_ms: i64,
                width_px: usize,
                out: &mut Vec<PeakBucket>,
            ) {
                self.calls.fetch_add(1, Ordering::Relaxed);
                out.clear();
                let span = (end_ms - start_ms).max(1) as f64;
                for x in 0..width_px {
                    let t = start_ms as f64 + (x as f64 / width_px.max(1) as f64) * span;
                    #[allow(clippy::cast_possible_truncation)]
                    let amp = ((t / 25.0).sin() * 12_000.0) as i16;
                    out.push(PeakBucket {
                        min: -amp.abs(),
                        max: amp.abs(),
                        rms: amp.unsigned_abs() / 2,
                    });
                }
            }
        }

        let mut state = AudioPanelState::new(120_000);
        state.spectrum_mode = false;
        state.viewport.ms_per_px = 5.0;
        let provider = CountingProvider {
            calls: AtomicUsize::new(0),
        };
        let markers = TimelineMarkerIndex::default();
        let pal = theme::palette(ThemeSpec::Dark);
        let cat = Catalog::for_locale(Locale::En);
        let ctx = egui::Context::default();
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 200.0))),
            ..Default::default()
        };

        let mut render_at = |scroll_ms: f64| {
            state.viewport.scroll_ms = scroll_ms;
            state.viewport.target_scroll_ms = scroll_ms;
            let mut out = ctx.run_ui(raw.clone(), |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let _ = show_audio_panel(
                        ui, &mut state, &provider, &markers, None, None, &pal, 1, &cat,
                    );
                });
            });
            out.textures_delta.clear();
        };

        render_at(1_000.0);
        render_at(40_000.0);
        let calls_after_two_jumps = provider.calls.load(Ordering::Relaxed);
        assert!(calls_after_two_jumps > 0);

        // Jump back to 1_000 ms and 40_000 ms: every tile is cached -> 0 new provider queries!
        render_at(1_000.0);
        render_at(40_000.0);
        assert_eq!(
            provider.calls.load(Ordering::Relaxed),
            calls_after_two_jumps
        );
    }

    struct DynamicSpectrumProvider {
        sample_rate: std::sync::atomic::AtomicU32,
        has_background: std::sync::atomic::AtomicBool,
        reader: TilePcmReader,
    }

    impl AudioColumnProvider for DynamicSpectrumProvider {
        fn duration_ms(&self) -> i64 {
            10_000
        }
        fn sample_rate(&self) -> u32 {
            self.sample_rate.load(std::sync::atomic::Ordering::Relaxed)
        }
        fn query_columns_into(
            &self,
            _start_ms: i64,
            _end_ms: i64,
            width_px: usize,
            out: &mut Vec<PeakBucket>,
        ) {
            out.clear();
            out.resize(
                width_px,
                PeakBucket {
                    min: 0,
                    max: 0,
                    rms: 0,
                },
            );
        }
        fn read_mono_i16(&self, _start_sample: usize, count: usize, out: &mut Vec<i16>) {
            out.clear();
            out.resize(count, 0);
        }
        fn background_spectrum(&self) -> Option<&TilePcmReader> {
            self.has_background
                .load(std::sync::atomic::Ordering::Relaxed)
                .then_some(&self.reader)
        }
    }

    #[test]
    #[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
    fn background_spectrum_transitions_none_to_some_and_tracks_sample_rate() {
        let reader: TilePcmReader = Arc::new(|start, count, out| {
            out.clear();
            out.extend((0..count).map(|i| {
                let t = (start + i) as f32 * 0.12;
                (t.sin() * 18_000.0) as i16
            }));
        });
        let provider = DynamicSpectrumProvider {
            sample_rate: std::sync::atomic::AtomicU32::new(48_000),
            has_background: std::sync::atomic::AtomicBool::new(false),
            reader,
        };
        let mut state = AudioPanelState::new(10_000);
        state.spectrum_mode = true;
        let markers = TimelineMarkerIndex::new(vec![], vec![]);
        let pal = theme::palette(ThemeSpec::Dark);
        let cat = Catalog::for_locale(Locale::En);
        let ctx = egui::Context::default();
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 200.0))),
            ..Default::default()
        };

        let step = |st: &mut AudioPanelState| {
            let mut out = ctx.run_ui(raw.clone(), |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let _ =
                        show_audio_panel(ui, st, &provider, &markers, None, None, &pal, 1, &cat);
                });
            });
            out.textures_delta.clear();
        };

        // Frame 1: background_spectrum() is None -> synchronous path caches key.
        step(&mut state);
        let uploads_sync = state.texture_uploads();
        assert!(uploads_sync >= 1);

        // Flip background_spectrum() to Some for the exact same viewport key.
        provider
            .has_background
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while state.texture_uploads() == uploads_sync && std::time::Instant::now() < deadline {
            step(&mut state);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let uploads_bg = state.texture_uploads();
        assert!(
            uploads_bg > uploads_sync,
            "background spectrum never uploaded after None -> Some transition"
        );
        assert!(!state.needs_spectrum_calibration);

        // Invalidate texture -> re-enables calibration.
        state.invalidate_texture();
        assert!(state.needs_spectrum_calibration);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while state.texture_uploads() == uploads_bg && std::time::Instant::now() < deadline {
            step(&mut state);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let uploads_recal = state.texture_uploads();
        assert!(uploads_recal > uploads_bg);
        assert!(!state.needs_spectrum_calibration);

        // Changing sample_rate at the same viewport must miss TextureCacheKey and re-upload.
        provider
            .sample_rate
            .store(44_100, std::sync::atomic::Ordering::Relaxed);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while state.texture_uploads() == uploads_recal && std::time::Instant::now() < deadline {
            step(&mut state);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(
            state.texture_uploads() > uploads_recal,
            "sample_rate change did not trigger a new spectrum upload"
        );
    }
}
