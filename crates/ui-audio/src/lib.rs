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
pub use audio_view::{
    AEGISUB_MAX_MS_PER_PX, AEGISUB_MIN_MS_PER_PX, h_zoom_to_ms_per_px, ms_per_px_to_h_zoom,
};
use audio_view::{
    AudioFrameInput, AudioFrameLayout, AudioViewport, ColorRole, HitTarget, SecondSubOverlay,
    TimelineMarkerIndex, build_frame_layout, build_second_sub_overlay, hit_test_second_sub_handles,
};
use egui::{
    Align2, Color32, ColorImage, FontId, Galley, Pos2, Rect, Role, Sense, Shape, Stroke,
    TextureHandle, TextureOptions, Ui, Vec2, WidgetInfo,
};
use i18n_catalog::Catalog;
pub use karaoke_timing::KaraokeTimingController;
pub use spectrum::TilePcmReader;
use std::fmt::Write as _;
pub mod gpu_spectrum;
mod ruler;
mod spectrum_worker;
mod toolbar;
pub use gpu_spectrum::{GpuTileDraw, SpectrumGpuCallback};
use spectrum::{ColorLut, RealtimeSpectrumRenderer, SpectrumQuality, SpectrumViewportSpec};
pub use spectrum::{SpectrumColorScheme, SpectrumFreqScale};
use std::collections::VecDeque;
use std::ops::Range;
use std::sync::Arc;
use theme::{Palette, Rgba8};
use timing_controller::{
    DialogueTimingController, DragTarget, PlayRangeKind, SnapIndex, SnapResult, SnapSource,
    SpeechSegment, TimeRangeMs, VideoPositionMarker, threshold_ms_from_px,
};
use ui_theme::{
    eval_toggle_spring, one_px_stroke, paint_cyber_elevation_edges, paint_spring_pill_shapes, rgba,
    snap_px, snap_rect_px, step_spring_button,
};

use ruler::{RulerCacheKey, RulerLabelKey, paint_time_ruler};
use toolbar::{
    AUDIO_ICON_COUNT, AudioToolIcon, SliderColors, audio_tool_button_in_rect,
    ensure_audio_tool_atlas, vertical_blue_slider_in_rect,
};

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
    /// Optional multi-resolution waveform peak pyramid for direct `audio-view` layout queries.
    fn waveform_pyramid(&self) -> Option<&audio_peaks::WaveformPyramid> {
        None
    }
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
    /// Toolbar commands that share the host's keyboard command path.
    TransportCommand(&'static str),
    AddLeadIn,
    AddLeadOut,
    OpenTimingOptions,
    GoToSelection,
    OpenEqualizer,
    SelectionChanged(TimeRangeMs),
    PlayRange(TimeRangeMs),
    KaraokeCommit,
    KaraokeCancel,
    Revert,
    SecondSubTiming {
        start_ms: i64,
        end_ms: i64,
        commit: bool,
    },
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
    spectrum_scheme: SpectrumColorScheme,
    freq_scale: SpectrumFreqScale,
    cutoff_hz_bits: u32,
    v_zoom_bits: u32,
    ms_per_px_bits: u64,
    spectrum_quality: u8,
    palette_rev: u64,
}

/// Dirty key for caching [`AudioFrameLayout`] + keyframe-alignment flags across idle frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FrameLayoutCacheKey {
    width_bits: u32,
    height_bits: u32,
    kara_strip_bits: u32,
    scroll_ms_bits: u64,
    ms_per_px_bits: u64,
    selection: TimeRangeMs,
    play_cursor_ms: Option<i64>,
    video_marker: Option<VideoPositionMarker>,
    inactive_hash: u64,
    inactive_lines_mode: u8,
    kara_hash: u64,
    active_kara_syl: Option<usize>,
    markers_gen: u64,
}

/// Persistent UI state + cached waveform texture + reusable scratch buffers for the audio panel.
#[allow(clippy::struct_excessive_bools)]
pub struct AudioPanelState {
    pub viewport: AudioViewport,
    pub spectrum_mode: bool,
    pub spectrum_scheme: SpectrumColorScheme,
    pub spectrum_freq_scale: SpectrumFreqScale,
    /// Optional upper frequency cutoff in Hz (`0.0` = full Nyquist).
    pub spectrum_cutoff_hz: f32,
    /// Spectrum FFT resolution quality preset (`0=Regular 256`, `1=Better 512`, `2=High 1024`, `3=Insane 2048`).
    pub spectrum_quality: u8,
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
    prev_link_zoom_volume: bool,
    link_spring_target: bool,
    link_spring_active: bool,
    pub play_cursor_ms: Option<i64>,
    pub user_scrolled_during_playback: bool,
    pub video_marker_ms: Option<i64>,
    /// Screen-space logical rect of `"Play selection (S)"` captured during `show_audio_panel`.
    pub play_selection_rect: Option<Rect>,
    pub active_selection: TimeRangeMs,
    pub inactive_spans: Vec<TimeRangeMs>,
    /// Detected VAD speech segments painted as subtle indicator bars along the timeline bottom.
    pub vad_segments: Vec<SpeechSegment>,
    pub dragging: Option<DragTarget>,
    pub karaoke_dragging_boundary: Option<usize>,
    karaoke_drag_snapshot: Option<KaraokeTimingController>,
    /// Optional Second Subtitle timing range `(start_ms, end_ms)` displayed as dashed lines and top-strip grab handles.
    pub second_sub_range_ms: Option<(i64, i64)>,
    /// Active Second Subtitle grab-handle drag (`false` = start handle, `true` = end handle).
    second_sub_drag: Option<bool>,
    second_sub_drag_orig: Option<(i64, i64)>,
    drag_pointer_down_seen: bool,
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
    // Cached physical-resolution repeating time ruler tile texture (0 uploads on scroll).
    ruler_texture: Option<TextureHandle>,
    ruler_cache_key: Option<RulerCacheKey>,
    ruler_pixel_buf: Vec<Color32>,
    max_texture_side: usize,
    // Reusable scratch buffers (lazy-allocated; 0 heap allocations in steady state).
    columns_buf: Vec<PeakBucket>,
    partial_columns_buf: Vec<PeakBucket>,
    prev_columns_buf: Vec<PeakBucket>,
    /// Bounded LRU of fixed-width (`PEAK_TILE_COLS`) peak tiles keyed by `(ms_per_px_bits, tile_idx)`
    /// so waveform jumps reuse previously computed peaks instead of rescanning PCM.
    peak_tile_cache: VecDeque<((u64, i64), Vec<PeakBucket>)>,
    waveform_bg_lut: Vec<Color32>,
    waveform_peak_lut: Vec<Color32>,
    waveform_lut_key: Option<(usize, Color32, Color32, Color32)>,
    pixel_buf: Vec<Color32>,
    pixel_buf_any_stale: bool,
    pixel_buf_stale_cols: Vec<u64>,
    partial_pixel_buf: Vec<Color32>,
    shapes_buf: Vec<Shape>,
    spectrum_renderer: Option<RealtimeSpectrumRenderer>,
    spectrum_renderer_fft: usize,
    pub gpu_tile_lru: spectrum::TiledSpectrumLru,
    pub gpu_tile_worker: spectrum::AsyncSpectrumTileWorker,
    gpu_draws_scratch: Vec<GpuTileDraw>,
    pub use_gpu_spectrum: bool,
    pub gpu_target_format: Option<egui_wgpu::wgpu::TextureFormat>,
    pub gpu_auto_db_floor: f32,
    pub gpu_auto_db_ceil: f32,
    gpu_track_ceil_db: f32,
    gpu_calibrated_tile_max_rev: u64,
    gpu_sample_rate: u32,
    pending_karaoke_play: Option<TimeRangeMs>,
    /// Last `(duration_ms, zoom_bucket, center_tile)` queued for radial background tile precompute.
    bg_precompute_key: Option<(i64, u8, u32)>,
    spectrum_lut: Option<(u64, ColorLut)>,
    gpu_lut_rgba: Option<(u64, Arc<[u8; 256 * 4]>)>,
    spectrum_rgba_buf: Vec<Rgba8>,
    spectrum_resample_scratch: Vec<Color32>,
    spectrum_col_map: Vec<usize>,
    /// Next column index to refine incrementally after a zoom, jump, or coarse first screen
    /// (`usize::MAX` = complete).
    spectrum_refine_cursor: usize,
    needs_spectrum_calibration: bool,
    pub defer_background_spectrum: bool,
    spectrum_worker: spectrum_worker::SpectrumWorker,
    frame_layout: AudioFrameLayout,
    frame_layout_key: Option<FrameLayoutCacheKey>,
    cached_start_on_kf: bool,
    cached_end_on_kf: bool,
    ruler_buf: String,
    last_computed_columns: usize,
    total_computed_columns: u64,
    galley_epoch: ui_theme::GalleyEpoch,
    ruler_key: Option<RulerLabelKey>,
    ruler_ticks: Vec<(f32, Arc<Galley>)>,
    ruler_sec_galleys: Vec<Option<Arc<Galley>>>,
    ruler_full_galleys: Vec<(i64, Arc<Galley>)>,
    ruler_sec_key: (Color32, u64),
    freq_scale_galleys: [Option<Arc<Galley>>; 3],
    freq_scale_galley_key: (Color32, u64),
    snap_badge_galleys: [Option<Arc<Galley>>; 2],
    snap_badge_galley_key: (Color32, u64),
    snap_kf_galley: Option<Arc<Galley>>,
    snap_kf_key: Option<(Option<usize>, bool, Color32, u64)>,
    snap_kf_buf: String,
    pub last_snap_badge_text: String,
    kara_bar_scroll_x: f32,
    kara_bar_focus: Option<(usize, usize, u32, u32)>,
    kara_divider_xs: Vec<(usize, f32)>,
    kara_syl_rects: Vec<(usize, Rect)>,
    kara_syl_galleys: Vec<(String, Arc<Galley>)>,
    kara_btn_galleys: [Option<Arc<Galley>>; 2],
    kara_galley_key: (Color32, Color32, Color32, u64),
    karaoke_canvas_label_rects: Vec<(usize, Rect)>,
    kara_canvas_syl_galleys: Vec<(String, Arc<Galley>)>,
    kara_canvas_galley_key: (Color32, u64),
    /// Last rendered screen-space rect of the bottom Audio icon toolbar strip.
    pub toolbar_rect: Option<Rect>,
    /// Last rendered screen-space rect of the Karaoke syllable bar (`[✕][✓] | ... |`).
    pub karaoke_bar_rect: Option<Rect>,
    pub(crate) kara_hover_key: Option<(usize, u32, Color32, u64)>,
    kara_hover_buf: String,
    kara_hover_syl_text: String,
    kara_hover_galley: Option<Arc<Galley>>,
    pub last_kara_hover_badge: String,
    /// Explicit bottom audio toolbar height in logical pixels (W14 `24.0` default).
    pub toolbar_height: f32,
    /// Optional audio indexing progress in `0.0..=1.0` (`None` when idle or complete).
    pub indexing_progress: Option<f32>,
    /// Swap plain mouse wheel (zoom) and Ctrl+wheel (scroll) on the audio timeline.
    pub wheel_default_zoom: bool,
    /// Keep viewport scroll centered/locked onto the active playback cursor while playing.
    pub lock_scroll_on_cursor: bool,
    /// Left-click-drag on timeline adjusts End marker (when `false`, classic left=Start / right=End).
    pub left_drag_moves_end: bool,
    /// Inactive subtitle lines overlay mode (`0=None, 1=Previous, 2=PrevAndNext, 3=All`).
    pub inactive_lines_mode: u8,
    /// Include commented subtitle lines in inactive line overlays.
    pub include_commented_inactive: bool,
    /// Draw video keyframes on the audio timeline in dialogue timing mode.
    pub draw_keyframes_dialogue: bool,
    /// Draw video keyframes on the audio timeline in karaoke timing mode.
    pub draw_keyframes_karaoke: bool,
    /// Draw `H:MM:SS.CC` timestamp readout next to the hover hairline.
    pub draw_cursor_time: bool,
    /// Draw the current video frame marker line on the audio timeline.
    pub draw_video_position: bool,
    spectrum_lut_scheme: SpectrumColorScheme,
    gpu_lut_scheme: SpectrumColorScheme,
    hover_time_buf: String,
    hover_digit_key: (u32, u64),
    hover_digit_galleys: [Option<(Arc<Galley>, f32)>; 12],
    tool_atlas: Option<TextureHandle>,
    tool_atlas_key: Option<(u32, Rgba8, Rgba8, Rgba8, Rgba8)>,
    tool_atlas_cell_px: usize,
}

impl Default for AudioPanelState {
    fn default() -> Self {
        Self::new(60_000)
    }
}

#[inline]
pub(crate) fn is_light_palette(pal: &Palette) -> bool {
    u16::from(pal.grid_bg.r) + u16::from(pal.grid_bg.g) + u16::from(pal.grid_bg.b) > 384
}

#[inline]
fn gpu_tile_ms(bucket: u8, sample_rate: u32) -> f64 {
    let hop = spectrum::hop_samples_for_bucket(bucket) as f64;
    (spectrum::GPU_TILE_COLS as f64 * hop * 1_000.0) / f64::from(sample_rate.max(1))
}

#[inline]
pub(crate) const fn align_up_ms(start_ms: i64, step_ms: i64) -> i64 {
    if step_ms <= 0 {
        return start_ms;
    }
    let rem = start_ms % step_ms;
    if rem == 0 {
        start_ms
    } else if start_ms > 0 {
        match start_ms.checked_add(step_ms - rem) {
            Some(v) => v,
            None => i64::MAX,
        }
    } else {
        start_ms - rem
    }
}

#[inline]
fn hash_spans(spans: &[TimeRangeMs]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325_u64 ^ (spans.len() as u64);
    for sp in spans {
        h ^= sp.start_ms.cast_unsigned();
        h = h.wrapping_mul(0x0100_0000_01b3);
        h ^= sp.end_ms.cast_unsigned();
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

#[inline]
fn hash_i64_slice(vals: &[i64]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325_u64 ^ (vals.len() as u64);
    for &v in vals {
        h ^= v.cast_unsigned();
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

#[inline]
fn is_on_keyframe(kfs: &[i64], ms: i64) -> bool {
    if kfs.is_empty() {
        return false;
    }
    let pos = kfs.partition_point(|&k| k < ms);
    let d_right = kfs.get(pos).map_or(u64::MAX, |&k| k.abs_diff(ms));
    let d_left = pos
        .checked_sub(1)
        .and_then(|i| kfs.get(i))
        .map_or(u64::MAX, |&k| k.abs_diff(ms));
    d_right.min(d_left) <= 15
}

#[inline]
fn snap_hint_from_result(snap: SnapResult) -> Option<SnapHint> {
    snap.source.map(|src| SnapHint {
        time_ms: snap.snapped_ms,
        is_keyframe: src == SnapSource::Keyframe,
    })
}

/// Synchronizes `state.volume` from `state.v_zoom` (or vice versa) when `link_zoom_volume` is on.
#[inline]
pub(crate) fn sync_v_zoom_volume(state: &mut AudioPanelState, volume_drives_v_zoom: bool) {
    if !state.link_zoom_volume {
        return;
    }
    if volume_drives_v_zoom {
        state.v_zoom = slider_norm_to_v_zoom(volume_to_slider_norm(state.volume));
    } else {
        state.volume = slider_norm_to_volume(v_zoom_to_slider_norm(state.v_zoom));
    }
}

/// Maps `ms_per_px` (`120.0..=0.5`, logarithmic) to slider position (`0.0..=1.0`, default `10.0`).
#[inline]
#[must_use]
fn ms_per_px_to_slider_norm(ms_per_px: f64) -> f32 {
    if !ms_per_px.is_finite() || ms_per_px <= 0.0 {
        return ms_per_px_to_slider_norm(10.0);
    }
    let clamped = ms_per_px.clamp(AEGISUB_MIN_MS_PER_PX, AEGISUB_MAX_MS_PER_PX);
    let ratio = (clamped / AEGISUB_MAX_MS_PER_PX).ln()
        / (AEGISUB_MIN_MS_PER_PX / AEGISUB_MAX_MS_PER_PX).ln();
    #[allow(clippy::cast_possible_truncation)]
    (ratio as f32).clamp(0.0, 1.0)
}

/// Maps normalized H-zoom slider position (`0.0..=1.0`) back to `ms_per_px` (`120.0..=0.5`).
#[inline]
#[must_use]
fn slider_norm_to_ms_per_px(t: f32) -> f64 {
    if !t.is_finite() {
        return 10.0;
    }
    let norm = f64::from(t.clamp(0.0, 1.0));
    (AEGISUB_MAX_MS_PER_PX * (AEGISUB_MIN_MS_PER_PX / AEGISUB_MAX_MS_PER_PX).powf(norm))
        .clamp(AEGISUB_MIN_MS_PER_PX, AEGISUB_MAX_MS_PER_PX)
}

/// Maps `v_zoom` (`0.25..=4.0` logarithmic) to normalized slider position (`0.0..=1.0`, `1.0x -> 0.5`).
#[inline]
#[must_use]
pub fn v_zoom_to_slider_norm(v_zoom: f32) -> f32 {
    if !v_zoom.is_finite() {
        return 0.5;
    }
    ((v_zoom.clamp(0.25, 4.0).log2() + 2.0) / 4.0).clamp(0.0, 1.0)
}

/// Maps normalized slider position (`0.0..=1.0`) back to `v_zoom` (`0.25..=4.0`, `0.5 -> 1.0x`).
#[inline]
#[must_use]
pub fn slider_norm_to_v_zoom(t: f32) -> f32 {
    if !t.is_finite() {
        return 1.0;
    }
    2.0_f32.powf(t.clamp(0.0, 1.0) * 4.0 - 2.0).clamp(0.25, 4.0)
}

/// Maps `volume` (`0.0..=2.0` linear) to normalized slider position (`0.0..=1.0`, `1.0 -> 0.5`).
#[inline]
#[must_use]
pub fn volume_to_slider_norm(volume: f32) -> f32 {
    if !volume.is_finite() {
        return 0.5;
    }
    (volume / 2.0).clamp(0.0, 1.0)
}

/// Maps normalized slider position (`0.0..=1.0`) back to `volume` (`0.0..=2.0`, `0.5 -> 1.0`).
#[inline]
#[must_use]
pub fn slider_norm_to_volume(t: f32) -> f32 {
    if !t.is_finite() {
        return 1.0;
    }
    (t.clamp(0.0, 1.0) * 2.0).clamp(0.0, 2.0)
}

const PEAK_TILE_COLS: usize = 128;
const PEAK_TILE_COLS_I64: i64 = 128;
const MAX_PEAK_TILES: usize = 64;

/// Expands a coarse stride-4 spectrum buffer (`render_w * tex_h`) into full-width `Color32`
/// pixels (`tex_w * tex_h`) by duplicating each source pixel across up to 4 horizontal columns.
pub(crate) fn expand_coarse_spectrum_rgba(
    src: &[Rgba8],
    render_w: usize,
    tex_w: usize,
    tex_h: usize,
    dst: &mut Vec<Color32>,
) {
    const COARSE_STRIDE: usize = 4;
    let total = tex_w.saturating_mul(tex_h);
    dst.resize(total, Color32::TRANSPARENT);
    if tex_w == 0 || tex_h == 0 || render_w == 0 {
        return;
    }
    let full_groups = tex_w / COARSE_STRIDE;
    let tail_cols = tex_w % COARSE_STRIDE;
    for (src_row, dst_row) in src
        .chunks_exact(render_w)
        .zip(dst.chunks_exact_mut(tex_w))
        .take(tex_h)
    {
        let (dst_chunks, dst_tail) = dst_row.as_chunks_mut::<COARSE_STRIDE>();
        for (chunk, &c) in dst_chunks.iter_mut().zip(src_row.iter().take(full_groups)) {
            let col32 = Color32::from_rgb(c.r, c.g, c.b);
            *chunk = [col32; COARSE_STRIDE];
        }
        if tail_cols > 0
            && let Some(&c) = src_row.get(full_groups)
        {
            dst_tail.fill(Color32::from_rgb(c.r, c.g, c.b));
        }
    }
}

const MAX_VISIBLE_GPU_TILES: u32 = 128;
const MAX_RADIAL_BG_TILES: u32 = 128;
const GPU_TILE_LRU_CAPACITY: usize = 320;
const DEFAULT_GPU_TILE_BYTES: usize =
    spectrum::GPU_TILE_COLS * SpectrumQuality::Better.freq_bins() * 2;
const GPU_TILE_LRU_MAX_BYTES: usize = GPU_TILE_LRU_CAPACITY * DEFAULT_GPU_TILE_BYTES;

#[inline]
const fn gpu_tile_bytes_for_quality(q: SpectrumQuality) -> usize {
    spectrum::GPU_TILE_COLS * q.freq_bins() * 2
}

/// Byte-budgeted CPU tile LRU capacity that preserves [`GPU_TILE_LRU_CAPACITY`] (`320` tiles =
/// `40 MiB`) for default [`SpectrumQuality::Better`] while bounding higher FFT qualities
/// (`High`: `160` tiles, `Insane`: `80` tiles = `40 MiB`).
#[inline]
const fn gpu_tile_lru_capacity_for_quality(q: SpectrumQuality) -> usize {
    let tile_bytes = gpu_tile_bytes_for_quality(q);
    let cap = GPU_TILE_LRU_MAX_BYTES / tile_bytes;
    if cap > GPU_TILE_LRU_CAPACITY {
        GPU_TILE_LRU_CAPACITY
    } else if cap < 4 {
        4
    } else {
        cap
    }
}

struct GpuTileFramePlan<'a> {
    draws: &'a [GpuTileDraw],
    full_coverage: bool,
    any_missing_exact: bool,
}

fn calibrate_gpu_range_from_draws(
    draws: &[GpuTileDraw],
    state: &mut AudioPanelState,
) -> (f32, f32) {
    let mut max_rev = state.gpu_calibrated_tile_max_rev;
    for d in draws {
        if d.tile.revision > max_rev {
            max_rev = d.tile.revision;
        }
    }
    if max_rev > 0
        && (max_rev > state.gpu_calibrated_tile_max_rev || state.needs_spectrum_calibration)
    {
        let mut hist = [0u32; 256];
        let mut count = 0u32;
        for d in draws {
            let rg = &d.tile.rg8;
            let cols = d.tile.cols;
            let bins = d.tile.bins;
            if cols < 16 || bins < 16 || rg.len() < cols * bins * 2 {
                continue;
            }
            let c_step = (cols / 16).max(1);
            let b_step = 2usize;
            let mut b = 1usize;
            while b < bins {
                let row_off = b * cols;
                let mut c = 0usize;
                while c < cols {
                    let r = rg[(row_off + c) * 2];
                    if r > 0 {
                        hist[usize::from(r)] += 1;
                        count += 1;
                    }
                    c += c_step;
                }
                b += b_step;
            }
        }
        if count >= 64 {
            let target_p50 = (count * 50) / 100;
            let target_p995 = ((count * 995) / 1000).min(count - 1);
            let mut acc = 0u32;
            let mut p50_bin = 0u8;
            let mut p995_bin = 255u8;
            let mut got_p50 = false;
            for (idx, &cnt) in hist.iter().enumerate().skip(1) {
                if cnt == 0 {
                    continue;
                }
                acc += cnt;
                if !got_p50 && acc > target_p50 {
                    p50_bin = u8::try_from(idx).unwrap_or(255);
                    got_p50 = true;
                }
                if acc > target_p995 {
                    p995_bin = u8::try_from(idx).unwrap_or(255);
                    break;
                }
            }
            let db_span = spectrum::SPECTRUM_MAX_DBFS - spectrum::SPECTRUM_MIN_DBFS;
            let p50_db = spectrum::SPECTRUM_MIN_DBFS + db_span * (f32::from(p50_bin) / 255.0);
            let p995_db = spectrum::SPECTRUM_MIN_DBFS + db_span * (f32::from(p995_bin) / 255.0);
            let raw_ceil = (p995_db + 2.0).clamp(-22.0, spectrum::SPECTRUM_MAX_DBFS);
            let prev_track = if state.gpu_track_ceil_db.is_finite() {
                state
                    .gpu_track_ceil_db
                    .clamp(-22.0, spectrum::SPECTRUM_MAX_DBFS)
            } else {
                -22.0
            };
            // Rise quickly on loud passages; decay gently into quiet passages without dropping below -22 dBFS.
            let tracked_ceil = if raw_ceil >= prev_track {
                raw_ceil
            } else {
                (prev_track * 0.96 + raw_ceil * 0.04).clamp(-22.0, spectrum::SPECTRUM_MAX_DBFS)
            };
            state.gpu_track_ceil_db = tracked_ceil;
            let floor = (p50_db - 4.0)
                .clamp(-64.0, -40.0)
                .min(tracked_ceil - 40.0)
                .clamp(-64.0, -40.0);
            let ceil = tracked_ceil
                .max((floor + 40.0).min(spectrum::SPECTRUM_MAX_DBFS))
                .clamp(-22.0, spectrum::SPECTRUM_MAX_DBFS);
            state.gpu_auto_db_floor = floor;
            state.gpu_auto_db_ceil = ceil;
            state.gpu_calibrated_tile_max_rev = max_rev;
            state.needs_spectrum_calibration = false;
        }
    }
    (state.gpu_auto_db_floor, state.gpu_auto_db_ceil)
}

fn apply_gpu_tile_calibration(
    draws: &mut [GpuTileDraw],
    state: &mut AudioPanelState,
    initial_floor: f32,
    initial_ceil: f32,
) {
    if draws.is_empty() {
        return;
    }
    let (calibrated_floor, calibrated_ceil) = calibrate_gpu_range_from_draws(draws, state);
    if (calibrated_floor - initial_floor).abs() > f32::EPSILON
        || (calibrated_ceil - initial_ceil).abs() > f32::EPSILON
    {
        let inv_span = 1.0 / (calibrated_ceil - calibrated_floor).max(1.0);
        for d in draws {
            d.uniforms.floor_db = calibrated_floor;
            d.uniforms.inv_span_db = inv_span;
        }
    }
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::too_many_arguments
)]
fn collect_gpu_tile_fallback_draws(
    state: &mut AudioPanelState,
    tk: spectrum::GpuTileKey,
    ts0: f64,
    tile_ms: f64,
    vis_s0: f64,
    vis_s1: f64,
    span_ms_f: f64,
    sr: u32,
    fl: f32,
    cl: f32,
    draws: &mut Vec<GpuTileDraw>,
) -> f64 {
    let mut covered_ms = 0.0f64;
    for slice in state
        .gpu_tile_lru
        .get_fallback_slices(tk)
        .into_iter()
        .flatten()
    {
        let slice_t0 = ts0 + f64::from(slice.dst_u0) * tile_ms;
        let slice_t1 = ts0 + f64::from(slice.dst_u1) * tile_ms;
        let slice_dur = (slice_t1 - slice_t0).max(1e-6);
        let sub0 = slice_t0.max(vis_s0);
        let sub1 = slice_t1.min(vis_s1);
        if sub1 <= sub0 {
            continue;
        }
        let rel_u0 = ((sub0 - slice_t0) / slice_dur).clamp(0.0, 1.0) as f32;
        let rel_u_span = ((sub1 - sub0) / slice_dur).clamp(0.0, 1.0) as f32;
        if rel_u_span <= 0.0 {
            continue;
        }
        let u0 = (slice.src_u0 + rel_u0 * slice.src_u_span).clamp(0.0, 1.0);
        let u_span = (rel_u_span * slice.src_u_span).clamp(0.0, 1.0);
        if u_span <= 0.0 {
            continue;
        }
        covered_ms += sub1 - sub0;
        let x0_frac = ((sub0 - vis_s0) / span_ms_f).clamp(0.0, 1.0) as f32;
        let x1_frac = ((sub1 - vis_s0) / span_ms_f).clamp(0.0, 1.0) as f32;
        draws.push(GpuTileDraw {
            tile: slice.tile,
            uniforms: spectrum::SpectrumShaderUniforms::from_params(
                u0,
                u_span,
                state.v_zoom,
                fl,
                cl,
                state.spectrum_freq_scale,
                sr,
            )
            .with_cutoff_hz(state.spectrum_cutoff_hz),
            x0_frac,
            x1_frac,
        });
    }
    covered_ms
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn plan_gpu_tile_draws<'a>(
    state: &'a mut AudioPanelState,
    vis: TimeRangeMs,
    sr: u32,
    background_pcm: Option<&spectrum::TilePcmReader>,
) -> Option<GpuTileFramePlan<'a>> {
    if !state.use_gpu_spectrum
        || state.gpu_tile_worker.has_spawn_failed()
        || !state.spectrum_mode
        || sr == 0
    {
        return None;
    }
    let quality = state.sync_spectrum_quality();
    state.gpu_sample_rate = sr;
    let _ready = state.gpu_tile_worker.poll_ready(&mut state.gpu_tile_lru);
    let bucket = spectrum::zoom_bucket_for(state.viewport.ms_per_px, sr);
    let tile_ms = gpu_tile_ms(bucket, sr);
    let scroll_f = viewport_scroll_ms(&state.viewport);
    let vp_span_f = (f64::from(state.viewport.width_px) * state.viewport.ms_per_px).max(1.0);
    // Preserve sub-ms float precision (#180) whenever `vis` comes from `viewport.visible_range_ms()`,
    // while honouring explicit synthetic/cropped `TimeRangeMs` windows passed by callers or tests.
    let matches_viewport = (vis.start_ms as f64 - scroll_f).abs() <= 1.5
        && (vis.end_ms as f64 - (scroll_f + vp_span_f)).abs() <= 2.0;
    let (vis_s0, vis_s1) = if matches_viewport {
        (scroll_f, scroll_f + vp_span_f)
    } else {
        (vis.start_ms as f64, vis.end_ms as f64)
    };
    if !vis_s0.is_finite() || !vis_s1.is_finite() || vis_s1 <= vis_s0 {
        return None;
    }
    let span_ms_f = (vis_s1 - vis_s0).max(1.0);
    if tile_ms <= 0.0 || !tile_ms.is_finite() {
        return None;
    }
    let t0 = (vis_s0.max(0.0) / tile_ms).floor() as u32;
    // The right endpoint is exclusive. Do not request an invisible extra tile.
    let t1 = ((vis_s1.max(0.0) / tile_ms).ceil() as u32).saturating_sub(1);
    if t1 < t0 || t1 - t0 >= MAX_VISIBLE_GPU_TILES {
        return None;
    }
    let limit = gpu_spectrum::frame_tile_limit(gpu_tile_bytes_for_quality(quality));
    let exact_fits = ((t1 - t0) as usize) < limit;
    let mut draws = std::mem::take(&mut state.gpu_draws_scratch);
    draws.clear();
    let mut any_missing_exact = false;
    let mut all_have_draw = true;
    let fl = state.gpu_auto_db_floor;
    let cl = state.gpu_auto_db_ceil;

    for tidx in t0..=t1 {
        let tk = spectrum::GpuTileKey {
            zoom_bucket: bucket,
            tile_idx: tidx,
        };
        if exact_fits && !state.gpu_tile_lru.contains(tk) {
            any_missing_exact = true;
            if !state.defer_background_spectrum
                && let Some(reader) = background_pcm
            {
                state
                    .gpu_tile_worker
                    .request_tile(tk, sr, Arc::clone(reader));
                if state.gpu_tile_worker.has_spawn_failed() {
                    state.gpu_draws_scratch = draws;
                    return None;
                }
            }
        }
        let ts0 = f64::from(tidx) * tile_ms;
        let ts1 = ts0 + tile_ms;
        let req_vis0 = ts0.max(vis_s0);
        let req_vis1 = ts1.min(vis_s1);
        let req_dur = (req_vis1 - req_vis0).max(0.0);
        let covered_ms = collect_gpu_tile_fallback_draws(
            state, tk, ts0, tile_ms, vis_s0, vis_s1, span_ms_f, sr, fl, cl, &mut draws,
        );
        if covered_ms + 0.5 < req_dur {
            all_have_draw = false;
            if !exact_fits {
                break;
            }
        }
    }
    let full_coverage = !draws.is_empty() && all_have_draw;
    // A complete cached parent can still fit even when exact tiles cannot.
    // Conversely, split child slices may exceed the budget before exact tiles arrive.
    if (!exact_fits && !full_coverage) || !gpu_spectrum::draws_fit_frame(&draws, limit) {
        draws.clear();
        state.gpu_draws_scratch = draws;
        return None;
    }
    apply_gpu_tile_calibration(&mut draws, state, fl, cl);
    state.gpu_draws_scratch = draws;
    Some(GpuTileFramePlan {
        draws: &state.gpu_draws_scratch,
        full_coverage,
        any_missing_exact,
    })
}

impl AudioPanelState {
    #[inline]
    fn sync_spectrum_quality(&mut self) -> SpectrumQuality {
        let q = SpectrumQuality::from_u8(self.spectrum_quality);
        self.spectrum_quality = q.as_u8();
        let target_fft = q.fft_size();
        let worker_changed = self.gpu_tile_worker.set_quality(q);
        let fft_changed = self.spectrum_renderer_fft != target_fft;
        if worker_changed || fft_changed {
            self.spectrum_renderer = None;
            self.spectrum_renderer_fft = target_fft;
            let prev_computed = self.gpu_tile_lru.fft_tiles_computed;
            let prev_hits = self.gpu_tile_lru.cache_hits;
            self.gpu_tile_lru =
                spectrum::TiledSpectrumLru::new(gpu_tile_lru_capacity_for_quality(q));
            self.gpu_tile_lru.fft_tiles_computed = prev_computed;
            self.gpu_tile_lru.cache_hits = prev_hits;
            self.invalidate_texture();
        }
        q
    }

    /// Updates the active spectrum FFT resolution preset (`0..=3`: `256/512/1024/2048`-pt) and
    /// immediately clears stale GPU/CPU spectrum caches when changed.
    pub fn set_spectrum_quality(&mut self, quality: u8) {
        self.spectrum_quality = quality.min(3);
        let _ = self.sync_spectrum_quality();
    }

    /// Clears all cached GPU spectrum tiles and cancels any pending background tile jobs.
    pub fn clear_gpu_tiles(&mut self) {
        self.gpu_tile_worker.cancel_pending();
        self.gpu_tile_lru.clear();
        self.bg_precompute_key = None;
        self.gpu_auto_db_floor = -62.0;
        self.gpu_auto_db_ceil = -14.0;
        self.gpu_track_ceil_db = -22.0;
        self.gpu_calibrated_tile_max_rev = 0;
        self.needs_spectrum_calibration = true;
    }

    fn invalidate_gpu_tiles_range(&mut self, start_ms: i64, end_ms: i64) {
        if end_ms <= start_ms {
            return;
        }
        let sr = self.gpu_sample_rate;
        if sr == 0 {
            self.clear_gpu_tiles();
            return;
        }
        let s0 = start_ms as f64;
        let s1 = end_ms as f64;
        let overlaps = |k: spectrum::GpuTileKey| -> bool {
            let tile_ms = gpu_tile_ms(k.zoom_bucket, sr);
            if tile_ms <= 0.0 {
                return true;
            }
            let t0 = f64::from(k.tile_idx) * tile_ms;
            let t1 = t0 + tile_ms;
            t1 > s0 && t0 < s1
        };
        self.gpu_tile_lru.invalidate_where(overlaps);
        self.gpu_tile_worker.invalidate_where(overlaps);
        self.bg_precompute_key = None;
    }

    /// Starts low-priority background precomputation of spectrum tiles radiating outward from the
    /// active viewport / playhead up to the LRU cache capacity for the current zoom bucket.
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
        let quality = self.sync_spectrum_quality();
        self.gpu_sample_rate = sample_rate;
        let bucket = spectrum::zoom_bucket_for(self.viewport.ms_per_px, sample_rate);
        let tile_ms = gpu_tile_ms(bucket, sample_rate);
        if tile_ms <= 0.0 {
            return;
        }
        let total_tiles = ((duration_ms as f64) / tile_ms).ceil() as u32;
        if total_tiles == 0 {
            return;
        }
        let vis = self.viewport.visible_range_ms();
        let anchor_ms = self
            .play_cursor_ms
            .filter(|&p| p >= vis.start_ms && p <= vis.end_ms)
            .unwrap_or_else(|| vis.start_ms + (vis.end_ms - vis.start_ms) / 2)
            .clamp(0, duration_ms);
        let center_tile = (((anchor_ms as f64) / tile_ms).floor() as u32).min(total_tiles - 1);
        if let Some((prev_dur, prev_bucket, prev_center)) = self.bg_precompute_key
            && prev_dur == duration_ms
            && prev_bucket == bucket
            && center_tile.abs_diff(prev_center) <= 16
        {
            return;
        }
        self.gpu_tile_worker.cancel_background();
        self.bg_precompute_key = Some((duration_ms, bucket, center_tile));
        let lru_cap_u32 = u32::try_from(gpu_tile_lru_capacity_for_quality(quality))
            .unwrap_or(MAX_RADIAL_BG_TILES);
        let budget = total_tiles.min(MAX_RADIAL_BG_TILES).min(lru_cap_u32);
        let mut enqueued = 0u32;
        let mut queue_tile = |tidx: u32| {
            let key = spectrum::GpuTileKey {
                zoom_bucket: bucket,
                tile_idx: tidx,
            };
            if !self.gpu_tile_lru.contains(key) {
                self.gpu_tile_worker.request_background_tile(
                    key,
                    sample_rate,
                    std::sync::Arc::clone(reader),
                );
            }
        };
        queue_tile(center_tile);
        enqueued += 1;
        let mut offset = 1u32;
        while enqueued < budget {
            let mut pushed_any = false;
            if let Some(right) = center_tile.checked_add(offset)
                && right < total_tiles
            {
                queue_tile(right);
                enqueued += 1;
                pushed_any = true;
                if enqueued >= budget {
                    break;
                }
            }
            if let Some(left) = center_tile.checked_sub(offset) {
                queue_tile(left);
                enqueued += 1;
                pushed_any = true;
            }
            if !pushed_any {
                break;
            }
            offset += 1;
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
        let _ = self.sync_spectrum_quality();
        let bucket = spectrum::zoom_bucket_for(self.viewport.ms_per_px, sample_rate);
        let tile_ms = gpu_tile_ms(bucket, sample_rate);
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
            if !self.gpu_tile_lru.contains(key) {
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
        self.clear_gpu_tiles();
        self.peak_tile_cache.clear();
        self.prev_columns_buf.clear();
        if let Some(ref mut renderer) = self.spectrum_renderer {
            renderer.reset_calibration();
        }
        self.needs_spectrum_calibration = true;
    }

    /// Invalidates peak and GPU spectrum tiles overlapping `[start_ms, end_ms]`, and invalidates
    /// the visible waveform/spectrum texture only if `[start_ms, end_ms]` intersects the visible viewport.
    pub fn invalidate_decoded_range(&mut self, start_ms: i64, end_ms: i64) {
        self.invalidate_gpu_tiles_range(start_ms, end_ms);
        self.peak_tile_cache.retain(|((zoom_bits, tidx), _)| {
            let ms_per_px = f64::from_bits(*zoom_bits);
            if !ms_per_px.is_finite() || ms_per_px <= 0.0 {
                return false;
            }
            let tile_ms = (PEAK_TILE_COLS as f64) * ms_per_px;
            let t0 = (*tidx as f64) * tile_ms;
            let t1 = ((*tidx + 1) as f64) * tile_ms;
            t1 <= start_ms as f64 || t0 >= end_ms as f64
        });
        let visible = self.viewport.visible_range_ms();
        let intersects_visible = end_ms > visible.start_ms && start_ms < visible.end_ms;
        if intersects_visible {
            if self.use_gpu_spectrum {
                self.cache_key = None;
                self.spectrum_refine_cursor = usize::MAX;
                self.spectrum_worker.invalidate();
                self.prev_columns_buf.clear();
                self.needs_spectrum_calibration = true;
            } else {
                self.invalidate_texture();
            }
        }
    }

    fn ensure_gpu_lut_rgba(&mut self, palette: &Palette, palette_rev: u64) -> Arc<[u8; 256 * 4]> {
        if let Some((rev, ref bytes)) = self.gpu_lut_rgba
            && rev == palette_rev
            && self.gpu_lut_scheme == self.spectrum_scheme
        {
            return Arc::clone(bytes);
        }
        self.ensure_spectrum_lut(palette, palette_rev);
        let packed = if let Some((_, ref lut)) = self.spectrum_lut {
            SpectrumGpuCallback::pack_lut_rgba(lut)
        } else {
            Arc::new([0u8; 256 * 4])
        };
        self.gpu_lut_scheme = self.spectrum_scheme;
        self.gpu_lut_rgba = Some((palette_rev, Arc::clone(&packed)));
        packed
    }

    fn show_background_spectrum(
        &mut self,
        ui: &Ui,
        key: TextureCacheKey,
        provider: &dyn AudioColumnProvider,
        reader: &TilePcmReader,
        palette: &Palette,
        palette_rev: u64,
    ) {
        self.last_computed_columns = 0;
        if let Some(result) = self.spectrum_worker.poll_latest() {
            self.ring_head = 0;
            self.last_computed_columns = result.image.resolution()[0];
            self.total_computed_columns += result.image.resolution()[0] as u64;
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
                self.cache_key = Some(result.key);
                if result.key == key {
                    self.needs_spectrum_calibration = false;
                }
            }
        }
        if self.defer_background_spectrum
            || (self.cache_key == Some(key) && self.spectrum_worker.displays(key))
            || self.spectrum_worker.busy_for(key)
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
        self.ensure_spectrum_lut(palette, palette_rev);
        let lut = self.spectrum_lut.as_ref().map_or_else(
            || ColorLut::build(self.spectrum_scheme, palette),
            |(_, l)| l.clone(),
        );
        let job = spectrum_worker::Job {
            key,
            spec,
            reader: Arc::clone(reader),
            lut,
            quality: SpectrumQuality::from_u8(self.spectrum_quality),
            cutoff_hz: self.spectrum_cutoff_hz,
            calibrate: self.needs_spectrum_calibration || self.texture.is_none(),
            coarse_first: self.texture.is_none()
                && self.indexing_progress.is_some()
                && key.width_px > 600,
        };
        self.spectrum_worker.request(job, ui.ctx());
    }

    /// Creates an audio panel state initialized for `duration_ms`.
    #[must_use]
    #[allow(clippy::too_many_lines)]
    pub fn new(duration_ms: i64) -> Self {
        Self {
            viewport: AudioViewport::new(800.0, 140.0, duration_ms.max(1_000)),
            spectrum_mode: true,
            spectrum_scheme: SpectrumColorScheme::IcyBlue,
            spectrum_freq_scale: SpectrumFreqScale::Linear,
            spectrum_cutoff_hz: 0.0,
            spectrum_quality: SpectrumQuality::Better.as_u8(),
            karaoke_mode: false,
            auto_commit: true,
            auto_next: false,
            auto_scroll: true,
            auto_snap_keyframes: true,
            snap_to_lines: true,
            snap_distance_px: 10.0,
            // Matches the viewport default of 10 ms/px through `ms_per_px = 12 / h_zoom`.
            h_zoom: 1.2,
            v_zoom: 1.0,
            volume: 1.0,
            link_zoom_volume: true,
            prev_link_zoom_volume: true,
            link_spring_target: true,
            link_spring_active: false,
            play_cursor_ms: None,
            user_scrolled_during_playback: false,
            video_marker_ms: None,
            play_selection_rect: None,
            active_selection: TimeRangeMs {
                start_ms: 0,
                end_ms: 2_000,
            },
            inactive_spans: Vec::new(),
            vad_segments: Vec::new(),
            dragging: None,
            karaoke_dragging_boundary: None,
            karaoke_drag_snapshot: None,
            second_sub_range_ms: None,
            second_sub_drag: None,
            second_sub_drag_orig: None,
            drag_pointer_down_seen: false,
            active_snap_hint: None,
            start_snapped_keyframe_ms: None,
            end_snapped_keyframe_ms: None,
            texture: None,
            cache_key: None,
            ring_head: 0,
            texture_uploads: 0,
            ruler_texture: None,
            ruler_cache_key: None,
            ruler_pixel_buf: Vec::new(),
            max_texture_side: 0,
            columns_buf: Vec::new(),
            partial_columns_buf: Vec::new(),
            prev_columns_buf: Vec::new(),
            peak_tile_cache: VecDeque::new(),
            waveform_bg_lut: Vec::new(),
            waveform_peak_lut: Vec::new(),
            waveform_lut_key: None,
            pixel_buf: Vec::new(),
            pixel_buf_any_stale: false,
            pixel_buf_stale_cols: Vec::new(),
            partial_pixel_buf: Vec::new(),
            shapes_buf: Vec::new(),
            spectrum_renderer: None,
            spectrum_renderer_fft: SpectrumQuality::Better.fft_size(),
            gpu_tile_lru: spectrum::TiledSpectrumLru::new(GPU_TILE_LRU_CAPACITY),
            gpu_tile_worker: spectrum::AsyncSpectrumTileWorker::new(),
            gpu_draws_scratch: Vec::new(),
            use_gpu_spectrum: false,
            gpu_target_format: None,
            gpu_auto_db_floor: -62.0,
            gpu_auto_db_ceil: -14.0,
            gpu_track_ceil_db: -22.0,
            gpu_calibrated_tile_max_rev: 0,
            gpu_sample_rate: 0,
            pending_karaoke_play: None,
            bg_precompute_key: None,
            spectrum_lut: None,
            gpu_lut_rgba: None,
            spectrum_rgba_buf: Vec::new(),
            spectrum_resample_scratch: Vec::new(),
            spectrum_col_map: Vec::new(),
            spectrum_refine_cursor: usize::MAX,
            needs_spectrum_calibration: true,
            defer_background_spectrum: false,
            spectrum_worker: spectrum_worker::SpectrumWorker::default(),
            frame_layout: AudioFrameLayout::default(),
            frame_layout_key: None,
            cached_start_on_kf: false,
            cached_end_on_kf: false,
            ruler_buf: String::new(),
            last_computed_columns: 0,
            total_computed_columns: 0,
            galley_epoch: ui_theme::GalleyEpoch::default(),
            ruler_key: None,
            ruler_ticks: Vec::new(),
            ruler_sec_galleys: vec![None; 60],
            ruler_full_galleys: Vec::new(),
            ruler_sec_key: (Color32::TRANSPARENT, 0),
            freq_scale_galleys: std::array::from_fn(|_| None),
            freq_scale_galley_key: (Color32::TRANSPARENT, 0),
            snap_badge_galleys: [None, None],
            snap_badge_galley_key: (Color32::TRANSPARENT, 0),
            snap_kf_galley: None,
            snap_kf_key: None,
            snap_kf_buf: String::with_capacity(24),
            last_snap_badge_text: String::with_capacity(24),
            kara_bar_scroll_x: 0.0,
            kara_bar_focus: None,
            kara_divider_xs: Vec::new(),
            kara_syl_rects: Vec::new(),
            kara_syl_galleys: Vec::new(),
            kara_btn_galleys: [None, None],
            kara_galley_key: (
                Color32::TRANSPARENT,
                Color32::TRANSPARENT,
                Color32::TRANSPARENT,
                0,
            ),
            karaoke_canvas_label_rects: Vec::new(),
            kara_canvas_syl_galleys: Vec::new(),
            kara_canvas_galley_key: (Color32::TRANSPARENT, 0),
            toolbar_rect: None,
            karaoke_bar_rect: None,
            kara_hover_key: None,
            kara_hover_buf: String::with_capacity(64),
            kara_hover_syl_text: String::with_capacity(32),
            kara_hover_galley: None,
            last_kara_hover_badge: String::with_capacity(64),
            toolbar_height: 33.32,
            indexing_progress: None,
            wheel_default_zoom: false,
            lock_scroll_on_cursor: false,
            left_drag_moves_end: true,
            inactive_lines_mode: 1,
            include_commented_inactive: false,
            draw_keyframes_dialogue: true,
            draw_keyframes_karaoke: true,
            draw_cursor_time: true,
            draw_video_position: true,
            spectrum_lut_scheme: SpectrumColorScheme::IcyBlue,
            gpu_lut_scheme: SpectrumColorScheme::IcyBlue,
            hover_time_buf: String::with_capacity(16),
            hover_digit_key: (0, 0),
            hover_digit_galleys: std::array::from_fn(|_| None),
            tool_atlas: None,
            tool_atlas_key: None,
            tool_atlas_cell_px: 22,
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

    /// Most recent `H:MM:SS.CC` timestamp formatted for the audio canvas hover hairline.
    #[inline]
    #[must_use]
    pub fn last_hover_timestamp(&self) -> &str {
        &self.hover_time_buf
    }

    /// Maps Schema v4 spectrum color scheme index (`0=IcyBlue, 1=Green, 2=Perceptual, 3=ThemePalette`).
    #[inline]
    pub fn set_spectrum_scheme_idx(&mut self, idx: u8) {
        self.spectrum_scheme = match idx {
            1 => SpectrumColorScheme::Green,
            2 => SpectrumColorScheme::Perceptual,
            3 => SpectrumColorScheme::ThemePalette,
            _ => SpectrumColorScheme::IcyBlue,
        };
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

        // Ensure every tile covering the visible slice is cached (recycling evicted Vecs).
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
                let mut tile_vec = if self.peak_tile_cache.len() >= MAX_PEAK_TILES {
                    self.peak_tile_cache
                        .pop_front()
                        .map_or_else(|| Vec::with_capacity(PEAK_TILE_COLS), |(_, v)| v)
                } else {
                    Vec::with_capacity(PEAK_TILE_COLS)
                };
                provider.query_columns_into(t_start, t_end, PEAK_TILE_COLS, &mut tile_vec);
                self.peak_tile_cache.push_back((key, tile_vec));
            }
        }

        let out = if into_partial {
            &mut self.partial_columns_buf
        } else {
            &mut self.columns_buf
        };
        out.clear();
        out.reserve(width_px);
        let zero_bucket = PeakBucket {
            min: 0,
            max: 0,
            rms: 0,
        };
        for tidx in first_tile..=last_tile {
            let tile_start = tidx.saturating_mul(PEAK_TILE_COLS_I64);
            let c0 = first_col.max(tile_start);
            let c1 = last_col.min(tile_start.saturating_add(PEAK_TILE_COLS_I64));
            if c1 <= c0 {
                continue;
            }
            #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
            let off0 = (c0 - tile_start) as usize;
            #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
            let off1 = (c1 - tile_start) as usize;
            let want = off1 - off0;
            let key = (zoom_bits, tidx);
            if let Some((_, cols)) = self.peak_tile_cache.iter().rev().find(|(k, _)| *k == key) {
                let start = off0.min(cols.len());
                let end = off1.min(cols.len());
                out.extend_from_slice(&cols[start..end]);
                let copied = end - start;
                if copied < want {
                    out.resize(out.len() + (want - copied), zero_bucket);
                }
            } else {
                out.resize(out.len() + want, zero_bucket);
            }
        }
    }

    fn ensure_spectrum_lut(&mut self, palette: &Palette, palette_rev: u64) {
        if self
            .spectrum_lut
            .as_ref()
            .is_none_or(|(r, _)| *r != palette_rev)
            || self.spectrum_lut_scheme != self.spectrum_scheme
        {
            let lut = ColorLut::build(self.spectrum_scheme, palette);
            self.spectrum_lut_scheme = self.spectrum_scheme;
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
            match self.spectrum_scheme {
                SpectrumColorScheme::IcyBlue | SpectrumColorScheme::Green => Color32::BLACK,
                SpectrumColorScheme::Perceptual => rgba(palette.spectrum_stops[0]),
                SpectrumColorScheme::ThemePalette => rgba(palette.audio_bg),
            }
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

        // Theme-derived 5-stop ramp matching the STFT spectrum palette.
        let stops: [Color32; 5] = palette.spectrum_stops.map(rgba);

        let max_y_f = (height_px - 1) as f32;
        let inv_mid = 1.0 / mid_y.max(1.0);

        if !self.spectrum_mode {
            let lut_key = (height_px, bg_base, zero_line_col, wave_peak);
            if self.waveform_lut_key != Some(lut_key)
                || self.waveform_bg_lut.len() != height_px
                || self.waveform_peak_lut.len() != height_px
            {
                self.waveform_bg_lut.clear();
                self.waveform_bg_lut.reserve(height_px);
                self.waveform_peak_lut.clear();
                self.waveform_peak_lut.reserve(height_px);
                for y in 0..height_px {
                    let dist = ((y as f32) - mid_y).abs() * inv_mid;
                    #[allow(clippy::cast_possible_truncation)]
                    let delta = (6.0 - dist * 12.0) as i16;
                    self.waveform_bg_lut.push(if y == mid_y_idx {
                        zero_line_col
                    } else {
                        shade_color(bg_base, delta)
                    });
                    self.waveform_peak_lut
                        .push(blend_color(wave_peak, wave_rms, dist * 0.35));
                }
                self.waveform_lut_key = Some(lut_key);
            }
        }

        let small_scroll = !self.spectrum_mode && (c1 - c0) <= 128;
        let zero_peak_col = if self.spectrum_mode {
            Color32::TRANSPARENT
        } else {
            if small_scroll {
                for y in 0..height_px {
                    let row_off = y * width_px;
                    self.pixel_buf[row_off + c0..row_off + c1].fill(self.waveform_bg_lut[y]);
                }
            }
            blend_color(self.waveform_bg_lut[mid_y_idx], wave_peak, 0.35)
        };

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
                if !small_scroll {
                    for y in 0..height_px {
                        self.pixel_buf[y * width_px + x] = self.waveform_bg_lut[y];
                    }
                }
                if col.min == 0 && col.max == 0 && col.rms == 0 {
                    self.pixel_buf[mid_y_idx * width_px + x] = zero_peak_col;
                    continue;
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
                    let bg_px = self.waveform_bg_lut[top_i];
                    self.pixel_buf[top_i * width_px + x] = blend_color(bg_px, wave_peak, cov);
                } else {
                    let top_cov = (1.0 - (y_top_f - top_i as f32)).clamp(0.0, 1.0);
                    let bot_cov = (y_bot_f - bot_i as f32).clamp(0.0, 1.0);
                    self.pixel_buf[top_i * width_px + x] =
                        blend_color(self.waveform_bg_lut[top_i], wave_peak, top_cov);
                    for y in (top_i + 1)..bot_i {
                        self.pixel_buf[y * width_px + x] = self.waveform_peak_lut[y];
                    }
                    self.pixel_buf[bot_i * width_px + x] =
                        blend_color(self.waveform_bg_lut[bot_i], wave_peak, bot_cov);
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
fn with_alpha(c: Color32, a: u8) -> Color32 {
    Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), a)
}

#[inline]
pub(crate) fn blend_color(bg: Color32, fg: Color32, alpha: f32) -> Color32 {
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
pub(crate) fn shade_color(c: Color32, delta: i16) -> Color32 {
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
        // Waveform/spectrum background is always a dark acoustic canvas in both Light & Dark themes.
        // Construct directly from unmultiplied `Rgba8` channels (never re-multiply premultiplied
        // `Color32` channels, which crushed selection fill to `#070F0C` — `W17b-05`).
        ColorRole::SelectionFill => {
            let s = pal.audio_selection;
            #[allow(clippy::cast_possible_truncation)]
            let r = ((u16::from(s.r) * 3 + 168 * 2) / 5) as u8;
            #[allow(clippy::cast_possible_truncation)]
            let g = ((u16::from(s.g) * 3 + 224 * 2) / 5) as u8;
            #[allow(clippy::cast_possible_truncation)]
            let b = ((u16::from(s.b) * 3 + 245 * 2) / 5) as u8;
            Color32::from_rgba_unmultiplied(r, g, b, s.a.max(96))
        }
        ColorRole::VideoFrameArea => {
            let s = pal.audio_selection;
            Color32::from_rgba_unmultiplied(s.r, s.g, s.b, s.a.max(56))
        }
        ColorRole::InactiveFill => {
            let c = pal.audio_inactive;
            Color32::from_rgba_unmultiplied(c.r, c.g, c.b, c.a.max(88))
        }
        ColorRole::InactiveBoundary => rgba(pal.audio_inactive_border),
        ColorRole::SelectionStartMarker => {
            let c = rgba(pal.error);
            if c.r() < 200 {
                brighten_color(c, 48)
            } else {
                c
            }
        }
        ColorRole::SelectionEndMarker => rgba(pal.overlay_handle),
        ColorRole::LineBoundary => rgba(pal.audio_line_boundary),
        // Bright pink/magenta keyframe line derived from theme palette (shifts under EyeComfort).
        ColorRole::KeyframeLine => rgba(pal.audio_keyframe),
        ColorRole::PlayCursor => rgba(pal.audio_play_cursor),
        ColorRole::VideoCursor => rgba(pal.audio_video_marker),
        ColorRole::KaraokeBoundary => rgba(karaoke_boundary_rgba(pal)),
        ColorRole::KaraokeLabelBg | ColorRole::KaraokeLabelActiveBg => {
            rgba(pal.audio_karaoke_label)
        }
        ColorRole::WaveformPeak | ColorRole::WaveformRms => rgba(pal.audio_waveform),
        ColorRole::SecondSubMarker | ColorRole::SecondSubHandle => {
            if theme::contrast(pal.audio_bg, pal.warning) >= 4.5 {
                rgba(pal.warning)
            } else {
                rgba(pal.audio_waveform_selected)
            }
        }
    }
}

#[inline]
fn snap_badge_text_color(bg: Rgba8, pal: &Palette) -> Color32 {
    let mut best = pal.audio_bg;
    let mut best_c = theme::contrast(bg, best);
    for cand in [pal.text_inverse, pal.text_primary] {
        let c = theme::contrast(bg, cand);
        if c > best_c {
            best_c = c;
            best = cand;
        }
    }
    rgba(best)
}

#[inline]
fn resolve_hover_time_origin(
    rect: Rect,
    line_x: f32,
    lbl_w: f32,
    lbl_h: f32,
    snap_pill_rect: Option<Rect>,
    ppp: f32,
) -> (f32, f32) {
    let min_tx = rect.left() + 2.0;
    let max_tx = (rect.right() - lbl_w - 2.0).max(min_tx);
    let preferred_tx = if line_x + 4.0 + lbl_w <= rect.right() - 2.0 {
        line_x + 4.0
    } else {
        line_x - 4.0 - lbl_w
    };
    let mut tx = snap_px(preferred_tx.clamp(min_tx, max_tx), ppp);
    let mut ty = snap_px(rect.top() + 2.0, ppp);
    if let Some(pill_r) = snap_pill_rect {
        let lbl_h = lbl_h.max(12.0);
        let candidate = Rect::from_min_size(Pos2::new(tx, ty), Vec2::new(lbl_w + 1.0, lbl_h + 1.0));
        if candidate.expand(2.0).intersects(pill_r) {
            let below_y = snap_px(pill_r.bottom() + 3.0, ppp);
            if below_y + lbl_h + 1.0 <= rect.bottom() - 1.0 {
                ty = below_y;
            } else if pill_r.right() + 4.0 + lbl_w <= rect.right() - 2.0 {
                tx = snap_px(pill_r.right() + 4.0, ppp);
            } else {
                tx = snap_px((pill_r.left() - 4.0 - lbl_w).max(min_tx), ppp);
            }
        }
    }
    (tx, ty)
}

fn push_dashed_vertical_line(
    shapes: &mut Vec<Shape>,
    x: f32,
    y_top: f32,
    y_bottom: f32,
    stroke: Stroke,
) {
    const DASH_LEN: f32 = 5.0;
    const GAP_LEN: f32 = 4.0;
    let step = DASH_LEN + GAP_LEN;
    let mut y = y_top;
    while y < y_bottom {
        let y_end = (y + DASH_LEN).min(y_bottom);
        shapes.push(Shape::line_segment(
            [Pos2::new(x, y), Pos2::new(x, y_end)],
            stroke,
        ));
        y += step;
    }
}

fn push_second_sub_overlay(
    shapes: &mut Vec<Shape>,
    rect: Rect,
    overlay: &SecondSubOverlay,
    ppp: f32,
    palette: &Palette,
) {
    let line_col = role_color(ColorRole::SecondSubMarker, palette);
    let handle_col = role_color(ColorRole::SecondSubHandle, palette);
    let halo_col = with_alpha(rgba(palette.audio_bg), 220);
    let line_w = (1.5 / ppp.max(0.5)).max(1.0);
    let halo_stroke = Stroke::new((line_w + 2.0).max(3.0), halo_col);
    let stroke = Stroke::new(line_w, line_col);
    for local_x in [overlay.start_x, overlay.end_x] {
        let sx = snap_px(rect.left() + local_x, ppp);
        if sx >= rect.left() && sx <= rect.right() {
            push_dashed_vertical_line(shapes, sx, rect.top(), rect.bottom(), halo_stroke);
            push_dashed_vertical_line(shapes, sx, rect.top(), rect.bottom(), stroke);
        }
    }
    for h in [overlay.start_handle, overlay.end_handle] {
        let hr = Rect::from_min_max(
            Pos2::new(rect.left() + h.x0, rect.top() + h.y0),
            Pos2::new(rect.left() + h.x1, rect.top() + h.y1),
        );
        if hr.right() >= rect.left() && hr.left() <= rect.right() {
            shapes.push(Shape::rect_stroke(
                hr,
                2.0,
                Stroke::new(1.0, halo_col),
                egui::StrokeKind::Outside,
            ));
            shapes.push(Shape::rect_filled(hr, 2.0, handle_col));
        }
    }
}

#[inline]
pub(crate) fn audio_scrollbar_track_color(pal: &Palette) -> Color32 {
    let base = if is_light_palette(pal) {
        shade_color(rgba(pal.audio_bg), 10)
    } else {
        blend_color(rgba(pal.well_bg), rgba(pal.audio_bg), 0.35)
    };
    blend_color(base, rgba(pal.audio_line_boundary), 0.24)
}

#[inline]
fn audio_canvas_separator_color(pal: &Palette) -> Color32 {
    blend_color(rgba(pal.audio_bg), rgba(pal.audio_line_boundary), 0.52)
}

#[inline]
pub(crate) fn karaoke_active_syllable_wash(pal: &Palette) -> Color32 {
    let base = blend_color(rgba(pal.grid_overlap), rgba(pal.audio_keyframe), 0.22);
    Color32::from_rgba_unmultiplied(base.r(), base.g(), base.b(), 88)
}

#[inline]
fn ensure_spectrum_renderer<'a>(
    renderer: &'a mut Option<RealtimeSpectrumRenderer>,
    cached_fft: &mut usize,
    spectrum_quality: u8,
) -> &'a mut RealtimeSpectrumRenderer {
    let target_fft = SpectrumQuality::from_u8(spectrum_quality).fft_size();
    if *cached_fft != target_fft || renderer.is_none() {
        *renderer = Some(RealtimeSpectrumRenderer::new(target_fft));
        *cached_fft = target_fft;
    }
    renderer.get_or_insert_with(|| RealtimeSpectrumRenderer::new(target_fft))
}

/// Renders the full Aegisub 3.5.1 audio panel (dark time ruler + waveform/spectrum canvas +
/// dark horizontal scrollbar with blue thumb + 3 aligned vertical sliders with blue thumbs +
/// pink/red Link toggle + ~20 coloured Aegisub audio toolbar icons) into `ui`.
#[allow(clippy::too_many_arguments)]
pub fn show_audio_panel(
    ui: &mut Ui,
    state: &mut AudioPanelState,
    provider: &dyn AudioColumnProvider,
    markers: &TimelineMarkerIndex,
    timing: Option<&mut DialogueTimingController>,
    karaoke: Option<&mut KaraokeTimingController>,
    palette: &Palette,
    palette_rev: u64,
    catalog: &Catalog,
) -> Option<AudioPanelAction> {
    show_audio_panel_with_snap(
        ui,
        state,
        provider,
        markers,
        None,
        timing,
        karaoke,
        palette,
        palette_rev,
        catalog,
    )
}

/// Renders the full Aegisub 3.5.1 audio panel with an optional [`SnapIndex`] for O(log N)
/// keyframe-midpoint, video-frame, and line-boundary snapping via [`DialogueTimingController`].
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub fn show_audio_panel_with_snap(
    ui: &mut Ui,
    state: &mut AudioPanelState,
    provider: &dyn AudioColumnProvider,
    markers: &TimelineMarkerIndex,
    snap_index: Option<&SnapIndex>,
    mut timing: Option<&mut DialogueTimingController>,
    mut karaoke: Option<&mut KaraokeTimingController>,
    palette: &Palette,
    palette_rev: u64,
    catalog: &Catalog,
) -> Option<AudioPanelAction> {
    state.play_selection_rect = None;
    state.toolbar_rect = None;
    state.karaoke_bar_rect = None;
    let mut action: Option<AudioPanelAction> = None;
    let quality = state.sync_spectrum_quality();
    if !state.viewport.ms_per_px.is_finite() || state.viewport.ms_per_px <= 0.0 {
        state.viewport.ms_per_px = h_zoom_to_ms_per_px(state.h_zoom);
    }
    state.viewport.total_duration_ms = state.viewport.total_duration_ms.max(provider.duration_ms());
    state.viewport.clamp_zoom();
    state.h_zoom = ms_per_px_to_h_zoom(state.viewport.ms_per_px);
    if !state.v_zoom.is_finite() || state.v_zoom <= 0.0 {
        state.v_zoom = 1.0;
    }
    if !state.volume.is_finite() || state.volume < 0.0 {
        state.volume = 1.0;
    }
    if !state.viewport.scroll_ms.is_finite() {
        state.viewport.scroll_ms = 0.0;
    }
    if !state.viewport.target_scroll_ms.is_finite() {
        state.viewport.target_scroll_ms = state.viewport.scroll_ms;
    }
    let ppp = ui.ctx().pixels_per_point();
    let generation = state.galley_epoch.sync(ui.ctx());
    ui.spacing_mut().item_spacing.y = 0.0;
    let (tool_atlas_id, tool_cell_px) = ensure_audio_tool_atlas(
        ui.ctx(),
        &mut state.tool_atlas,
        &mut state.tool_atlas_key,
        &mut state.tool_atlas_cell_px,
        ppp,
        palette,
    );
    let spec_floor_rgba = match state.spectrum_scheme {
        SpectrumColorScheme::IcyBlue | SpectrumColorScheme::Green => Rgba8::rgb(0, 0, 0),
        SpectrumColorScheme::Perceptual => palette.spectrum_stops[0],
        SpectrumColorScheme::ThemePalette => palette.audio_bg,
    };
    let spec_floor = rgba(spec_floor_rgba);

    let ruler_h = 16.8;
    let kara_bar_h = if state.karaoke_mode && karaoke.is_some() {
        22.0
    } else {
        0.0
    };
    let kara_gap = if kara_bar_h > 0.0 { 2.0 } else { 0.0 };
    let scrollbar_h = 11.0;
    let scrollbar_gap = 3.0;
    let toolbar_h = if state.toolbar_height.is_finite() {
        state.toolbar_height.clamp(24.0, 44.0)
    } else {
        33.32
    };
    let tool_btn_side = (toolbar_h - 12.0).clamp(18.0, 24.0);
    let slider_strip_w = 78.0;
    let total_canvas_h =
        (ui.available_height() - toolbar_h - scrollbar_gap - kara_bar_h - kara_gap).max(76.0);
    let wave_h = (total_canvas_h - ruler_h - scrollbar_h).max(44.0);
    let canvas_w = (ui.available_width() - slider_strip_w - 6.0).max(100.0);

    let mut canvas_hovered = false;
    let mut canvas_has_focus = false;
    let mut canvas_clicked = false;
    let mut canvas_resp_id: Option<egui::Id> = None;

    ui.horizontal(|ui| {
        // Left: dark time ruler + waveform/spectrum canvas + dark horizontal scrollbar.
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 0.0;

            // 1. Dark top time ruler with repeating 1-major-interval tick tile & cached galleys.
            let (_, ruler_rect) = ui.allocate_space(Vec2::new(canvas_w, ruler_h));

            state.viewport.width_px = canvas_w.max(1.0);
            state.viewport.height_px = wave_h.max(1.0);
            if state.play_cursor_ms.is_none() {
                state.user_scrolled_during_playback = false;
            }
            if state.lock_scroll_on_cursor
                && !state.user_scrolled_during_playback
                && let Some(cursor_ms) = state.play_cursor_ms
            {
                let ms_px =
                    if state.viewport.ms_per_px.is_finite() && state.viewport.ms_per_px > 0.0 {
                        state.viewport.ms_per_px.max(1e-6)
                    } else {
                        10.0
                    };
                let vis_dur = f64::from(state.viewport.width_px.max(0.0)) * ms_px;
                let target_scroll = cursor_ms as f64 - vis_dur * 0.5;
                state.viewport.scroll_ms = target_scroll;
                state.viewport.target_scroll_ms = target_scroll;
                clamp_viewport_scroll(&mut state.viewport, provider.duration_ms());
            }
            let vis = state.viewport.visible_range_ms();
            let span_ms = (vis.end_ms - vis.start_ms).max(100);

            paint_time_ruler(
                ui,
                state,
                ruler_rect,
                canvas_w,
                vis.start_ms,
                vis.end_ms,
                span_ms,
                ppp,
                generation,
                palette,
                palette_rev,
            );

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
                spectrum_scheme: state.spectrum_scheme,
                freq_scale: state.spectrum_freq_scale,
                cutoff_hz_bits: state.spectrum_cutoff_hz.to_bits(),
                v_zoom_bits: state.v_zoom.to_bits(),
                ms_per_px_bits: state.viewport.ms_per_px.to_bits(),
                spectrum_quality: quality.as_u8(),
                palette_rev,
            };

            let background_pcm = provider
                .background_spectrum()
                .filter(|_| state.spectrum_mode && sr > 0 && state.spectrum_worker.available());

            // Check GPU tiled spectrum FIRST so we never run wasted CPU FFTs or upload discarded
            // full-viewport textures while GPU tiles are ready and covering the viewport.
            let mut has_gpu_draws = false;
            let mut gpu_full_coverage = false;
            let mut gpu_spectrum_active = false;
            if let Some(plan) = plan_gpu_tile_draws(state, vis, sr, background_pcm) {
                gpu_spectrum_active = background_pcm.is_some();
                let any_missing_exact = plan.any_missing_exact;
                let full_coverage = plan.full_coverage;
                let non_empty = !plan.draws.is_empty();
                if !state.defer_background_spectrum && any_missing_exact {
                    provider.request_spectrum_audio(vis.start_ms + (vis.end_ms - vis.start_ms) / 2);
                    if state.gpu_tile_worker.hi_pending_count() > 0 {
                        ui.ctx()
                            .request_repaint_after(std::time::Duration::from_millis(16));
                    }
                }
                if non_empty {
                    gpu_full_coverage = full_coverage;
                    has_gpu_draws = true;
                }
            }

            let is_first_panel_pass = state.cache_key.is_none();
            let spectrum_cols_per_frame: usize = 32;
            let waveform_cache_missed = state.cache_key != Some(key);
            if background_pcm.is_none() || gpu_spectrum_active {
                state.spectrum_worker.forget_displayed();
            }
            if gpu_full_coverage || gpu_spectrum_active {
                state.last_computed_columns = 0;
            } else if let Some(reader) = background_pcm {
                state.show_background_spectrum(ui, key, provider, reader, palette, palette_rev);
            } else if !waveform_cache_missed {
                if state.spectrum_refine_cursor < tex_w
                    && state.spectrum_mode
                    && sr > 0
                    && state.texture.is_some()
                {
                    refine_cpu_spectrum_step(
                        ui,
                        state,
                        provider,
                        vis,
                        tex_w,
                        tex_h,
                        sr,
                        palette,
                        palette_rev,
                        spec_floor_rgba,
                        spectrum_cols_per_frame,
                    );
                } else {
                    state.last_computed_columns = 0;
                }
            } else {
                // Detect pure horizontal scroll by N pixels -> ring-buffer set_partial of ONLY N
                // columns (zero full-buffer copy_within, zero full-texture clone/upload).
                // Sub-pixel deltas (`d == 0`) keep the cached texture AND advance any in-progress
                // CPU spectrum refinement cleanly so we never loop 125 Hz repaints forever.
                let scroll_match: Option<isize> = state.cache_key.and_then(|prev| {
                    if state.texture.is_some()
                        && (!key.spectrum_mode || sr > 0)
                        && prev.width_px == key.width_px
                        && prev.height_px == key.height_px
                        && prev.sample_rate == key.sample_rate
                        && prev.spectrum_mode == key.spectrum_mode
                        && prev.spectrum_scheme == key.spectrum_scheme
                        && prev.freq_scale == key.freq_scale
                        && prev.cutoff_hz_bits == key.cutoff_hz_bits
                        && prev.v_zoom_bits == key.v_zoom_bits
                        && prev.ms_per_px_bits == key.ms_per_px_bits
                        && prev.spectrum_quality == key.spectrum_quality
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
                        if d.unsigned_abs() <= max_sync_shift {
                            return Some(d);
                        }
                    }
                    None
                });

                if scroll_match == Some(0) {
                    // Sub-pixel scroll (< 0.5 px): keep cached texture and ring_head intact,
                    // yet execute one refine step if CPU spectrum refinement is still in progress
                    // so `spectrum_refine_cursor` finishes cleanly to `usize::MAX` (0 idle repaints).
                    if state.spectrum_refine_cursor < tex_w
                        && state.spectrum_mode
                        && sr > 0
                        && state.texture.is_some()
                    {
                        let step_vis = state.cache_key.map_or(vis, |pk| TimeRangeMs {
                            start_ms: pk.start_ms,
                            end_ms: pk.end_ms,
                        });
                        refine_cpu_spectrum_step(
                            ui,
                            state,
                            provider,
                            step_vis,
                            tex_w,
                            tex_h,
                            sr,
                            palette,
                            palette_rev,
                            spec_floor_rgba,
                            spectrum_cols_per_frame,
                        );
                    } else {
                        state.last_computed_columns = 0;
                    }
                } else if let Some(delta_px) = scroll_match {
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
                    let first_w = d.min(tex_w - write_x);
                    let second_w = d - first_w;

                    let span_f = (vis.end_ms - vis.start_ms).max(1) as f64;
                    #[allow(clippy::cast_possible_truncation)]
                    let sub_s = vis.start_ms
                        + ((dirty_range.start as f64 / tex_w as f64) * span_f).round() as i64;
                    #[allow(clippy::cast_possible_truncation)]
                    let sub_e = vis.start_ms
                        + ((dirty_range.end as f64 / tex_w as f64) * span_f).round() as i64;

                    if state.spectrum_mode && sr > 0 {
                        state.ensure_spectrum_lut(palette, palette_rev);
                        if state.spectrum_rgba_buf.len() < strip_total {
                            state.spectrum_rgba_buf.resize(strip_total, spec_floor_rgba);
                        }
                        let spec = SpectrumViewportSpec {
                            width_px: d,
                            height_px: tex_h,
                            start_ms: sub_s,
                            end_ms: sub_e.max(sub_s + 1),
                            sample_rate: sr,
                            v_zoom: state.v_zoom,
                            freq_scale: state.spectrum_freq_scale,
                        };
                        let cutoff_hz = state.spectrum_cutoff_hz;
                        let renderer = ensure_spectrum_renderer(
                            &mut state.spectrum_renderer,
                            &mut state.spectrum_renderer_fft,
                            state.spectrum_quality,
                        );
                        renderer.set_cutoff_hz(cutoff_hz);
                        if let Some((_, ref lut)) = state.spectrum_lut {
                            let _trace = perf_metrics::frame_trace::span("ui.spectrum_fft");
                            renderer.render_columns_range_with(
                                spec,
                                0..d,
                                lut,
                                |s0, count, buf| provider.read_mono_i16(s0, count, buf),
                                &mut state.spectrum_rgba_buf[..strip_total],
                            );
                        }
                        upload_spectrum_ring_strip(
                            &state.spectrum_rgba_buf[..strip_total],
                            state.texture.as_mut(),
                            write_x,
                            d,
                            tex_w,
                            tex_h,
                        );
                        mark_stale_ring_cols(
                            &mut state.pixel_buf_stale_cols,
                            &mut state.pixel_buf_any_stale,
                            write_x,
                            d,
                            tex_w,
                        );
                        state.spectrum_refine_cursor = adjust_refine_cursor_on_scroll(
                            state.spectrum_refine_cursor,
                            delta_px,
                            tex_w,
                        );
                        if state.spectrum_refine_cursor < tex_w {
                            ui.ctx()
                                .request_repaint_after(std::time::Duration::from_millis(8));
                        }
                    } else {
                        state.partial_pixel_buf.resize(strip_total, Color32::BLACK);
                        state.query_columns_cached(provider, sub_s, sub_e.max(sub_s + 1), d, true);
                        // Swap scratch buffers briefly to rasterize only the d-wide strip.
                        std::mem::swap(&mut state.columns_buf, &mut state.partial_columns_buf);
                        std::mem::swap(&mut state.pixel_buf, &mut state.partial_pixel_buf);
                        state.rasterize_columns_range(d, tex_h, 0..d, palette);
                        std::mem::swap(&mut state.columns_buf, &mut state.partial_columns_buf);
                        std::mem::swap(&mut state.pixel_buf, &mut state.partial_pixel_buf);

                        if let Some(ref mut tex) = state.texture {
                            if second_w == 0 {
                                state.partial_pixel_buf.truncate(strip_total);
                                let pixels = std::mem::take(&mut state.partial_pixel_buf);
                                let img = ColorImage::new([d, tex_h], pixels);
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
                                    ColorImage::new([first_w, tex_h], p1),
                                    TextureOptions::NEAREST,
                                );
                                tex.set_partial(
                                    [0, 0],
                                    ColorImage::new([second_w, tex_h], p2),
                                    TextureOptions::NEAREST,
                                );
                            }
                        }
                        state.spectrum_refine_cursor = usize::MAX;
                    }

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
                        let bg32 = state.spectrum_lut.as_ref().map_or(spec_floor, |(_, l)| {
                            let b = l.normal[0];
                            Color32::from_rgb(b.r, b.g, b.b)
                        });
                        let incremental =
                            state.texture.is_some() && tex_w > spectrum_cols_per_frame;
                        if incremental {
                            // Instant rescaled preview from cached columns ONLY when refinement has
                            // settled completely; otherwise paint clean dark floor on disjoint jumps
                            // and refine incrementally.
                            let can_resample = state.spectrum_refine_cursor == usize::MAX
                                && prev_key.is_some_and(|pk| {
                                    pk.width_px == tex_w
                                        && pk.height_px == tex_h
                                        && pk.spectrum_mode
                                        && pk.freq_scale == key.freq_scale
                                        && pk.cutoff_hz_bits == key.cutoff_hz_bits
                                        && pk.spectrum_quality == key.spectrum_quality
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
                                            let phys = (oi + prev_ring) % tex_w;
                                            if !state.pixel_buf_any_stale
                                                || !is_ring_col_stale(
                                                    &state.pixel_buf_stale_cols,
                                                    phys,
                                                )
                                            {
                                                *dst_col = phys;
                                            }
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
                                state.pixel_buf_any_stale = false;
                            } else {
                                state.pixel_buf.resize(total, bg32);
                                state.pixel_buf.fill(bg32);
                                state.pixel_buf_any_stale = false;
                            }
                            // Defer FFT refinement to the next frame so selection_click jumps
                            // never stall the UI thread with synchronous FFTs.
                            state.spectrum_refine_cursor = 0;
                            computed_cols = 0;
                            ui.ctx()
                                .request_repaint_after(std::time::Duration::from_millis(8));
                        } else {
                            // First-screen coarse stride-4 preview on wide viewports (> 600 px)
                            // with immediate column duplication and progressive refinement on
                            // subsequent frames.
                            const COARSE_MIN_W: usize = 600;
                            const COARSE_STRIDE: usize = 4;
                            let use_coarse = state.texture.is_none() && tex_w > COARSE_MIN_W;
                            let render_w = if use_coarse {
                                tex_w.div_ceil(COARSE_STRIDE)
                            } else {
                                tex_w
                            };
                            let render_total = render_w.saturating_mul(tex_h);
                            if state.spectrum_rgba_buf.len() < render_total {
                                state
                                    .spectrum_rgba_buf
                                    .resize(render_total, spec_floor_rgba);
                            }
                            let spec = SpectrumViewportSpec {
                                width_px: render_w,
                                height_px: tex_h,
                                start_ms: vis.start_ms,
                                end_ms: vis.end_ms,
                                sample_rate: sr,
                                v_zoom: state.v_zoom,
                                freq_scale: state.spectrum_freq_scale,
                            };
                            let cutoff_hz = state.spectrum_cutoff_hz;
                            let renderer = ensure_spectrum_renderer(
                                &mut state.spectrum_renderer,
                                &mut state.spectrum_renderer_fft,
                                state.spectrum_quality,
                            );
                            renderer.set_cutoff_hz(cutoff_hz);
                            if let Some((_, ref lut)) = state.spectrum_lut {
                                let _trace = perf_metrics::frame_trace::span("ui.spectrum_fft");
                                renderer.render_columns_range_with(
                                    spec,
                                    0..render_w,
                                    lut,
                                    |s0, count, buf| provider.read_mono_i16(s0, count, buf),
                                    &mut state.spectrum_rgba_buf[..render_total],
                                );
                            }
                            if use_coarse {
                                expand_coarse_spectrum_rgba(
                                    &state.spectrum_rgba_buf[..render_total],
                                    render_w,
                                    tex_w,
                                    tex_h,
                                    &mut state.pixel_buf,
                                );
                                computed_cols = render_w;
                                state.pixel_buf_any_stale = false;
                                state.spectrum_refine_cursor = 0;
                                ui.ctx()
                                    .request_repaint_after(std::time::Duration::from_millis(8));
                            } else {
                                state.pixel_buf.clear();
                                state.pixel_buf.reserve(total);
                                state.pixel_buf.extend(
                                    state.spectrum_rgba_buf[..total]
                                        .iter()
                                        .map(|c| Color32::from_rgb(c.r, c.g, c.b)),
                                );
                                state.pixel_buf_any_stale = false;
                                state.spectrum_refine_cursor = usize::MAX;
                            }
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
                        state.pixel_buf_any_stale = false;
                        let upload_pixels = if state.spectrum_mode {
                            state.pixel_buf.clone()
                        } else {
                            std::mem::take(&mut state.pixel_buf)
                        };
                        let img = ColorImage::new([tex_w, tex_h], upload_pixels);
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
            if has_gpu_draws && !state.gpu_draws_scratch.is_empty() {
                if !gpu_full_coverage {
                    painter.rect_filled(rect, 0.0, spec_floor);
                }
                let lut_rgba = state.ensure_gpu_lut_rgba(palette, palette_rev);
                let cb = SpectrumGpuCallback {
                    palette_rev,
                    scheme: state.spectrum_scheme,
                    lut_rgba,
                    draws: state.gpu_draws_scratch.clone(),
                    target_format: state.gpu_target_format,
                };
                painter.add(cb.into_paint_callback(rect));
                painted_gpu = true;
            }
            if painted_gpu {
                // Rendered directly on GPU via WGSL tile shader + 1D LUT.
            } else if background_pcm.is_some() {
                // Reuse the last rendered background-spectrum texture shifted by the horizontal
                // scroll delta so scrolling never flashes blank while the worker catches up.
                let displayed = state.spectrum_worker.displayed_key().filter(|disp| {
                    disp.spectrum_mode == key.spectrum_mode
                        && disp.spectrum_scheme == key.spectrum_scheme
                        && disp.freq_scale == key.freq_scale
                        && disp.cutoff_hz_bits == key.cutoff_hz_bits
                        && disp.spectrum_quality == key.spectrum_quality
                        && disp.ms_per_px_bits == key.ms_per_px_bits
                        && disp.palette_rev == key.palette_rev
                });
                if let (Some(tex), Some(disp)) = (state.texture.as_ref(), displayed) {
                    if disp.start_ms == vis.start_ms && disp.end_ms == vis.end_ms {
                        painter.image(
                            tex.id(),
                            rect,
                            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                            Color32::WHITE,
                        );
                    } else {
                        painter.rect_filled(rect, 0.0, spec_floor);
                        let ov_start = vis.start_ms.max(disp.start_ms);
                        let ov_end = vis.end_ms.min(disp.end_ms);
                        let vis_span = (vis.end_ms - vis.start_ms).max(1) as f64;
                        let disp_span = (disp.end_ms - disp.start_ms).max(1) as f64;
                        if ov_end > ov_start {
                            #[allow(clippy::cast_possible_truncation)]
                            let dst_x0 = snap_px(
                                rect.left()
                                    + (((ov_start - vis.start_ms) as f64 / vis_span) as f32)
                                        * rect.width(),
                                ppp,
                            );
                            #[allow(clippy::cast_possible_truncation)]
                            let dst_x1 = snap_px(
                                rect.left()
                                    + (((ov_end - vis.start_ms) as f64 / vis_span) as f32)
                                        * rect.width(),
                                ppp,
                            );
                            #[allow(clippy::cast_possible_truncation)]
                            let u0 = ((ov_start - disp.start_ms) as f64 / disp_span).clamp(0.0, 1.0)
                                as f32;
                            #[allow(clippy::cast_possible_truncation)]
                            let u1 = ((ov_end - disp.start_ms) as f64 / disp_span).clamp(0.0, 1.0)
                                as f32;
                            if dst_x1 > dst_x0 && u1 > u0 {
                                painter.image(
                                    tex.id(),
                                    Rect::from_min_max(
                                        Pos2::new(dst_x0, rect.top()),
                                        Pos2::new(dst_x1, rect.bottom()),
                                    ),
                                    Rect::from_min_max(Pos2::new(u0, 0.0), Pos2::new(u1, 1.0)),
                                    Color32::WHITE,
                                );
                            }
                        }
                    }
                } else {
                    painter.rect_filled(rect, 0.0, spec_floor);
                }
            } else if let Some(ref tex) = state.texture {
                let (u0_sub, u1_sub) = compute_cpu_texture_uv_window(
                    viewport_scroll_ms(&state.viewport),
                    f64::from(state.viewport.width_px) * state.viewport.ms_per_px,
                    state.cache_key.map_or(vis, |pk| TimeRangeMs {
                        start_ms: pk.start_ms,
                        end_ms: pk.end_ms,
                    }),
                );
                paint_cpu_ring_texture(
                    &painter,
                    tex,
                    rect,
                    ppp,
                    state.ring_head,
                    tex_w,
                    u0_sub,
                    u1_sub,
                );
            } else {
                painter.rect_filled(rect, 0.0, spec_floor);
            }

            let kara_bounds = if state.karaoke_mode {
                karaoke
                    .as_deref()
                    .map_or(&[][..], KaraokeTimingController::boundaries_ms)
            } else {
                &[]
            };
            let active_kara_syl = if state.karaoke_mode {
                karaoke
                    .as_deref()
                    .map(KaraokeTimingController::active_syllable)
            } else {
                None
            };
            let video_marker = if state.draw_video_position {
                timing
                    .as_deref()
                    .and_then(DialogueTimingController::video_marker)
                    .or_else(|| {
                        state.video_marker_ms.map(|ms| VideoPositionMarker {
                            position_ms: ms,
                            frame_start_ms: ms,
                            frame_end_ms: ms,
                        })
                    })
            } else {
                None
            };
            let fl_key = FrameLayoutCacheKey {
                width_bits: state.viewport.width_px.to_bits(),
                height_bits: state.viewport.height_px.to_bits(),
                kara_strip_bits: state.viewport.karaoke_strip_height_px.to_bits(),
                scroll_ms_bits: state.viewport.scroll_ms.to_bits(),
                ms_per_px_bits: state.viewport.ms_per_px.to_bits(),
                selection: state.active_selection,
                play_cursor_ms: state.play_cursor_ms,
                video_marker,
                inactive_hash: hash_spans(&state.inactive_spans),
                inactive_lines_mode: state.inactive_lines_mode,
                kara_hash: hash_i64_slice(kara_bounds),
                active_kara_syl,
                markers_gen: markers.generation(),
            };
            if state.frame_layout_key != Some(fl_key) {
                let effective_inactive: &[TimeRangeMs] = if state.inactive_lines_mode == 0 {
                    &[]
                } else {
                    &state.inactive_spans
                };
                let input = AudioFrameInput {
                    viewport: state.viewport,
                    selection: state.active_selection,
                    inactive_spans: effective_inactive,
                    markers,
                    play_cursor_ms: state.play_cursor_ms,
                    video_marker,
                    karaoke_boundaries_ms: kara_bounds,
                    active_karaoke_syllable: active_kara_syl,
                };
                build_frame_layout(&input, None, &mut state.frame_layout);
                state.cached_start_on_kf =
                    is_on_keyframe(&markers.keyframes_ms, state.active_selection.start_ms);
                state.cached_end_on_kf =
                    is_on_keyframe(&markers.keyframes_ms, state.active_selection.end_ms);
                state.frame_layout_key = Some(fl_key);
            }

            let first_pass_hover_pos = if is_first_panel_pass {
                ui.input(|i| {
                    if i.pointer.any_down() {
                        None
                    } else {
                        i.pointer.hover_pos().filter(|p| rect.contains(*p))
                    }
                })
            } else {
                None
            };
            let wheel_hovered = resp.hovered()
                || first_pass_hover_pos.is_some_and(|p| {
                    ui.ctx()
                        .layer_id_at(p)
                        .is_none_or(|lid| lid == ui.layer_id())
                });
            if wheel_hovered {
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
                let zoom_h = if state.wheel_default_zoom {
                    !ctrl && !shift
                } else {
                    ctrl
                };
                if zoom_h && wheel_y.is_finite() && wheel_y.abs() > 0.1 {
                    let scale_factor = if wheel_y > 0.0 { 1.0 / 1.15 } else { 1.15 };
                    let anchor_x = ui
                        .input(|i| i.pointer.hover_pos())
                        .map_or_else(|| rect.width() * 0.5, |p| p.x - rect.left())
                        .clamp(0.0, rect.width().max(1.0));
                    state.viewport.total_duration_ms =
                        state.viewport.total_duration_ms.max(provider.duration_ms());
                    state
                        .viewport
                        .zoom_anchored_by_factor(scale_factor, anchor_x);
                    state.h_zoom = ms_per_px_to_h_zoom(state.viewport.ms_per_px);
                    clamp_viewport_scroll(&mut state.viewport, provider.duration_ms());
                    if state.play_cursor_ms.is_some() {
                        state.user_scrolled_during_playback = true;
                    }
                } else if shift && shift_delta.is_finite() && shift_delta.abs() > 0.1 {
                    let factor = if shift_delta > 0.0 { 1.15 } else { 1.0 / 1.15 };
                    let base_v = if state.v_zoom.is_finite() {
                        state.v_zoom
                    } else {
                        1.0
                    };
                    state.v_zoom = (base_v * factor).clamp(0.25, 4.0);
                    sync_v_zoom_volume(state, false);
                } else {
                    let combined = if wheel_x.abs() > 0.1 {
                        -wheel_x
                    } else {
                        -wheel_y
                    };
                    if combined.is_finite() && combined.abs() > 0.1 {
                        let delta_ms = f64::from(combined) * state.viewport.ms_per_px * 2.5;
                        let prev_scroll = state.viewport.scroll_ms;
                        let next_scroll = (prev_scroll + delta_ms).clamp(0.0, max_scroll);
                        state.viewport.scroll_ms = next_scroll;
                        state.viewport.target_scroll_ms = next_scroll;
                        if (next_scroll - prev_scroll).abs() > f64::EPSILON {
                            ui.ctx().request_repaint();
                        }
                        if state.play_cursor_ms.is_some() {
                            state.user_scrolled_during_playback = true;
                        }
                    }
                }
            }

            // Batch all canvas overlay shapes into `state.shapes_buf` and flush with a single
            // `painter.extend(...)` lock acquisition (0 heap allocations in steady state).
            state.shapes_buf.clear();
            let is_light = is_light_palette(palette);

            // Subtle VAD speech-region indicator bars along the bottom of the timeline.
            if !state.vad_segments.is_empty() {
                let vad_alpha = if is_light { 130 } else { 110 };
                let vad_col = with_alpha(rgba(palette.audio_waveform), vad_alpha);
                let bar_y0 = (rect.bottom() - 4.0).max(rect.top());
                let bar_y1 = rect.bottom();
                for seg in &state.vad_segments {
                    if seg.end_ms < vis.start_ms || seg.start_ms > vis.end_ms {
                        continue;
                    }
                    let x0 = (rect.left() + state.viewport.ms_to_x(seg.start_ms))
                        .clamp(rect.left(), rect.right());
                    let x1 =
                        (rect.left() + state.viewport.ms_to_x(seg.end_ms)).clamp(x0, rect.right());
                    if x1 - x0 >= 1.0 {
                        state.shapes_buf.push(Shape::rect_filled(
                            Rect::from_min_max(Pos2::new(x0, bar_y0), Pos2::new(x1, bar_y1)),
                            1.0,
                            vad_col,
                        ));
                    }
                }
            }

            let has_active_kara_syls =
                state.karaoke_mode && karaoke.as_deref().is_some_and(|k| k.syllable_count() > 0);
            let timing_dirty = timing
                .as_deref()
                .is_some_and(DialogueTimingController::is_dirty);
            for span in &state.frame_layout.spans {
                if has_active_kara_syls && span.role == ColorRole::SelectionFill {
                    continue;
                }
                let sr = Rect::from_min_max(
                    Pos2::new(rect.left() + span.rect.x0, rect.top() + span.rect.y0),
                    Pos2::new(rect.left() + span.rect.x1, rect.top() + span.rect.y1),
                );
                let fill = if span.role == ColorRole::SelectionFill && timing_dirty {
                    Color32::from_rgba_unmultiplied(245, 96, 112, 98)
                } else {
                    role_color(span.role, palette)
                };
                state.shapes_buf.push(Shape::rect_filled(sr, 0.0, fill));
                if span.role == ColorRole::SelectionFill && sr.width() >= 2.0 {
                    let rail_col = if timing_dirty {
                        Color32::from_rgba_unmultiplied(255, 130, 142, 210)
                    } else {
                        Color32::from_rgba_unmultiplied(150, 224, 232, 185)
                    };
                    let rail_stroke = Stroke::new((1.5 / ppp.max(0.5)).max(1.0), rail_col);
                    let top_y = snap_px(sr.top() + 0.75, ppp);
                    let bot_y = snap_px(sr.bottom() - 0.75, ppp);
                    state.shapes_buf.push(Shape::line_segment(
                        [Pos2::new(sr.left(), top_y), Pos2::new(sr.right(), top_y)],
                        rail_stroke,
                    ));
                    state.shapes_buf.push(Shape::line_segment(
                        [Pos2::new(sr.left(), bot_y), Pos2::new(sr.right(), bot_y)],
                        rail_stroke,
                    ));
                }
            }

            // Pass 0.6: Vivid translucent violet wash over the currently selected / playing syllable in Karaoke Mode.
            if has_active_kara_syls && let Some(k) = karaoke.as_deref() {
                let highlight_idx = state
                    .play_cursor_ms
                    .filter(|&pm| pm >= k.line_start_ms() && pm < k.line_end_ms())
                    .and_then(|pm| {
                        (0..k.syllable_count()).find(|&idx| {
                            k.syllable(idx)
                                .is_some_and(|s| pm >= s.start_ms && pm < s.end_ms)
                        })
                    })
                    .unwrap_or_else(|| k.active_syllable());
                if let Some(syl) = k.syllable(highlight_idx) {
                    let sx0 = (rect.left() + state.viewport.ms_to_x(syl.start_ms))
                        .clamp(rect.left(), rect.right());
                    let sx1 =
                        (rect.left() + state.viewport.ms_to_x(syl.end_ms)).clamp(sx0, rect.right());
                    if sx1 > sx0 + 0.5 {
                        let wash_rect = Rect::from_min_max(
                            Pos2::new(sx0, rect.top()),
                            Pos2::new(sx1, rect.bottom()),
                        );
                        state.shapes_buf.push(Shape::rect_filled(
                            wash_rect,
                            0.0,
                            karaoke_active_syllable_wash(palette),
                        ));
                    }
                }
            }

            // Pass 1: subtle line boundaries, inactive line boundary lines + tick caps, and video cursor.
            let thin_w = 1.0 / ppp.max(0.5);
            let rect_left = rect.left();
            let rect_top = rect.top();
            let rect_bottom = rect.bottom();
            if state.inactive_lines_mode != 0 && !state.inactive_spans.is_empty() {
                let inact_bd_col = role_color(ColorRole::InactiveBoundary, palette);
                let inact_bd_stroke = Stroke::new(thin_w, inact_bd_col);
                let sel_s = state.active_selection.start_ms;
                let sel_e = state.active_selection.end_ms;
                for &sp in &state.inactive_spans {
                    let (s_ms, e_ms) = if sp.start_ms <= sp.end_ms {
                        (sp.start_ms, sp.end_ms)
                    } else {
                        (sp.end_ms, sp.start_ms)
                    };
                    if e_ms < vis.start_ms || s_ms > vis.end_ms {
                        continue;
                    }
                    let span_px =
                        (state.viewport.ms_to_x(e_ms) - state.viewport.ms_to_x(s_ms)).abs();
                    let draw_caps = span_px >= 8.0;
                    for (is_start, ms) in [(true, s_ms), (false, e_ms)] {
                        if !is_start && e_ms == s_ms {
                            continue;
                        }
                        if ms == sel_s || ms == sel_e || ms < vis.start_ms || ms > vis.end_ms {
                            continue;
                        }
                        let sx = snap_px(rect_left + state.viewport.ms_to_x(ms), ppp);
                        if sx >= rect_left && sx <= rect.right() {
                            state.shapes_buf.push(Shape::line_segment(
                                [Pos2::new(sx, rect_top), Pos2::new(sx, rect_bottom)],
                                inact_bd_stroke,
                            ));
                            if draw_caps {
                                let cap_x = if is_start {
                                    (sx + 4.0).min(rect.right())
                                } else {
                                    (sx - 4.0).max(rect_left)
                                };
                                let top_y = snap_px(rect_top + 0.5, ppp);
                                let bot_y = snap_px(rect_bottom - 0.5, ppp);
                                state.shapes_buf.push(Shape::line_segment(
                                    [Pos2::new(sx, top_y), Pos2::new(cap_x, top_y)],
                                    inact_bd_stroke,
                                ));
                                state.shapes_buf.push(Shape::line_segment(
                                    [Pos2::new(sx, bot_y), Pos2::new(cap_x, bot_y)],
                                    inact_bd_stroke,
                                ));
                            }
                        }
                    }
                }
            }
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
                let sx = snap_px(rect_left + m.x, ppp);
                state.shapes_buf.push(Shape::line_segment(
                    [Pos2::new(sx, rect_top), Pos2::new(sx, rect_bottom)],
                    Stroke::new(thin_w, role_color(m.role, palette)),
                ));
            }

            // Pass 2: bright pink/magenta full-height keyframes drawn over waveform, spectrum & selection.
            let show_kfs = if state.karaoke_mode {
                state.draw_keyframes_karaoke
            } else {
                state.draw_keyframes_dialogue
            };
            if show_kfs {
                let kf_w = (1.5 / ppp.max(0.5)).max(1.0);
                let kf_stroke = Stroke::new(kf_w, role_color(ColorRole::KeyframeLine, palette));
                for m in &state.frame_layout.markers {
                    if m.role != ColorRole::KeyframeLine {
                        continue;
                    }
                    let sx = snap_px(rect_left + m.x, ppp);
                    state.shapes_buf.push(Shape::line_segment(
                        [Pos2::new(sx, rect_top), Pos2::new(sx, rect_bottom)],
                        kf_stroke,
                    ));
                }
            }

            // Pass 2b: solid red/blue active-line markers & corner grab handles first,
            // followed by bright yellow `#FFE63B` dashed karaoke syllable boundaries (so
            // trailing yellow boundary at `line_end_ms` stays visible over Blue end marker),
            // and finally the play cursor on top.
            let start_on_kf = state.cached_start_on_kf || state.start_snapped_keyframe_ms.is_some();
            let end_on_kf = state.cached_end_on_kf || state.end_snapped_keyframe_ms.is_some();
            let edge_w = (2.0 / ppp.max(0.5)).max(1.5);
            let snap_kf_w = (2.5 / ppp.max(0.5)).max(2.0);
            let snap_kf_col = rgba(palette.audio_keyframe);
            for m in &state.frame_layout.markers {
                if !matches!(
                    m.role,
                    ColorRole::SelectionStartMarker | ColorRole::SelectionEndMarker
                ) {
                    continue;
                }
                let sx = snap_px(rect_left + m.x, ppp);
                let (w, col) = match m.role {
                    ColorRole::SelectionStartMarker => (
                        if start_on_kf { snap_kf_w } else { edge_w },
                        if start_on_kf {
                            snap_kf_col
                        } else {
                            role_color(m.role, palette)
                        },
                    ),
                    _ => (
                        if end_on_kf { snap_kf_w } else { edge_w },
                        if end_on_kf {
                            snap_kf_col
                        } else {
                            role_color(m.role, palette)
                        },
                    ),
                };
                state.shapes_buf.push(Shape::line_segment(
                    [Pos2::new(sx, rect_top), Pos2::new(sx, rect_bottom)],
                    Stroke::new(w, col),
                ));
                if m.role == ColorRole::SelectionStartMarker {
                    state.shapes_buf.push(Shape::rect_filled(
                        Rect::from_min_size(Pos2::new(sx, rect_top), Vec2::new(4.0, 4.0)),
                        0.0,
                        col,
                    ));
                    state.shapes_buf.push(Shape::rect_filled(
                        Rect::from_min_size(Pos2::new(sx, rect_bottom - 4.0), Vec2::new(4.0, 4.0)),
                        0.0,
                        col,
                    ));
                } else if m.role == ColorRole::SelectionEndMarker {
                    state.shapes_buf.push(Shape::rect_filled(
                        Rect::from_min_size(Pos2::new(sx - 4.0, rect_top), Vec2::new(4.0, 4.0)),
                        0.0,
                        col,
                    ));
                    state.shapes_buf.push(Shape::rect_filled(
                        Rect::from_min_size(
                            Pos2::new(sx - 4.0, rect_bottom - 4.0),
                            Vec2::new(4.0, 4.0),
                        ),
                        0.0,
                        col,
                    ));
                }
            }

            if state.karaoke_mode {
                let kara_col = karaoke_stroke_color(palette, state.spectrum_mode);
                let kara_w = (1.75 / ppp.max(0.5)).max(1.5);
                let kara_stroke = Stroke::new(kara_w, kara_col);
                for m in &state.frame_layout.markers {
                    if m.role != ColorRole::KaraokeBoundary {
                        continue;
                    }
                    let sx = snap_px(rect_left + m.x, ppp);
                    push_dashed_vertical_line(
                        &mut state.shapes_buf,
                        sx,
                        rect_top,
                        rect_bottom,
                        kara_stroke,
                    );
                }
            }

            for m in &state.frame_layout.markers {
                if m.role != ColorRole::PlayCursor {
                    continue;
                }
                let sx = snap_px(rect_left + m.x, ppp);
                state.shapes_buf.push(Shape::line_segment(
                    [Pos2::new(sx, rect_top), Pos2::new(sx, rect_bottom)],
                    Stroke::new(thin_w, role_color(m.role, palette)),
                ));
            }

            // Pass 4: Second Subtitle dashed markers + top-strip grab handles (hidden in karaoke mode).
            let karaoke_active = state.karaoke_mode || karaoke.is_some();
            if karaoke_active {
                state.second_sub_drag = None;
            }
            let second_sub_overlay = build_second_sub_overlay(
                &state.viewport,
                state
                    .second_sub_range_ms
                    .map(|(start_ms, end_ms)| TimeRangeMs { start_ms, end_ms }),
                karaoke_active,
            );
            if let Some(ref ov) = second_sub_overlay {
                push_second_sub_overlay(&mut state.shapes_buf, rect, ov, ppp, palette);
            }
            if !state.shapes_buf.is_empty() {
                painter.extend(state.shapes_buf.drain(..));
            }

            // Pass 5: Crisp centered bold white syllable labels near top of each visible syllable span.
            state.karaoke_canvas_label_rects.clear();
            if state.karaoke_mode
                && let Some(k) = karaoke.as_deref()
            {
                let syl_count = k.syllable_count();
                let label_col = brighten_color(rgba(palette.audio_play_cursor), 18);
                let shadow_col = with_alpha(rgba(palette.audio_bg), 210);
                if state.kara_canvas_galley_key != (label_col, generation) {
                    state.kara_canvas_syl_galleys.clear();
                    state.kara_canvas_galley_key = (label_col, generation);
                }
                state.kara_canvas_syl_galleys.truncate(syl_count);
                let label_font = FontId::proportional(11.5);
                let label_y = snap_px(rect_top + 4.0, ppp);
                for idx in 0..syl_count {
                    let Some(syl) = k.syllable(idx) else {
                        continue;
                    };
                    let galley = if let Some((cached_txt, cached_g)) =
                        state.kara_canvas_syl_galleys.get(idx)
                        && cached_txt == syl.text
                    {
                        Arc::clone(cached_g)
                    } else {
                        let g = ui.ctx().fonts_mut(|f| {
                            f.layout_no_wrap(
                                syl.text.to_owned(),
                                label_font.clone(),
                                Color32::PLACEHOLDER,
                            )
                        });
                        if let Some((slot_txt, slot_g)) = state.kara_canvas_syl_galleys.get_mut(idx)
                        {
                            slot_txt.clear();
                            slot_txt.push_str(syl.text);
                            *slot_g = Arc::clone(&g);
                        } else {
                            state
                                .kara_canvas_syl_galleys
                                .push((syl.text.to_owned(), Arc::clone(&g)));
                        }
                        g
                    };
                    if syl.text.trim().is_empty() {
                        continue;
                    }
                    let sx0 = rect_left + state.viewport.ms_to_x(syl.start_ms);
                    let sx1 = rect_left + state.viewport.ms_to_x(syl.end_ms);
                    let vis_x0 = sx0.max(rect_left);
                    let vis_x1 = sx1.min(rect.right());
                    if vis_x1 - vis_x0 < 4.0 {
                        continue;
                    }
                    let clip = Rect::from_min_max(
                        Pos2::new(vis_x0 + 1.0, rect_top + 1.0),
                        Pos2::new(
                            (vis_x1 - 1.0).max(vis_x0 + 1.0),
                            (rect_top + galley.size().y + 10.0).min(rect_bottom),
                        ),
                    );
                    if clip.width() < 2.0 {
                        continue;
                    }
                    let text_x = snap_px(f32::midpoint(sx0, sx1) - galley.size().x * 0.5, ppp);
                    state.karaoke_canvas_label_rects.push((idx, clip));
                    let clipped_painter = painter.with_clip_rect(clip);
                    clipped_painter.galley(
                        Pos2::new(text_x + 1.0, label_y + 1.0),
                        Arc::clone(&galley),
                        shadow_col,
                    );
                    clipped_painter.galley(
                        Pos2::new(text_x, label_y),
                        Arc::clone(&galley),
                        label_col,
                    );
                    clipped_painter.galley(Pos2::new(text_x + 0.5, label_y), galley, label_col);
                }
            }

            // This is a raw key read, not a widget event filtered by the modal.
            let can_escape = ui.is_enabled()
                && (state.dragging.is_some()
                    || state.karaoke_dragging_boundary.is_some()
                    || state.second_sub_drag.is_some()
                    || timing
                        .as_deref()
                        .is_some_and(DialogueTimingController::is_dirty));
            let interact_pos = resp.interact_pointer_pos();
            let (esc_pressed, shift_held, ctrl_held, alt_held) =
                if can_escape || interact_pos.is_some() {
                    let wants_kb =
                        can_escape && ui.ctx().egui_wants_keyboard_input() && !resp.has_focus();
                    ui.input(|i| {
                        let mut sh = i.modifiers.shift;
                        let mut ct = i.modifiers.ctrl;
                        let mut al = i.modifiers.alt;
                        for ev in &i.events {
                            if let egui::Event::PointerButton {
                                button: egui::PointerButton::Primary,
                                modifiers,
                                ..
                            } = ev
                            {
                                sh |= modifiers.shift;
                                ct |= modifiers.ctrl;
                                al |= modifiers.alt;
                            }
                        }
                        (
                            can_escape && !wants_kb && i.key_pressed(egui::Key::Escape),
                            sh,
                            ct,
                            al,
                        )
                    })
                } else {
                    (false, false, false, false)
                };
            if esc_pressed {
                state.drag_pointer_down_seen = false;
                let press_origin_id = resp.id.with("primary_press_origin");
                let grab_off_id = resp.id.with("marker_grab_off_px");
                ui.data_mut(|d| {
                    d.remove_temp::<Pos2>(press_origin_id);
                    d.insert_temp(grab_off_id, 0.0_f32);
                });
                if state.second_sub_drag.take().is_some() && state.dragging.is_none() {
                    if let Some(orig) = state.second_sub_drag_orig.take() {
                        state.second_sub_range_ms = Some(orig);
                    }
                    state.active_snap_hint = None;
                } else if state.karaoke_dragging_boundary.take().is_some() {
                    if let Some(k) = karaoke.as_deref_mut() {
                        k.end_drag_boundary();
                        if let Some(snap) = state.karaoke_drag_snapshot.take() {
                            *k = snap;
                        } else {
                            action = Some(AudioPanelAction::KaraokeCancel);
                        }
                    } else {
                        state.karaoke_drag_snapshot = None;
                        action = Some(AudioPanelAction::KaraokeCancel);
                    }
                    state.active_snap_hint = None;
                } else {
                    if let Some(tc) = timing.as_deref_mut() {
                        tc.revert();
                        state.active_selection = tc.selection_ms();
                    }
                    state.dragging = None;
                    state.active_snap_hint = None;
                    state.start_snapped_keyframe_ms = None;
                    state.end_snapped_keyframe_ms = None;
                    action = Some(AudioPanelAction::Revert);
                }
            } else {
                let press_origin_id = resp.id.with("primary_press_origin");
                let grab_off_id = resp.id.with("marker_grab_off_px");
                if let Some(pos) = interact_pos {
                    let threshold_ms =
                        threshold_ms_from_px(state.snap_distance_px, state.viewport.ms_per_px);
                    let local_x = pos.x - rect.left();
                    let local_y = pos.y - rect.top();
                    let raw_ms = state.viewport.x_to_ms(local_x).max(0);
                    let was_dragging = state.dragging.is_some()
                        || state.karaoke_dragging_boundary.is_some()
                        || state.second_sub_drag.is_some();
                    let any_drag_event =
                        resp.drag_started() || resp.dragged() || resp.drag_stopped();
                    let stored_origin = ui.data(|d| d.get_temp::<Pos2>(press_origin_id));
                    let (
                        press_origin,
                        primary_pressed,
                        primary_down,
                        primary_released,
                        viewport_focused,
                    ) = ui.input(|i| {
                        (
                            i.pointer.press_origin(),
                            i.pointer.primary_pressed(),
                            i.pointer.primary_down(),
                            i.pointer.primary_released(),
                            i.focused,
                        )
                    });
                    let active_press_origin = if primary_pressed && !was_dragging {
                        let cand = press_origin.unwrap_or(pos);
                        if rect.contains(cand) {
                            if !primary_released {
                                ui.data_mut(|d| d.insert_temp(press_origin_id, cand));
                            }
                            Some(cand)
                        } else {
                            stored_origin
                        }
                    } else {
                        stored_origin
                    };
                    let has_primary_press = active_press_origin.is_some();
                    let origin = press_origin.or(active_press_origin).unwrap_or(pos);
                    let origin_x = origin.x - rect.left();
                    let origin_y = origin.y - rect.top();
                    let origin_ms = state.viewport.x_to_ms(origin_x).max(0);
                    let classify_press_hit = |layout: &AudioFrameLayout,
                                              vp: &AudioViewport,
                                              sel: TimeRangeMs,
                                              k_bounds: &[i64],
                                              px: f32,
                                              py: f32|
                     -> HitTarget {
                        let hit = layout.hit_test(px, py, 6.0, vp, sel, k_bounds);
                        if let HitTarget::SyllableBoundary(mut idx) = hit {
                            // At a coincident press, the first movement disambiguates
                            // which side of the zero-duration syllable to pull apart.
                            let bx = vp.ms_to_x(k_bounds[idx]);
                            if local_x < px {
                                while idx > 1 && (vp.ms_to_x(k_bounds[idx - 1]) - bx).abs() <= 0.5 {
                                    idx -= 1;
                                }
                            } else if local_x > px {
                                while idx + 1 < k_bounds.len()
                                    && (vp.ms_to_x(k_bounds[idx + 1]) - bx).abs() <= 0.5
                                {
                                    idx += 1;
                                }
                            }
                            return HitTarget::SyllableBoundary(idx);
                        }
                        if hit == HitTarget::StartMarker
                            && sel.start_ms == sel.end_ms
                            && px > vp.ms_to_x(sel.end_ms)
                        {
                            HitTarget::EndMarker
                        } else {
                            hit
                        }
                    };

                    // Start marker/boundary drags at >= 0.5 logical px horizontal travel so sub-6px
                    // drags (below egui's 6.0 px drag threshold) still move/snap cleanly while
                    // stationary plain clicks within 6 px remain no-ops.
                    let mut started_sub6_drag = false;
                    if !was_dragging
                        && !resp.drag_started()
                        && !ctrl_held
                        && (primary_down || primary_released)
                        && let Some(prim_orig) = active_press_origin
                    {
                        let prim_x = prim_orig.x - rect.left();
                        let prim_y = prim_orig.y - rect.top();
                        if (local_x - prim_x).abs() >= 0.5
                            && hit_test_second_sub_handles(
                                prim_x,
                                prim_y,
                                second_sub_overlay.as_ref(),
                                karaoke_active,
                            )
                            .is_none()
                        {
                            let drag_k_bounds = if state.karaoke_mode {
                                karaoke
                                    .as_deref()
                                    .map_or(&[][..], KaraokeTimingController::boundaries_ms)
                            } else {
                                &[]
                            };
                            let hit = classify_press_hit(
                                &state.frame_layout,
                                &state.viewport,
                                state.active_selection,
                                drag_k_bounds,
                                prim_x,
                                prim_y,
                            );
                            started_sub6_drag = start_marker_or_boundary_drag(
                                ui,
                                state,
                                timing.as_deref_mut(),
                                karaoke.as_deref_mut(),
                                grab_off_id,
                                prim_x,
                                hit,
                            );
                        }
                    }

                    let allow_plain_click = !was_dragging && !any_drag_event && !started_sub6_drag;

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
                    } else if allow_plain_click && resp.clicked_by(egui::PointerButton::Primary) {
                        let mut handled_kara = hit_test_second_sub_handles(
                            local_x,
                            local_y,
                            second_sub_overlay.as_ref(),
                            karaoke_active,
                        )
                        .is_some();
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
                                        if let Some(split_off) =
                                            k.snap_split_char_offset(idx, chars / 2)
                                            && k.split_at(idx, split_off).is_ok()
                                            && state.auto_commit
                                        {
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
                            let click_k_bounds = if state.karaoke_mode {
                                karaoke
                                    .as_deref()
                                    .map_or(&[][..], KaraokeTimingController::boundaries_ms)
                            } else {
                                &[]
                            };
                            let press_target = classify_press_hit(
                                &state.frame_layout,
                                &state.viewport,
                                state.active_selection,
                                click_k_bounds,
                                origin_x,
                                origin_y,
                            );
                            if !matches!(
                                press_target,
                                HitTarget::StartMarker
                                    | HitTarget::EndMarker
                                    | HitTarget::SyllableBoundary(_)
                            ) {
                                let (hint, crossed) = if let (Some(tc), Some(si)) =
                                    (timing.as_deref_mut(), snap_index)
                                {
                                    let snap = si.snap_excluding(
                                        raw_ms,
                                        threshold_ms,
                                        tc.video_marker().map(|v| v.frame_start_ms),
                                        &tc.config,
                                        shift_held,
                                        Some(tc.active_line_index()),
                                    );
                                    let prev_end = tc.selection_ms().end_ms;
                                    let crossed = snap.snapped_ms > prev_end;
                                    let (next_start, next_end) = if crossed {
                                        (prev_end, snap.snapped_ms)
                                    } else {
                                        (snap.snapped_ms, prev_end)
                                    };
                                    tc.set_uncommitted_selection(next_start, next_end);
                                    state.active_selection = tc.selection_ms();
                                    (snap_hint_from_result(snap), crossed)
                                } else {
                                    let clamped_raw = clamp_audio_ms(state, raw_ms);
                                    let (ms, mut applied_hint) =
                                        apply_snap(clamped_raw, shift_held, state, markers);
                                    let ms = clamp_audio_ms(state, ms);
                                    if applied_hint.is_some_and(|h| h.time_ms != ms) {
                                        applied_hint = None;
                                    }
                                    let prev_end = state.active_selection.end_ms;
                                    let crossed = ms > prev_end;
                                    if crossed {
                                        state.active_selection.start_ms = prev_end;
                                        state.active_selection.end_ms = ms;
                                    } else {
                                        state.active_selection.start_ms = ms;
                                    }
                                    if let Some(tc) = timing.as_deref_mut() {
                                        tc.set_uncommitted_selection(
                                            state.active_selection.start_ms,
                                            state.active_selection.end_ms,
                                        );
                                    }
                                    (applied_hint, crossed)
                                };
                                update_plain_click_kf_indicators(state, true, crossed, hint);
                                state.active_snap_hint = hint;
                                action = Some(AudioPanelAction::SelectionChanged(
                                    state.active_selection,
                                ));
                            }
                        }
                    } else if allow_plain_click && resp.clicked_by(egui::PointerButton::Secondary) {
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
                                        if k.join_range(idx, idx + 1).is_ok() && state.auto_commit {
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
                            let click_k_bounds = if state.karaoke_mode {
                                karaoke
                                    .as_deref()
                                    .map_or(&[][..], KaraokeTimingController::boundaries_ms)
                            } else {
                                &[]
                            };
                            let press_target = classify_press_hit(
                                &state.frame_layout,
                                &state.viewport,
                                state.active_selection,
                                click_k_bounds,
                                origin_x,
                                origin_y,
                            );
                            if !matches!(
                                press_target,
                                HitTarget::StartMarker
                                    | HitTarget::EndMarker
                                    | HitTarget::SyllableBoundary(_)
                            ) {
                                let (hint, crossed) = if let (Some(tc), Some(si)) =
                                    (timing.as_deref_mut(), snap_index)
                                {
                                    let snap = si.snap_excluding_end(
                                        raw_ms,
                                        threshold_ms,
                                        tc.video_marker().map(|v| v.frame_end_ms),
                                        &tc.config,
                                        shift_held,
                                        Some(tc.active_line_index()),
                                    );
                                    let prev_start = tc.selection_ms().start_ms;
                                    let crossed = snap.snapped_ms < prev_start;
                                    let (next_start, next_end) = if crossed {
                                        (snap.snapped_ms, prev_start)
                                    } else {
                                        (prev_start, snap.snapped_ms)
                                    };
                                    tc.set_uncommitted_selection(next_start, next_end);
                                    state.active_selection = tc.selection_ms();
                                    (snap_hint_from_result(snap), crossed)
                                } else {
                                    let clamped_raw = clamp_audio_ms(state, raw_ms);
                                    let (ms, mut applied_hint) =
                                        apply_snap(clamped_raw, shift_held, state, markers);
                                    let ms = clamp_audio_ms(state, ms);
                                    if applied_hint.is_some_and(|h| h.time_ms != ms) {
                                        applied_hint = None;
                                    }
                                    let prev_start = state.active_selection.start_ms;
                                    let crossed = ms < prev_start;
                                    if crossed {
                                        state.active_selection.start_ms = ms;
                                        state.active_selection.end_ms = prev_start;
                                    } else {
                                        state.active_selection.end_ms = ms;
                                    }
                                    if let Some(tc) = timing.as_deref_mut() {
                                        tc.set_uncommitted_selection(
                                            state.active_selection.start_ms,
                                            state.active_selection.end_ms,
                                        );
                                    }
                                    (applied_hint, crossed)
                                };
                                update_plain_click_kf_indicators(state, false, crossed, hint);
                                state.active_snap_hint = hint;
                                action = Some(AudioPanelAction::SelectionChanged(
                                    state.active_selection,
                                ));
                            }
                        }
                    }

                    if !was_dragging
                        && !started_sub6_drag
                        && resp.drag_started_by(egui::PointerButton::Secondary)
                        && !state.karaoke_mode
                    {
                        ui.data_mut(|d| d.insert_temp(grab_off_id, 0.0_f32));
                        state.dragging = Some(DragTarget::End);
                        let hint = if let (Some(tc), Some(si)) = (timing.as_deref_mut(), snap_index)
                        {
                            tc.begin_drag(DragTarget::End);
                            let snap = tc.update_drag(raw_ms, threshold_ms, shift_held, si);
                            state.active_selection = tc.selection_ms();
                            snap_hint_from_result(snap)
                        } else {
                            let clamped_raw = clamp_audio_ms(state, raw_ms);
                            let (ms, mut applied_hint) =
                                apply_snap(clamped_raw, shift_held, state, markers);
                            let ms = clamp_audio_ms(state, ms);
                            if applied_hint.is_some_and(|h| h.time_ms != ms) {
                                applied_hint = None;
                            }
                            state.active_selection.end_ms = ms.max(state.active_selection.start_ms);
                            if let Some(tc) = timing.as_deref_mut() {
                                tc.set_uncommitted_selection(
                                    state.active_selection.start_ms,
                                    state.active_selection.end_ms,
                                );
                                tc.begin_drag(DragTarget::End);
                            }
                            applied_hint
                        };
                        state.end_snapped_keyframe_ms =
                            hint.filter(|h| h.is_keyframe).map(|h| h.time_ms);
                        state.active_snap_hint = hint;
                        action = Some(AudioPanelAction::SelectionChanged(state.active_selection));
                    } else if !was_dragging
                        && !started_sub6_drag
                        && resp.drag_started_by(egui::PointerButton::Primary)
                    {
                        if let Some(hit) = hit_test_second_sub_handles(
                            origin_x,
                            origin_y,
                            second_sub_overlay.as_ref(),
                            karaoke_active,
                        ) {
                            state.second_sub_drag = Some(hit == HitTarget::SecondSubEndHandle);
                            state.second_sub_drag_orig = state.second_sub_range_ms;
                        } else if ctrl_held {
                            ui.data_mut(|d| d.insert_temp(grab_off_id, 0.0_f32));
                            let target = DragTarget::Both {
                                anchor_offset_ms: origin_ms - state.active_selection.start_ms,
                            };
                            state.dragging = Some(target);
                            if let Some(tc) = timing.as_deref_mut() {
                                tc.begin_drag(target);
                            }
                        } else {
                            let drag_k_bounds = if state.karaoke_mode {
                                karaoke
                                    .as_deref()
                                    .map_or(&[][..], KaraokeTimingController::boundaries_ms)
                            } else {
                                &[]
                            };
                            let hit = classify_press_hit(
                                &state.frame_layout,
                                &state.viewport,
                                state.active_selection,
                                drag_k_bounds,
                                origin_x,
                                origin_y,
                            );
                            if !start_marker_or_boundary_drag(
                                ui,
                                state,
                                timing.as_deref_mut(),
                                karaoke.as_deref_mut(),
                                grab_off_id,
                                origin_x,
                                hit,
                            ) {
                                match hit {
                                    HitTarget::SelectionBody => {
                                        ui.data_mut(|d| d.insert_temp(grab_off_id, 0.0_f32));
                                        let target = DragTarget::Both {
                                            anchor_offset_ms: origin_ms
                                                - state.active_selection.start_ms,
                                        };
                                        state.dragging = Some(target);
                                        if let Some(tc) = timing.as_deref_mut() {
                                            tc.begin_drag(target);
                                        }
                                    }
                                    HitTarget::SyllableLabel(_) | HitTarget::Timeline => {
                                        ui.data_mut(|d| d.insert_temp(grab_off_id, 0.0_f32));
                                        let move_end = state.left_drag_moves_end;
                                        let mut drag_target = if move_end {
                                            DragTarget::End
                                        } else {
                                            DragTarget::Start
                                        };
                                        let (snap_hint, crossed) = if let (Some(tc), Some(si)) =
                                            (timing.as_deref_mut(), snap_index)
                                        {
                                            let snap = si.snap_excluding(
                                                origin_ms,
                                                threshold_ms,
                                                tc.video_marker().map(|v| v.frame_start_ms),
                                                &tc.config,
                                                shift_held,
                                                Some(tc.active_line_index()),
                                            );
                                            let prev_end = tc.selection_ms().end_ms;
                                            let crossed = snap.snapped_ms > prev_end;
                                            if move_end {
                                                let next_end = prev_end.max(snap.snapped_ms);
                                                tc.set_uncommitted_selection(
                                                    snap.snapped_ms,
                                                    next_end,
                                                );
                                                tc.begin_drag(DragTarget::End);
                                            } else if crossed {
                                                tc.set_uncommitted_selection(
                                                    prev_end,
                                                    snap.snapped_ms,
                                                );
                                                tc.begin_drag(DragTarget::End);
                                                drag_target = DragTarget::End;
                                            } else {
                                                tc.set_uncommitted_selection(
                                                    snap.snapped_ms,
                                                    prev_end,
                                                );
                                                tc.begin_drag(DragTarget::Start);
                                            }
                                            state.active_selection = tc.selection_ms();
                                            (snap_hint_from_result(snap), crossed)
                                        } else {
                                            let clamped_origin = clamp_audio_ms(state, origin_ms);
                                            let (ms, mut applied_hint) = apply_snap(
                                                clamped_origin,
                                                shift_held,
                                                state,
                                                markers,
                                            );
                                            let ms = clamp_audio_ms(state, ms);
                                            if applied_hint.is_some_and(|h| h.time_ms != ms) {
                                                applied_hint = None;
                                            }
                                            let prev_end = state.active_selection.end_ms;
                                            let crossed = ms > prev_end;
                                            if move_end {
                                                state.active_selection.start_ms = ms;
                                                if state.active_selection.end_ms < ms {
                                                    state.active_selection.end_ms = ms;
                                                }
                                            } else if crossed {
                                                state.active_selection.start_ms = prev_end;
                                                state.active_selection.end_ms = ms;
                                                drag_target = DragTarget::End;
                                            } else {
                                                state.active_selection.start_ms = ms;
                                            }
                                            if let Some(tc) = timing.as_deref_mut() {
                                                tc.set_uncommitted_selection(
                                                    state.active_selection.start_ms,
                                                    state.active_selection.end_ms,
                                                );
                                                tc.begin_drag(drag_target);
                                            }
                                            (applied_hint, crossed)
                                        };
                                        state.dragging = Some(drag_target);
                                        state.active_snap_hint = snap_hint;
                                        if drag_target == DragTarget::Start || !crossed {
                                            state.start_snapped_keyframe_ms = snap_hint
                                                .filter(|h| h.is_keyframe)
                                                .map(|h| h.time_ms);
                                            if crossed {
                                                state.end_snapped_keyframe_ms = None;
                                            }
                                        } else {
                                            state.end_snapped_keyframe_ms = snap_hint
                                                .filter(|h| h.is_keyframe)
                                                .map(|h| h.time_ms);
                                        }
                                        action = Some(AudioPanelAction::SelectionChanged(
                                            state.active_selection,
                                        ));
                                    }
                                    HitTarget::SyllableBoundary(_)
                                    | HitTarget::StartMarker
                                    | HitTarget::EndMarker
                                    | HitTarget::SecondSubStartHandle
                                    | HitTarget::SecondSubEndHandle => {}
                                }
                            }
                        }
                    }

                    let drag_active_now = state.dragging.is_some()
                        || state.karaoke_dragging_boundary.is_some()
                        || state.second_sub_drag.is_some();
                    if drag_active_now && (primary_down || resp.dragged() || resp.drag_started()) {
                        state.drag_pointer_down_seen = true;
                    } else if !drag_active_now {
                        state.drag_pointer_down_seen = false;
                    }
                    let sub_drag_updating =
                        drag_active_now && has_primary_press && (primary_down || primary_released);
                    if (resp.dragged()
                        || (resp.drag_stopped() && drag_active_now)
                        || sub_drag_updating)
                        && let Some(act) = update_active_audio_drag(
                            ui,
                            state,
                            markers,
                            snap_index,
                            timing.as_deref_mut(),
                            karaoke.as_deref_mut(),
                            AudioDragSample {
                                grab_off_id,
                                local_x,
                                raw_ms,
                                threshold_ms,
                                shift_held,
                                alt_held,
                            },
                        )
                    {
                        action = Some(act);
                    }

                    let lost_drag_capture = drag_active_now
                        && state.drag_pointer_down_seen
                        && ((!primary_down && !resp.dragged()) || !viewport_focused);
                    if resp.drag_stopped()
                        || (drag_active_now && has_primary_press && primary_released)
                        || lost_drag_capture
                    {
                        ui.data_mut(|d| {
                            d.insert_temp(grab_off_id, 0.0_f32);
                            d.remove_temp::<Pos2>(press_origin_id);
                        });
                        if let Some(act) = finalize_audio_drag(
                            state,
                            timing.as_deref_mut(),
                            karaoke.as_deref_mut(),
                        ) {
                            action = Some(act);
                        }
                    } else if !primary_down && has_primary_press {
                        ui.data_mut(|d| d.remove_temp::<Pos2>(press_origin_id));
                    }
                } else {
                    let has_primary_press =
                        ui.data(|d| d.get_temp::<Pos2>(press_origin_id)).is_some();
                    let drag_active_now = state.dragging.is_some()
                        || state.karaoke_dragging_boundary.is_some()
                        || state.second_sub_drag.is_some();
                    let (
                        primary_down,
                        primary_released,
                        viewport_focused,
                        latest_pos,
                        release_shift,
                        release_alt,
                    ) = if has_primary_press || drag_active_now {
                        ui.input(|i| {
                            (
                                i.pointer.primary_down(),
                                i.pointer.primary_released(),
                                i.focused,
                                i.pointer.latest_pos(),
                                i.modifiers.shift,
                                i.modifiers.alt,
                            )
                        })
                    } else {
                        (false, false, true, None, false, false)
                    };
                    if drag_active_now && (primary_down || resp.dragged()) {
                        state.drag_pointer_down_seen = true;
                    } else if !drag_active_now {
                        state.drag_pointer_down_seen = false;
                    }
                    let sub6_released = drag_active_now && has_primary_press && primary_released;
                    if sub6_released && let Some(pos) = latest_pos {
                        let local_x = pos.x - rect.left();
                        let raw_ms = state.viewport.x_to_ms(local_x).max(0);
                        let threshold_ms =
                            threshold_ms_from_px(state.snap_distance_px, state.viewport.ms_per_px);
                        if let Some(act) = update_active_audio_drag(
                            ui,
                            state,
                            markers,
                            snap_index,
                            timing.as_deref_mut(),
                            karaoke.as_deref_mut(),
                            AudioDragSample {
                                grab_off_id,
                                local_x,
                                raw_ms,
                                threshold_ms,
                                shift_held: shift_held || release_shift,
                                alt_held: alt_held || release_alt,
                            },
                        ) {
                            action = Some(act);
                        }
                    }
                    let lost_drag_capture = drag_active_now
                        && state.drag_pointer_down_seen
                        && ((!primary_down && !resp.dragged()) || !viewport_focused);
                    if resp.drag_stopped() || sub6_released || lost_drag_capture {
                        ui.data_mut(|d| {
                            d.insert_temp(grab_off_id, 0.0_f32);
                            d.remove_temp::<Pos2>(press_origin_id);
                        });
                        if let Some(act) =
                            finalize_audio_drag(state, timing, karaoke.as_deref_mut())
                        {
                            action = Some(act);
                        }
                    } else {
                        if !primary_down && has_primary_press {
                            ui.data_mut(|d| d.remove_temp::<Pos2>(press_origin_id));
                        }
                        if state.dragging.is_none()
                            && state.karaoke_dragging_boundary.is_none()
                            && state.second_sub_drag.is_none()
                        {
                            state.active_snap_hint = None;
                        }
                    }
                }
            }

            canvas_resp_id = Some(resp.id);
            canvas_hovered = resp.hovered();
            canvas_clicked = resp.clicked();
            if canvas_clicked {
                resp.request_focus();
            }
            canvas_has_focus = resp.has_focus() || canvas_clicked;

            // Magnetic snap accent glow + "KF #<idx>" pill ONLY while actively dragging.
            let mut snap_pill_rect: Option<Rect> = None;
            if (state.dragging.is_some() || state.karaoke_dragging_boundary.is_some())
                && let Some(hint) = state.active_snap_hint
            {
                let hx = snap_px(rect.left() + state.viewport.ms_to_x(hint.time_ms), ppp);
                if hx >= rect.left() && hx <= rect.right() {
                    let badge_bg_rgba = if hint.is_keyframe {
                        palette.audio_keyframe
                    } else {
                        palette.audio_line_boundary
                    };
                    let badge_bg = rgba(badge_bg_rgba);
                    let outer_halo = with_alpha(badge_bg, 45);
                    let inner_halo = with_alpha(badge_bg, 120);
                    let line_backing = with_alpha(rgba(palette.audio_bg), 220);
                    let badge_text_col = snap_badge_text_color(badge_bg_rgba, palette);
                    if state.snap_badge_galley_key != (badge_text_col, generation) {
                        state.snap_badge_galleys = [None, None];
                        state.snap_badge_galley_key = (badge_text_col, generation);
                    }
                    let galley = if hint.is_keyframe {
                        let kf_idx = markers.keyframe_index_for_ms(hint.time_ms);
                        let key = (kf_idx, true, badge_text_col, generation);
                        if state.snap_kf_key == Some(key)
                            && let Some(ref existing) = state.snap_kf_galley
                        {
                            Arc::clone(existing)
                        } else {
                            state.snap_kf_buf.clear();
                            if let Some(idx) = kf_idx {
                                let _ = write!(state.snap_kf_buf, "KF #{idx}");
                            } else {
                                state.snap_kf_buf.push_str("KF");
                            }
                            state.last_snap_badge_text.clone_from(&state.snap_kf_buf);
                            let built = ui.fonts_mut(|f| {
                                f.layout_no_wrap(
                                    state.snap_kf_buf.clone(),
                                    FontId::proportional(9.0),
                                    badge_text_col,
                                )
                            });
                            state.snap_kf_key = Some(key);
                            state.snap_kf_galley = Some(Arc::clone(&built));
                            built
                        }
                    } else if let Some(ref existing) = state.snap_badge_galleys[0] {
                        Arc::clone(existing)
                    } else {
                        state.last_snap_badge_text.clear();
                        state.last_snap_badge_text.push_str("LN");
                        let built = ui.fonts_mut(|f| {
                            f.layout_no_wrap(
                                "LN".to_owned(),
                                FontId::proportional(8.5),
                                badge_text_col,
                            )
                        });
                        state.snap_badge_galleys[0] = Some(Arc::clone(&built));
                        built
                    };
                    let pill_w = (galley.size().x + 10.0).max(22.0);
                    let pill_h = 14.0;
                    let pill_x =
                        (hx + 4.0).min((rect.right() - pill_w - 2.0).max(rect.left() + 2.0));
                    let badge_rect = Rect::from_min_size(
                        Pos2::new(pill_x, rect.top() + 3.0),
                        Vec2::new(pill_w, pill_h),
                    );
                    snap_pill_rect = Some(badge_rect);
                    let gpos = Align2::CENTER_CENTER
                        .anchor_size(badge_rect.center(), galley.size())
                        .min;
                    painter.extend([
                        Shape::rect_filled(
                            Rect::from_center_size(
                                Pos2::new(hx, rect.center().y),
                                Vec2::new(11.0, rect.height()),
                            ),
                            0.0,
                            outer_halo,
                        ),
                        Shape::rect_filled(
                            Rect::from_center_size(
                                Pos2::new(hx, rect.center().y),
                                Vec2::new(5.0, rect.height()),
                            ),
                            0.0,
                            inner_halo,
                        ),
                        Shape::line_segment(
                            [Pos2::new(hx, rect.top()), Pos2::new(hx, rect.bottom())],
                            Stroke::new(3.5 * (1.0 / ppp.max(0.5)), line_backing),
                        ),
                        Shape::line_segment(
                            [Pos2::new(hx, rect.top()), Pos2::new(hx, rect.bottom())],
                            Stroke::new(2.0 * (1.0 / ppp.max(0.5)), badge_bg),
                        ),
                        Shape::rect_stroke(
                            badge_rect,
                            pill_h * 0.5,
                            Stroke::new(1.0, line_backing),
                            egui::StrokeKind::Outside,
                        ),
                        Shape::rect_filled(badge_rect, pill_h * 0.5, badge_bg),
                        Shape::galley(gpos, galley, badge_text_col),
                    ]);
                }
            }

            // Aegisub-style hover vertical white hairline + `H:MM:SS.CC` readout (keep default arrow cursor,
            // zero per-frame heap allocations or HarfRust calls via cached 12-glyph galleys).
            if let Some(hover_pos) = resp.hover_pos()
                && rect.contains(hover_pos)
            {
                let dkey = (ppp.to_bits(), generation);
                if state.hover_digit_key != dkey || state.hover_digit_galleys[0].is_none() {
                    let font = FontId::proportional(11.5);
                    ui.fonts_mut(|f| {
                        for (idx, ch) in (b'0'..=b'9').chain(*b":.").enumerate() {
                            let mut s = String::with_capacity(1);
                            s.push(char::from(ch));
                            let g = f.layout_no_wrap(s, font.clone(), Color32::PLACEHOLDER);
                            let adv = g.size().x;
                            state.hover_digit_galleys[idx] = Some((g, adv));
                        }
                    });
                    state.hover_digit_key = dkey;
                }
                let line_x = snap_px(hover_pos.x, ppp);
                let hx_local = (line_x - rect.left()).clamp(0.0, rect.width().max(1.0));
                let hover_ms = state.viewport.x_to_ms(hx_local).max(0);
                let total_cs = (hover_ms + 5) / 10;
                let cs = total_cs % 100;
                let secs_all = total_cs / 100;
                let sec_part = secs_all % 60;
                let mins_all = secs_all / 60;
                let min_part = mins_all % 60;
                let hrs = mins_all / 60;
                state.hover_time_buf.clear();
                let _ = write!(
                    state.hover_time_buf,
                    "{hrs}:{min_part:02}:{sec_part:02}.{cs:02}"
                );
                let mut lbl_w = 0.0_f32;
                let mut lbl_h = 0.0_f32;
                for &b in state.hover_time_buf.as_bytes() {
                    let idx = match b {
                        b'0'..=b'9' => usize::from(b - b'0'),
                        b':' => 10,
                        _ => 11,
                    };
                    if let Some((ref g, adv)) = state.hover_digit_galleys[idx] {
                        lbl_w += adv;
                        lbl_h = lbl_h.max(g.size().y);
                    }
                }
                let cursor_col = rgba(palette.audio_play_cursor);
                let line_stroke = Stroke::new(1.0 / ppp.max(0.5), cursor_col);
                let (tx, ty) =
                    resolve_hover_time_origin(rect, line_x, lbl_w, lbl_h, snap_pill_rect, ppp);
                let shadow_col = with_alpha(rgba(palette.audio_bg), 200);

                state.shapes_buf.clear();
                state.shapes_buf.push(Shape::line_segment(
                    [
                        Pos2::new(line_x, rect.top()),
                        Pos2::new(line_x, rect.bottom()),
                    ],
                    line_stroke,
                ));
                if state.draw_cursor_time {
                    for (pass_col, dx, dy) in
                        [(shadow_col, 1.0_f32, 1.0_f32), (cursor_col, 0.0, 0.0)]
                    {
                        let mut cx = tx + dx;
                        let cy = ty + dy;
                        for &b in state.hover_time_buf.as_bytes() {
                            let idx = match b {
                                b'0'..=b'9' => usize::from(b - b'0'),
                                b':' => 10,
                                _ => 11,
                            };
                            if let Some((ref g, adv)) = state.hover_digit_galleys[idx] {
                                state.shapes_buf.push(Shape::galley(
                                    Pos2::new(cx, cy),
                                    Arc::clone(g),
                                    pass_col,
                                ));
                                cx += adv;
                            }
                        }
                    }
                }
                painter.extend(state.shapes_buf.drain(..));
            }

            // 3. Horizontal scrollbar under waveform/spectrum (recessed slate-blue track + steel-blue separator + thumb rim).
            let (sb_rect, sb_resp) =
                ui.allocate_exact_size(Vec2::new(canvas_w, scrollbar_h), Sense::click_and_drag());
            let sb_rect_snapped = snap_rect_px(sb_rect, ppp);
            let sb_track_bg = audio_scrollbar_track_color(palette);
            let sb_sep_col = audio_canvas_separator_color(palette);
            let sb_inner_bd = rgba(palette.well_inner_shadow);
            let sb_thumb_col = rgba(palette.overlay_handle);
            let sb_thumb_rim = brighten_color(sb_thumb_col, 64);
            let sb_stroke_w = 1.0 / ppp.max(0.5);
            let total_dur = provider.duration_ms().max(1) as f64;
            let max_scroll = (total_dur - span_ms as f64).max(0.0);
            #[allow(clippy::cast_possible_truncation)]
            let vis_frac = (span_ms as f64 / total_dur).clamp(0.05, 1.0) as f32;
            let thumb_w =
                (sb_rect.width() * vis_frac).clamp(24.0_f32.min(sb_rect.width()), sb_rect.width());
            #[allow(clippy::cast_possible_truncation)]
            let scroll_frac = if max_scroll > 0.0 {
                (vis.start_ms.max(0) as f64 / max_scroll).clamp(0.0, 1.0) as f32
            } else {
                0.0
            };
            let sb_label = catalog
                .get("audio-timeline-scroll")
                .unwrap_or("Audio timeline scroll");
            sb_resp.widget_info(|| {
                WidgetInfo::slider(ui.is_enabled(), f64::from(scroll_frac), sb_label)
            });
            let usable_w = (sb_rect.width() - thumb_w).max(0.0);
            let thumb_x = sb_rect.left() + scroll_frac * usable_w;
            let thumb_rect = snap_rect_px(
                Rect::from_min_size(
                    Pos2::new(thumb_x, sb_rect.top() + 2.0),
                    Vec2::new(thumb_w, (scrollbar_h - 4.0).max(4.0)),
                ),
                ppp,
            );
            state.shapes_buf.clear();
            state
                .shapes_buf
                .push(Shape::rect_filled(sb_rect_snapped, 0.0, sb_track_bg));
            state.shapes_buf.push(Shape::rect_stroke(
                sb_rect_snapped,
                0.0,
                Stroke::new(sb_stroke_w, sb_inner_bd),
                egui::StrokeKind::Inside,
            ));
            let sep_y = snap_px(sb_rect_snapped.top() + sb_stroke_w * 0.5, ppp);
            state.shapes_buf.push(Shape::line_segment(
                [
                    Pos2::new(sb_rect_snapped.left(), sep_y),
                    Pos2::new(sb_rect_snapped.right(), sep_y),
                ],
                Stroke::new(sb_stroke_w, sb_sep_col),
            ));
            if let Some(raw_frac) = state.indexing_progress {
                let frac = if raw_frac.is_finite() {
                    raw_frac.clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let fill_w = (sb_rect.width() * frac).clamp(0.0, sb_rect.width());
                if fill_w > 0.5 {
                    let prog_rect =
                        Rect::from_min_size(sb_rect.min, Vec2::new(fill_w, sb_rect.height()));
                    push_indexing_shimmer_mesh(
                        &mut state.shapes_buf,
                        prog_rect,
                        ui.input(|i| i.time),
                        palette,
                    );
                }
                ui.ctx().request_repaint();
            }
            state
                .shapes_buf
                .push(Shape::rect_filled(thumb_rect, 2.0, sb_thumb_col));
            state.shapes_buf.push(Shape::rect_stroke(
                thumb_rect,
                2.0,
                Stroke::new(sb_stroke_w, sb_thumb_rim),
                egui::StrokeKind::Inside,
            ));
            ui.painter().extend(state.shapes_buf.drain(..));
            if (sb_resp.clicked() || sb_resp.dragged())
                && let Some(ppos) = sb_resp.interact_pointer_pos()
            {
                let frac = if usable_w > 0.0 {
                    ((ppos.x - sb_rect.left() - thumb_w * 0.5) / usable_w).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let prev_scroll = state.viewport.scroll_ms;
                let new_start = (f64::from(frac) * max_scroll).clamp(0.0, max_scroll);
                state.viewport.scroll_ms = new_start;
                state.viewport.target_scroll_ms = new_start;
                if (new_start - prev_scroll).abs() > f64::EPSILON {
                    ui.ctx().request_repaint();
                }
                if state.play_cursor_ms.is_some() {
                    state.user_scrolled_during_playback = true;
                }
            }
        });

        // Right-hand strip: Aegisub 3-slider layout (`H-Zoom` tall flush with Link button bottom;
        // shorter `V-Zoom` & `Volume` stacked above `[ U ]` Link toggle centered under cols 2 & 3).
        // Uses a single allocated strip rect + direct `ui.interact` rects (zero nested `Ui` scopes).
        let (_, strip_rect) = ui.allocate_space(Vec2::new(slider_strip_w, total_canvas_h));
        {
            let strip_snapped = snap_rect_px(strip_rect, ppp);
            state.shapes_buf.clear();
            state.shapes_buf.push(Shape::rect_filled(
                strip_snapped,
                2.0,
                rgba(palette.elevated_card_bg),
            ));
            state.shapes_buf.push(Shape::rect_stroke(
                strip_snapped,
                2.0,
                Stroke::new(1.0 / ppp.max(0.5), rgba(palette.border)),
                egui::StrokeKind::Inside,
            ));
            let strip_enabled = ui.is_enabled();
            let strip_id = ui.scope_id().with("audio_slider_strip");
            let pad_top = 8.0_f32;
            let pad_bot = 8.0_f32;
            let link_btn_h = 22.0_f32;
            let link_gap = 8.0_f32;
            let slider_col_w = 22.0_f32;
            let slider_col_gap = 3.0_f32;
            let h_full = (total_canvas_h - pad_top - pad_bot).max(44.0);
            let link_btn_y = (strip_rect.top() + total_canvas_h - link_btn_h)
                .max(strip_rect.top() + pad_top + 38.0);
            let h_short = (link_btn_y - link_gap - (strip_rect.top() + pad_top)).max(36.0);
            let scols = SliderColors::from_palette(palette);

            if !state.v_zoom.is_finite() {
                state.v_zoom = 1.0;
            }
            if !state.volume.is_finite() {
                state.volume = 1.0;
            }
            if state.link_zoom_volume && !state.prev_link_zoom_volume {
                sync_v_zoom_volume(state, false);
            }
            state.prev_link_zoom_volume = state.link_zoom_volume;

            let x0 = strip_rect.left();
            let y0 = strip_rect.top() + pad_top;
            let x1 = x0 + slider_col_w + slider_col_gap;
            let x2 = x1 + slider_col_w + slider_col_gap;

            let h_rect = Rect::from_min_size(Pos2::new(x0, y0), Vec2::new(slider_col_w, h_full));
            let base_ms_px =
                if state.viewport.ms_per_px.is_finite() && state.viewport.ms_per_px > 0.0 {
                    state.viewport.ms_per_px
                } else {
                    h_zoom_to_ms_per_px(state.h_zoom)
                };
            let mut h_norm = ms_per_px_to_slider_norm(base_ms_px);
            let initial_horiz_norm = h_norm;
            if vertical_blue_slider_in_rect(
                ui,
                &mut state.shapes_buf,
                h_rect,
                strip_id.with(0u8),
                ppp,
                &mut h_norm,
                0.0..=1.0,
                &scols,
                false,
                strip_enabled,
                catalog,
                "audio-slider-hzoom",
                "Horizontal zoom",
            ) && (h_norm - initial_horiz_norm).abs() > f32::EPSILON
            {
                let next_ms_px = slider_norm_to_ms_per_px(h_norm);
                let next_hz = ms_per_px_to_h_zoom(next_ms_px);
                let anchor_x = (state.viewport.width_px * 0.5).max(0.0);
                state.viewport.total_duration_ms =
                    state.viewport.total_duration_ms.max(provider.duration_ms());
                state.viewport.set_h_zoom_anchored(next_hz, anchor_x);
                state.h_zoom = ms_per_px_to_h_zoom(state.viewport.ms_per_px);
                clamp_viewport_scroll(&mut state.viewport, provider.duration_ms());
                if state.play_cursor_ms.is_some() {
                    state.user_scrolled_during_playback = true;
                }
            }

            let v_rect = Rect::from_min_size(Pos2::new(x1, y0), Vec2::new(slider_col_w, h_short));
            let mut v_norm = v_zoom_to_slider_norm(state.v_zoom);
            let initial_vert_norm = v_norm;
            if vertical_blue_slider_in_rect(
                ui,
                &mut state.shapes_buf,
                v_rect,
                strip_id.with(1u8),
                ppp,
                &mut v_norm,
                0.0..=1.0,
                &scols,
                false,
                strip_enabled,
                catalog,
                "audio-slider-vzoom",
                "Vertical zoom",
            ) && (v_norm - initial_vert_norm).abs() > f32::EPSILON
            {
                state.v_zoom = slider_norm_to_v_zoom(v_norm);
                sync_v_zoom_volume(state, false);
            }

            let vol_rect = Rect::from_min_size(Pos2::new(x2, y0), Vec2::new(slider_col_w, h_short));
            let mut vol_norm = volume_to_slider_norm(state.volume);
            let prev_vol_norm = vol_norm;
            if vertical_blue_slider_in_rect(
                ui,
                &mut state.shapes_buf,
                vol_rect,
                strip_id.with(2u8),
                ppp,
                &mut vol_norm,
                0.0..=1.0,
                &scols,
                state.link_zoom_volume,
                strip_enabled,
                catalog,
                "audio-slider-volume",
                "Audio Volume",
            ) && (vol_norm - prev_vol_norm).abs() > f32::EPSILON
            {
                state.volume = slider_norm_to_volume(vol_norm);
                sync_v_zoom_volume(state, true);
            }

            // `[ U ]` Link toggle strictly centered underneath Columns 2 & 3 (`47 × 22 px`),
            // bottom flush with the audio canvas + scrollbar frame (`W17b-06`), with V-Zoom and
            // Volume stretched downward to follow while Column 1 (`H-Zoom`) stays untouched.
            let link_w = slider_col_w * 2.0 + slider_col_gap;
            let lr = snap_rect_px(
                Rect::from_min_size(Pos2::new(x1, link_btn_y), Vec2::new(link_w, link_btn_h)),
                ppp,
            );
            let link_id = strip_id.with(3u8);
            let lresp = ui.interact(lr, link_id, Sense::click());
            lresp.widget_info(|| {
                let link_tip = catalog
                    .get("audio-slider-link")
                    .unwrap_or("Link vertical zoom and volume");
                WidgetInfo::selected(
                    Role::Button,
                    strip_enabled,
                    state.link_zoom_volume,
                    link_tip,
                )
            });
            let link_spring = step_spring_button(
                ui,
                link_id.with("btn"),
                strip_enabled,
                strip_enabled && lresp.hovered(),
                strip_enabled && lresp.is_pointer_button_down_on(),
            );
            let link_toggle_t = if state.link_zoom_volume == state.link_spring_target
                && !state.link_spring_active
            {
                if state.link_zoom_volume { 1.0 } else { 0.0 }
            } else {
                let toggle_id = link_id.with("toggle");
                if !state.link_spring_active {
                    let _ = eval_toggle_spring(ui.ctx(), toggle_id, state.link_spring_target);
                    state.link_spring_target = state.link_zoom_volume;
                    state.link_spring_active = true;
                }
                let t = eval_toggle_spring(ui.ctx(), toggle_id, state.link_zoom_volume);
                let target_f = if state.link_zoom_volume { 1.0 } else { 0.0 };
                if (t - target_f).abs() == 0.0 {
                    state.link_spring_active = false;
                }
                t
            };
            let is_light = is_light_palette(palette);
            let err_col = rgba(palette.error);
            let off_bg = if is_light {
                blend_color(rgba(palette.toolbar_bg), err_col, 0.14)
            } else {
                rgba(palette.toolbar_bg)
            };
            let on_bg = blend_color(
                rgba(palette.panel_bg),
                err_col,
                if is_light { 0.48 } else { 0.55 },
            );
            let mut lbg = blend_color(off_bg, on_bg, link_toggle_t);
            if link_spring.hover_t > 0.0 {
                lbg = blend_color(lbg, rgba(palette.focus_ring), link_spring.hover_t * 0.18);
            }
            let lbd = if is_light {
                shade_color(err_col, -24)
            } else {
                rgba(palette.border)
            };
            state.shapes_buf.push(Shape::rect_filled(lr, 1.5, lbg));
            state.shapes_buf.push(Shape::rect_stroke(
                lr,
                1.5,
                Stroke::new(1.0 / ppp.max(0.5), lbd),
                egui::StrokeKind::Inside,
            ));

            let lc = Pos2::new(lr.center().x, lr.center().y + link_spring.press_sink_y);
            let outline = Stroke::new(3.0, rgba(palette.audio_bg));
            let core = Stroke::new(1.6, rgba(palette.focus_ring));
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
                state.shapes_buf.push(Shape::line_segment(seg, outline));
            }
            for seg in u_segs {
                state.shapes_buf.push(Shape::line_segment(seg, core));
            }
            if lresp.clicked() {
                state.link_zoom_volume = !state.link_zoom_volume;
                sync_v_zoom_volume(state, false);
                state.prev_link_zoom_volume = state.link_zoom_volume;
            }
            if lresp.hovered() {
                let link_tip = catalog
                    .get("audio-slider-link")
                    .unwrap_or("Link vertical zoom and volume");
                let _ = lresp.on_hover_text(link_tip);
            }
            ui_theme::push_cyber_elevation_edges_ppp(
                &mut state.shapes_buf,
                strip_snapped,
                ppp,
                palette,
                2,
                2.0,
            );
            ui.painter().extend(state.shapes_buf.drain(..));
        }
    });

    ui.add_space(scrollbar_gap);

    // Airy 7-cluster (21 SDF icons + Lin/Log/Mel pill) bottom toolbar with 6 separators.
    // Single outer `allocate_space` + direct cursor slicing eliminates 28 per-button layout ops/frame.
    let (_, tb_rect) = ui.allocate_space(Vec2::new(ui.available_width().max(1.0), toolbar_h));
    state.toolbar_rect = Some(tb_rect);
    {
        let tb_snapped = snap_rect_px(tb_rect, ppp);
        let tb_id = ui.scope_id().with("audio_bottom_toolbar");
        let tb_enabled = ui.is_enabled();
        let primary_pressed = ui.input(|i| i.pointer.primary_pressed());
        let side = if tool_btn_side.is_finite() {
            tool_btn_side.clamp(16.0, 28.0)
        } else {
            22.0
        };
        let item_gap = 2.0_f32;
        let btn_top = tb_rect.center().y - side * 0.5;
        let sep_stroke = one_px_stroke(palette.border, ppp);
        // Align first audio toolbar button with `EditBox` `Comment` checkbox (`Margin::left = 6`, `W17b-08`).
        let mut cursor_x = tb_rect.left() + 6.0;
        let next_btn_rect = |cx: &mut f32, w: f32| -> Rect {
            let r = Rect::from_min_size(Pos2::new(*cx, btn_top), Vec2::new(w, side));
            *cx += w + item_gap;
            r
        };
        let push_sep = |cx: &mut f32, shapes: &mut Vec<Shape>| {
            let sr = Rect::from_min_size(Pos2::new(*cx, btn_top), Vec2::new(9.0, side));
            *cx += 9.0 + item_gap;
            let sx = snap_px(sr.center().x, ppp);
            shapes.push(Shape::line_segment(
                [
                    Pos2::new(sx, sr.top() + 2.0),
                    Pos2::new(sx, sr.bottom() - 2.0),
                ],
                sep_stroke,
            ));
        };

        state.shapes_buf.clear();
        state.shapes_buf.push(Shape::rect_filled(
            tb_snapped,
            2.0,
            rgba(palette.elevated_card_bg),
        ));
        state.shapes_buf.push(Shape::rect_stroke(
            tb_snapped,
            2.0,
            Stroke::new(1.0 / ppp.max(0.5), rgba(palette.border)),
            egui::StrokeKind::Inside,
        ));
        let mut icon_mesh = egui::Mesh::with_texture(tool_atlas_id);
        icon_mesh.vertices.reserve(AUDIO_ICON_COUNT * 4);
        icon_mesh.indices.reserve(AUDIO_ICON_COUNT * 6);

        // Cluster 1 (2): Previous Line (Z), Next Line (X)
        let r = next_btn_rect(&mut cursor_x, side);
        if audio_tool_button_in_rect(
            ui,
            &mut state.shapes_buf,
            &mut icon_mesh,
            r,
            tb_id.with(0u8),
            tool_cell_px,
            AudioToolIcon::PrevLine,
            false,
            tb_enabled,
            primary_pressed,
            palette,
            catalog,
            "tb-audio-prev-line",
            "Previous line (Z)",
        ) {
            action = Some(AudioPanelAction::PrevLine);
        }
        let r = next_btn_rect(&mut cursor_x, side);
        if audio_tool_button_in_rect(
            ui,
            &mut state.shapes_buf,
            &mut icon_mesh,
            r,
            tb_id.with(1u8),
            tool_cell_px,
            AudioToolIcon::NextLine,
            false,
            tb_enabled,
            primary_pressed,
            palette,
            catalog,
            "tb-audio-next-line",
            "Next line (X)",
        ) {
            action = Some(AudioPanelAction::NextLine);
        }
        push_sep(&mut cursor_x, &mut state.shapes_buf);

        // Cluster 2 (3): Play Selection (S / Space), Play Current Line (R), Stop (H)
        let play_sel_rect = next_btn_rect(&mut cursor_x, side);
        let play_sel_clicked = audio_tool_button_in_rect(
            ui,
            &mut state.shapes_buf,
            &mut icon_mesh,
            play_sel_rect,
            tb_id.with(2u8),
            tool_cell_px,
            AudioToolIcon::PlaySel,
            false,
            tb_enabled,
            primary_pressed,
            palette,
            catalog,
            "tb-audio-play-sel",
            "Play selection (S / Space)",
        );
        state.play_selection_rect = (play_sel_rect.is_positive()
            && ui.clip_rect().intersects(play_sel_rect))
        .then_some(play_sel_rect);
        if play_sel_clicked {
            action = Some(AudioPanelAction::Play(PlayRangeKind::Selection));
        }
        let r = next_btn_rect(&mut cursor_x, side);
        if audio_tool_button_in_rect(
            ui,
            &mut state.shapes_buf,
            &mut icon_mesh,
            r,
            tb_id.with(3u8),
            tool_cell_px,
            AudioToolIcon::PlayLine,
            false,
            tb_enabled,
            primary_pressed,
            palette,
            catalog,
            "tb-audio-play-line",
            "Play current line (R)",
        ) {
            action = Some(AudioPanelAction::Play(PlayRangeKind::CurrentLine));
        }
        let r = next_btn_rect(&mut cursor_x, side);
        if audio_tool_button_in_rect(
            ui,
            &mut state.shapes_buf,
            &mut icon_mesh,
            r,
            tb_id.with(4u8),
            tool_cell_px,
            AudioToolIcon::Stop,
            false,
            tb_enabled,
            primary_pressed,
            palette,
            catalog,
            "tb-audio-stop",
            "Stop audio (H)",
        ) {
            action = Some(AudioPanelAction::Stop);
        }
        push_sep(&mut cursor_x, &mut state.shapes_buf);

        // Cluster 3 (5): Before (Q), After (W), First 500ms (E), Last 500ms (D), To End (T)
        let r = next_btn_rect(&mut cursor_x, side);
        if audio_tool_button_in_rect(
            ui,
            &mut state.shapes_buf,
            &mut icon_mesh,
            r,
            tb_id.with(5u8),
            tool_cell_px,
            AudioToolIcon::PlayBeforeStart,
            false,
            tb_enabled,
            primary_pressed,
            palette,
            catalog,
            "tb-audio-play-before",
            "Play 500ms before selection (Q)",
        ) {
            action = Some(AudioPanelAction::Play(PlayRangeKind::BeforeStart500ms));
        }
        let r = next_btn_rect(&mut cursor_x, side);
        if audio_tool_button_in_rect(
            ui,
            &mut state.shapes_buf,
            &mut icon_mesh,
            r,
            tb_id.with(6u8),
            tool_cell_px,
            AudioToolIcon::PlayAfterEnd,
            false,
            tb_enabled,
            primary_pressed,
            palette,
            catalog,
            "tb-audio-play-after",
            "Play 500ms after selection (W)",
        ) {
            action = Some(AudioPanelAction::Play(PlayRangeKind::AfterEnd500ms));
        }
        let r = next_btn_rect(&mut cursor_x, side);
        if audio_tool_button_in_rect(
            ui,
            &mut state.shapes_buf,
            &mut icon_mesh,
            r,
            tb_id.with(7u8),
            tool_cell_px,
            AudioToolIcon::PlayFirst500,
            false,
            tb_enabled,
            primary_pressed,
            palette,
            catalog,
            "tb-audio-play-first",
            "Play first 500ms of selection (E)",
        ) {
            action = Some(AudioPanelAction::Play(PlayRangeKind::First500ms));
        }
        let r = next_btn_rect(&mut cursor_x, side);
        if audio_tool_button_in_rect(
            ui,
            &mut state.shapes_buf,
            &mut icon_mesh,
            r,
            tb_id.with(8u8),
            tool_cell_px,
            AudioToolIcon::PlayLast500,
            false,
            tb_enabled,
            primary_pressed,
            palette,
            catalog,
            "tb-audio-play-last",
            "Play last 500ms of selection (D)",
        ) {
            action = Some(AudioPanelAction::Play(PlayRangeKind::Last500ms));
        }
        let r = next_btn_rect(&mut cursor_x, side);
        if audio_tool_button_in_rect(
            ui,
            &mut state.shapes_buf,
            &mut icon_mesh,
            r,
            tb_id.with(9u8),
            tool_cell_px,
            AudioToolIcon::PlayToEnd,
            false,
            tb_enabled,
            primary_pressed,
            palette,
            catalog,
            "tb-audio-play-to-end",
            "Play from selection to end of audio (T)",
        ) {
            action = Some(AudioPanelAction::PlayToEnd);
        }
        push_sep(&mut cursor_x, &mut state.shapes_buf);

        // Cluster 4 (2): Add Lead-in (C), Add Lead-out (V)
        let r = next_btn_rect(&mut cursor_x, side);
        if audio_tool_button_in_rect(
            ui,
            &mut state.shapes_buf,
            &mut icon_mesh,
            r,
            tb_id.with(10u8),
            tool_cell_px,
            AudioToolIcon::LeadIn,
            false,
            tb_enabled,
            primary_pressed,
            palette,
            catalog,
            "tb-audio-lead-in",
            "Add lead-in (C)",
        ) {
            action = Some(AudioPanelAction::TransportCommand("audio/lead_in/add"));
        }
        let r = next_btn_rect(&mut cursor_x, side);
        if audio_tool_button_in_rect(
            ui,
            &mut state.shapes_buf,
            &mut icon_mesh,
            r,
            tb_id.with(11u8),
            tool_cell_px,
            AudioToolIcon::LeadOut,
            false,
            tb_enabled,
            primary_pressed,
            palette,
            catalog,
            "tb-audio-lead-out",
            "Add lead-out (V)",
        ) {
            action = Some(AudioPanelAction::TransportCommand("audio/lead_out/add"));
        }
        push_sep(&mut cursor_x, &mut state.shapes_buf);

        // Cluster 5 (2): Commit (Enter / G), Go to Selection (A)
        let r = next_btn_rect(&mut cursor_x, side);
        if audio_tool_button_in_rect(
            ui,
            &mut state.shapes_buf,
            &mut icon_mesh,
            r,
            tb_id.with(12u8),
            tool_cell_px,
            AudioToolIcon::Commit,
            false,
            tb_enabled,
            primary_pressed,
            palette,
            catalog,
            "tb-audio-commit",
            "Commit timing (Enter / G)",
        ) {
            action = Some(if state.karaoke_mode {
                AudioPanelAction::KaraokeCommit
            } else if state.auto_next {
                AudioPanelAction::CommitAndNext
            } else {
                AudioPanelAction::Commit
            });
        }
        let r = next_btn_rect(&mut cursor_x, side);
        if audio_tool_button_in_rect(
            ui,
            &mut state.shapes_buf,
            &mut icon_mesh,
            r,
            tb_id.with(13u8),
            tool_cell_px,
            AudioToolIcon::GoToSelection,
            false,
            tb_enabled,
            primary_pressed,
            palette,
            catalog,
            "tb-audio-goto",
            "Go to Selection (A)",
        ) {
            let width_ms =
                f64::from(state.viewport.width_px.max(1.0)) * state.viewport.ms_per_px.max(0.05);
            let centre =
                (state.active_selection.start_ms + state.active_selection.end_ms) as f64 * 0.5;
            let target = (centre - width_ms * 0.5).max(0.0);
            state.viewport.scroll_ms = target;
            state.viewport.target_scroll_ms = target;
            clamp_viewport_scroll(&mut state.viewport, provider.duration_ms());
            action = Some(AudioPanelAction::GoToSelection);
        }
        push_sep(&mut cursor_x, &mut state.shapes_buf);

        // Cluster 6 (5 toggles + 18b Lin/Log/Mel pill):
        // AutoCommit, AutoNext, AutoScroll, AutoSnapKeyframes, Spectrum + Lin/Log/Mel
        let r = next_btn_rect(&mut cursor_x, side);
        if audio_tool_button_in_rect(
            ui,
            &mut state.shapes_buf,
            &mut icon_mesh,
            r,
            tb_id.with(14u8),
            tool_cell_px,
            AudioToolIcon::AutoCommit,
            state.auto_commit,
            tb_enabled,
            primary_pressed,
            palette,
            catalog,
            "tb-audio-auto-commit",
            "Auto-commit timing changes",
        ) {
            state.auto_commit = !state.auto_commit;
        }
        let r = next_btn_rect(&mut cursor_x, side);
        if audio_tool_button_in_rect(
            ui,
            &mut state.shapes_buf,
            &mut icon_mesh,
            r,
            tb_id.with(15u8),
            tool_cell_px,
            AudioToolIcon::AutoNext,
            state.auto_next,
            tb_enabled,
            primary_pressed,
            palette,
            catalog,
            "tb-audio-auto-next",
            "Auto go to next line on commit",
        ) {
            state.auto_next = !state.auto_next;
        }
        let r = next_btn_rect(&mut cursor_x, side);
        if audio_tool_button_in_rect(
            ui,
            &mut state.shapes_buf,
            &mut icon_mesh,
            r,
            tb_id.with(16u8),
            tool_cell_px,
            AudioToolIcon::AutoScroll,
            state.auto_scroll,
            tb_enabled,
            primary_pressed,
            palette,
            catalog,
            "tb-audio-auto-scroll",
            "Auto-scroll audio to active line",
        ) {
            state.auto_scroll = !state.auto_scroll;
        }
        let r = next_btn_rect(&mut cursor_x, side);
        if audio_tool_button_in_rect(
            ui,
            &mut state.shapes_buf,
            &mut icon_mesh,
            r,
            tb_id.with(17u8),
            tool_cell_px,
            AudioToolIcon::SnapKeyframes,
            state.auto_snap_keyframes,
            tb_enabled,
            primary_pressed,
            palette,
            catalog,
            "tb-audio-snap-keyframes",
            "Auto-snap boundaries to keyframes",
        ) {
            state.auto_snap_keyframes = !state.auto_snap_keyframes;
        }
        let r = next_btn_rect(&mut cursor_x, side);
        if audio_tool_button_in_rect(
            ui,
            &mut state.shapes_buf,
            &mut icon_mesh,
            r,
            tb_id.with(18u8),
            tool_cell_px,
            AudioToolIcon::Spectrum,
            state.spectrum_mode,
            tb_enabled,
            primary_pressed,
            palette,
            catalog,
            "tb-audio-spectrum",
            "Toggle Spectrum / Waveform display",
        ) {
            state.spectrum_mode = !state.spectrum_mode;
        }
        if state.spectrum_mode {
            let frect = next_btn_rect(&mut cursor_x, (side + 8.0).max(26.0));
            let fid = tb_id.with(19u8);
            let fresp = ui.interact(frect, fid, Sense::click());
            fresp.widget_info(|| {
                let freq_tip = catalog
                    .get("tb-audio-freq-scale")
                    .unwrap_or("Spectrum frequency mapping (Linear / Log / Mel)");
                WidgetInfo::labeled(Role::Button, tb_enabled, freq_tip)
            });
            let fhovered = tb_enabled && fresp.hovered();
            let fpressed = tb_enabled
                && (fresp.is_pointer_button_down_on()
                    || (fresp.has_focus() && ui.input(|i| i.key_down(egui::Key::Space))));
            let spring = step_spring_button(ui, fid, tb_enabled, fhovered, fpressed);
            paint_spring_pill_shapes(
                &mut state.shapes_buf,
                frect,
                4.0,
                palette,
                spring.hover_t,
                false,
                tb_enabled,
            );
            let fg = rgba(palette.text_primary);
            if state.freq_scale_galley_key != (fg, generation) {
                state.freq_scale_galleys = std::array::from_fn(|_| None);
                state.freq_scale_galley_key = (fg, generation);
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
            let gpos = frect.center() - galley.size() * 0.5 + Vec2::new(0.0, spring.press_sink_y);
            state.shapes_buf.push(Shape::galley(gpos, galley, fg));
            if fresp.clicked() {
                state.spectrum_freq_scale = state.spectrum_freq_scale.next();
            }
            if fhovered {
                let freq_tip = catalog
                    .get("tb-audio-freq-scale")
                    .unwrap_or("Spectrum frequency mapping (Linear / Log / Mel)");
                let _ = fresp.on_hover_text(freq_tip);
            }
        }
        push_sep(&mut cursor_x, &mut state.shapes_buf);

        // Cluster 7 (2): Audio Equalizer BEFORE Karaoke Mode
        let r = next_btn_rect(&mut cursor_x, side);
        if audio_tool_button_in_rect(
            ui,
            &mut state.shapes_buf,
            &mut icon_mesh,
            r,
            tb_id.with(20u8),
            tool_cell_px,
            AudioToolIcon::AudioEqualizer,
            false,
            tb_enabled,
            primary_pressed,
            palette,
            catalog,
            "tb-audio-equalizer",
            "Audio Equalizer...",
        ) {
            action = Some(AudioPanelAction::OpenEqualizer);
        }
        let r = next_btn_rect(&mut cursor_x, side);
        if audio_tool_button_in_rect(
            ui,
            &mut state.shapes_buf,
            &mut icon_mesh,
            r,
            tb_id.with(21u8),
            tool_cell_px,
            AudioToolIcon::Karaoke,
            state.karaoke_mode,
            tb_enabled,
            primary_pressed,
            palette,
            catalog,
            "tb-audio-karaoke",
            "Toggle Karaoke timing mode",
        ) {
            action = Some(AudioPanelAction::TransportCommand("audio/karaoke/toggle"));
        }
        ui_theme::push_cyber_elevation_edges_ppp(
            &mut state.shapes_buf,
            tb_snapped,
            ppp,
            palette,
            2,
            2.0,
        );
        let painter = ui.painter();
        painter.extend(state.shapes_buf.drain(..));
        if !icon_mesh.is_empty() {
            painter.add(Shape::mesh(icon_mesh));
        }
    }

    // Karaoke syllable bar (Aegisub-faithful `[✕][✓] | Ma | ne | ta | ... |` directly BELOW bottom toolbar):
    if kara_bar_h > 0.0
        && let Some(k) = karaoke
    {
        ui.add_space(kara_gap);
        let kbar_w = ui.available_width().max(100.0);
        let (kbar_rect, kbar_resp) =
            ui.allocate_exact_size(Vec2::new(kbar_w, kara_bar_h), Sense::click());
        let kbar_snapped = snap_rect_px(kbar_rect, ppp);
        state.karaoke_bar_rect = Some(kbar_snapped);
        let kp = ui.painter_at(kbar_snapped);
        let bar_bg = rgba(palette.well_bg);
        let bar_border = rgba(palette.border);
        kp.rect_filled(kbar_snapped, 2.0, bar_bg);
        kp.rect_stroke(
            kbar_snapped,
            2.0,
            Stroke::new(1.0 / ppp.max(0.5), bar_border),
            egui::StrokeKind::Inside,
        );
        paint_cyber_elevation_edges(&kp, kbar_snapped, palette, 0, 2.0);
        let cancel_r = snap_rect_px(
            Rect::from_min_size(
                Pos2::new(kbar_rect.left() + 2.0, kbar_rect.top() + 2.0),
                Vec2::new(18.0, (kara_bar_h - 4.0).max(12.0)),
            ),
            ppp,
        );
        let accept_r = snap_rect_px(
            Rect::from_min_size(
                Pos2::new(cancel_r.right() + 2.0, kbar_rect.top() + 2.0),
                Vec2::new(18.0, (kara_bar_h - 4.0).max(12.0)),
            ),
            ppp,
        );
        let kb_id = kbar_resp.id;
        let ptr_pos = kbar_resp.hover_pos();
        let cancel_hov = ptr_pos.is_some_and(|p| cancel_r.contains(p));
        let accept_hov = ptr_pos.is_some_and(|p| accept_r.contains(p));
        let btn_down = kbar_resp.is_pointer_button_down_on();
        let cancel_sp = step_spring_button(
            ui,
            kb_id.with("cancel"),
            ui.is_enabled(),
            cancel_hov,
            btn_down && cancel_hov,
        );
        let accept_sp = step_spring_button(
            ui,
            kb_id.with("accept"),
            ui.is_enabled(),
            accept_hov,
            btn_down && accept_hov,
        );
        let cancel_bg = if cancel_sp.hover_t > 0.0 {
            blend_color(
                rgba(palette.elevated_card_bg),
                rgba(palette.error),
                cancel_sp.hover_t * 0.25,
            )
        } else {
            rgba(palette.elevated_card_bg)
        };
        let accept_bg = if accept_sp.hover_t > 0.0 {
            blend_color(
                rgba(palette.elevated_card_bg),
                rgba(palette.grid_cps_ok),
                accept_sp.hover_t * 0.25,
            )
        } else {
            rgba(palette.elevated_card_bg)
        };
        kp.rect_filled(cancel_r, 2.0, cancel_bg);
        kp.rect_stroke(
            cancel_r,
            2.0,
            Stroke::new(1.0 / ppp.max(0.5), bar_border),
            egui::StrokeKind::Inside,
        );
        let err_col = rgba(palette.error);
        let ok_col = rgba(palette.grid_cps_ok);
        let text_col = rgba(palette.text_primary);
        let sel_text_col = rgba(palette.selection_text);
        if state.kara_galley_key != (text_col, err_col, ok_col, generation) {
            state.kara_syl_galleys.clear();
            state.kara_btn_galleys = [None, None];
            state.kara_hover_key = None;
            state.kara_hover_galley = None;
            state.kara_galley_key = (text_col, err_col, ok_col, generation);
        }
        let btn_font = FontId::proportional(11.0);
        let cancel_galley = if let Some(ref g) = state.kara_btn_galleys[0] {
            Arc::clone(g)
        } else {
            let g = ui
                .ctx()
                .fonts_mut(|f| f.layout_no_wrap("✕".to_owned(), btn_font.clone(), err_col));
            state.kara_btn_galleys[0] = Some(Arc::clone(&g));
            g
        };
        let c_gsize = cancel_galley.size();
        kp.galley(
            Align2::CENTER_CENTER
                .anchor_size(
                    cancel_r.center() + Vec2::new(0.0, cancel_sp.press_sink_y),
                    c_gsize,
                )
                .min,
            cancel_galley,
            err_col,
        );
        kp.rect_filled(accept_r, 2.0, accept_bg);
        kp.rect_stroke(
            accept_r,
            2.0,
            Stroke::new(1.0 / ppp.max(0.5), bar_border),
            egui::StrokeKind::Inside,
        );
        let accept_galley = if let Some(ref g) = state.kara_btn_galleys[1] {
            Arc::clone(g)
        } else {
            let g = ui
                .ctx()
                .fonts_mut(|f| f.layout_no_wrap("✓".to_owned(), btn_font, ok_col));
            state.kara_btn_galleys[1] = Some(Arc::clone(&g));
            g
        };
        let a_gsize = accept_galley.size();
        kp.galley(
            Align2::CENTER_CENTER
                .anchor_size(
                    accept_r.center() + Vec2::new(0.0, accept_sp.press_sink_y),
                    a_gsize,
                )
                .min,
            accept_galley,
            ok_col,
        );
        let active_syl = k.active_syllable();
        let syl_count = k.syllable_count();
        let mut handled_btn_click = false;
        if kbar_resp.clicked()
            && let Some(cp) = kbar_resp.interact_pointer_pos()
        {
            if cancel_r.contains(cp) {
                state.pending_karaoke_play = None;
                action = Some(AudioPanelAction::KaraokeCancel);
                handled_btn_click = true;
            } else if accept_r.contains(cp) {
                state.pending_karaoke_play = None;
                action = Some(AudioPanelAction::KaraokeCommit);
                handled_btn_click = true;
            }
        }
        let text_area_left = accept_r.right() + 4.0;
        let text_area = Rect::from_min_max(
            Pos2::new(text_area_left, kbar_rect.top() + 1.0),
            Pos2::new(kbar_rect.right() - 2.0, kbar_rect.bottom() - 1.0),
        );
        let click_pos = if kbar_resp.clicked() && !handled_btn_click {
            kbar_resp.interact_pointer_pos()
        } else {
            None
        };
        let divider_col = blend_color(
            rgba(palette.grid_cps_ok),
            rgba(palette.cyber_header_accent),
            0.35,
        );
        let active_fill = rgba(palette.selection_bg);
        let font_id = FontId::monospace(12.5);
        let kp_text = kp.with_clip_rect(text_area);
        let mut cur_x = text_area.left() + 4.0;
        state.kara_divider_xs.clear();
        state.kara_syl_rects.clear();
        state.kara_syl_galleys.truncate(syl_count);
        let mut clicked_syl_char: Option<(usize, usize)> = None;

        for idx in 0..syl_count {
            let Some(syl) = k.syllable(idx) else {
                continue;
            };
            if state
                .kara_syl_galleys
                .get(idx)
                .is_none_or(|(txt, _)| txt != syl.text)
            {
                let g = ui.ctx().fonts_mut(|f| {
                    f.layout_no_wrap(syl.text.to_owned(), font_id.clone(), Color32::PLACEHOLDER)
                });
                if let Some((slot_txt, slot_g)) = state.kara_syl_galleys.get_mut(idx) {
                    slot_txt.clear();
                    slot_txt.push_str(syl.text);
                    *slot_g = g;
                } else {
                    state.kara_syl_galleys.push((syl.text.to_owned(), g));
                }
            }
            let cell_w = state.kara_syl_galleys[idx].1.size().x.max(10.0) + 8.0;
            let srect = Rect::from_min_max(
                Pos2::new(cur_x, text_area.top()),
                Pos2::new(cur_x + cell_w, text_area.bottom()),
            );
            state.kara_syl_rects.push((idx, srect));
            cur_x += cell_w;
        }

        // Keep the selected syllable in view when navigating or resizing, but do
        // not undo a deliberate wheel scroll while the selection stays put.
        let max_scroll = (cur_x + 4.0 - text_area.right()).max(0.0);
        let focus = (
            k.line_index(),
            active_syl,
            text_area.width().to_bits(),
            max_scroll.to_bits(),
        );
        if state.kara_bar_focus != Some(focus) {
            if state
                .kara_bar_focus
                .is_none_or(|old| old.0 != k.line_index())
            {
                state.kara_bar_scroll_x = 0.0;
            }
            if let Some((_, active)) = state.kara_syl_rects.get(active_syl) {
                let left = active.left() - text_area.left() - 4.0;
                let right = active.right() - text_area.right() + 4.0;
                state.kara_bar_scroll_x = state.kara_bar_scroll_x.max(right).min(left);
            }
            state.kara_bar_focus = Some(focus);
        } else if max_scroll > 0.0 && kbar_resp.hovered() {
            state.kara_bar_scroll_x -= ui.input_mut(|i| {
                let delta = std::mem::take(&mut i.smooth_scroll_delta);
                if delta.x.abs() > delta.y.abs() {
                    delta.x
                } else {
                    delta.y
                }
            });
        }
        state.kara_bar_scroll_x = state.kara_bar_scroll_x.clamp(0.0, max_scroll);

        for (idx, cell) in &mut state.kara_syl_rects {
            let idx = *idx;
            *cell = cell.translate(Vec2::new(-state.kara_bar_scroll_x, 0.0));
            let srect = *cell;
            if !text_area.intersects(srect) {
                continue;
            }
            let galley = Arc::clone(&state.kara_syl_galleys[idx].1);
            let cell_text_col = if idx == active_syl {
                kp_text.rect_filled(srect, 0.0, active_fill);
                sel_text_col
            } else {
                text_col
            };
            if let Some(cp) = click_pos
                && text_area.contains(cp)
                && srect.contains(cp)
            {
                let rel_x = (cp.x - (srect.left() + 4.0)).max(0.0);
                let c_idx = galley
                    .cursor_from_pos(Vec2::new(rel_x, galley.size().y * 0.5))
                    .index;
                clicked_syl_char = Some((idx, c_idx.into()));
            }
            kp_text.galley(
                Pos2::new(srect.left() + 4.0, srect.center().y - galley.size().y * 0.5),
                galley,
                cell_text_col,
            );
            if idx + 1 < syl_count && text_area.x_range().contains(srect.right()) {
                let dx = snap_px(srect.right(), ppp);
                kp_text.line_segment(
                    [
                        Pos2::new(dx, text_area.top()),
                        Pos2::new(dx, text_area.bottom()),
                    ],
                    Stroke::new(1.5, divider_col),
                );
                state.kara_divider_xs.push((idx, dx));
            }
        }

        if let Some(cp) = click_pos
            && text_area.contains(cp)
        {
            if let Some((join_idx, _)) = state
                .kara_divider_xs
                .iter()
                .copied()
                .find(|&(_, dx)| (cp.x - dx).abs() <= 4.5)
            {
                if k.join_range(join_idx, join_idx + 1).is_ok() && state.auto_commit {
                    action = Some(AudioPanelAction::KaraokeCommit);
                }
            } else if let Some((idx, glyph_char)) = clicked_syl_char
                && let Some(syl) = k.syllable(idx)
            {
                let chars = syl.text.chars().count();
                if chars >= 2
                    && glyph_char >= 1
                    && glyph_char < chars
                    && let Some(split_off) = k.snap_split_char_offset(idx, glyph_char)
                    && k.split_at(idx, split_off).is_ok()
                {
                    if let Some((ns, ne)) = k.play_syllable_range(idx) {
                        state.pending_karaoke_play = Some(TimeRangeMs {
                            start_ms: ns,
                            end_ms: ne,
                        });
                        ui.ctx().request_repaint();
                    }
                    if state.auto_commit {
                        action = Some(AudioPanelAction::KaraokeCommit);
                    }
                } else {
                    k.set_active_syllable(idx);
                    ui.ctx().request_repaint();
                    if let Some((ns, ne)) = k.play_syllable_range(idx) {
                        action = Some(AudioPanelAction::PlayRange(TimeRangeMs {
                            start_ms: ns,
                            end_ms: ne,
                        }));
                    }
                }
            }
        }

        // Instant tooltip for [✕] / [✓] karaoke buttons + hover duration badge over syllable cells.
        let kbar_resp = if cancel_hov {
            let cancel_tip = catalog
                .get("audio-karaoke-cancel")
                .unwrap_or("Discard karaoke changes (Esc)");
            kbar_resp.on_hover_text(cancel_tip)
        } else if accept_hov {
            let accept_tip = catalog
                .get("audio-karaoke-accept")
                .unwrap_or("Accept karaoke changes (Enter)");
            kbar_resp.on_hover_text(accept_tip)
        } else {
            kbar_resp
        };
        if !cancel_hov
            && !accept_hov
            && let Some(hp) = ptr_pos
            && text_area.contains(hp)
            && let Some(&(hidx, hsrect)) =
                state.kara_syl_rects.iter().find(|&&(_, r)| r.contains(hp))
            && let Some(syl) = k.syllable(hidx)
        {
            let span_ms = (syl.end_ms - syl.start_ms).max(0);
            let dur_cs = syl.duration_cs;
            let hkey = (hidx, dur_cs, text_col, generation);
            let galley = if state.kara_hover_key == Some(hkey)
                && state.kara_hover_syl_text == syl.text
                && let Some(ref g) = state.kara_hover_galley
            {
                Arc::clone(g)
            } else {
                state.kara_hover_buf.clear();
                let _ = write!(
                    state.kara_hover_buf,
                    "{} \u{00B7} {dur_cs} cs ({span_ms} ms)",
                    syl.text
                );
                state.kara_hover_syl_text.clear();
                state.kara_hover_syl_text.push_str(syl.text);
                state
                    .last_kara_hover_badge
                    .clone_from(&state.kara_hover_buf);
                let g = ui.ctx().fonts_mut(|f| {
                    f.layout_no_wrap(
                        state.kara_hover_buf.clone(),
                        FontId::proportional(10.5),
                        text_col,
                    )
                });
                state.kara_hover_key = Some(hkey);
                state.kara_hover_galley = Some(Arc::clone(&g));
                g
            };
            let tip_pad = Vec2::new(6.0, 2.0);
            let tip_size = galley.size() + tip_pad * 2.0;
            let tx = (hsrect.center().x - tip_size.x * 0.5).clamp(
                kbar_rect.left() + 2.0,
                (kbar_rect.right() - tip_size.x - 2.0).max(kbar_rect.left() + 2.0),
            );
            let ty = (kbar_rect.top() - tip_size.y - 3.0).max(2.0);
            let tip_rect = Rect::from_min_size(Pos2::new(tx, ty), tip_size);
            let tip_painter = ui.ctx().layer_painter(egui::LayerId::new(
                egui::Order::Tooltip,
                kbar_resp.id.with("kara_syl_hover"),
            ));
            tip_painter.rect_filled(tip_rect, 3.0, with_alpha(rgba(palette.window_bg), 240));
            tip_painter.rect_stroke(
                tip_rect,
                3.0,
                Stroke::new(1.0, divider_col),
                egui::StrokeKind::Inside,
            );
            tip_painter.galley(tip_rect.min + tip_pad, galley, text_col);
        }

        if kbar_resp.clicked() {
            kbar_resp.request_focus();
        }
        let kara_active = ui.is_enabled()
            && (kbar_resp.hovered()
                || kbar_resp.has_focus()
                || kbar_resp.clicked()
                || canvas_hovered
                || canvas_has_focus
                || canvas_clicked);
        if kara_active && kbar_resp.has_focus() {
            ui.memory_mut(|m| {
                m.set_focus_lock_filter(
                    kbar_resp.id,
                    egui::EventFilter {
                        horizontal_arrows: true,
                        ..Default::default()
                    },
                );
            });
        } else if kara_active
            && canvas_has_focus
            && let Some(cid) = canvas_resp_id
        {
            ui.memory_mut(|m| {
                m.set_focus_lock_filter(
                    cid,
                    egui::EventFilter {
                        horizontal_arrows: true,
                        ..Default::default()
                    },
                );
            });
        }
        let other_wants_kb =
            ui.ctx().egui_wants_keyboard_input() && !kbar_resp.has_focus() && !canvas_has_focus;
        if kara_active && !other_wants_kb && syl_count > 0 {
            let (prev_k, next_k, join_k) = ui.input(|i| {
                let no_mod = !i.modifiers.ctrl && !i.modifiers.alt && !i.modifiers.shift;
                (
                    no_mod && i.key_pressed(egui::Key::ArrowLeft),
                    no_mod && i.key_pressed(egui::Key::ArrowRight),
                    no_mod && i.key_pressed(egui::Key::J),
                )
            });
            if join_k
                && syl_count >= 2
                && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::J))
            {
                let left = active_syl.min(syl_count - 2);
                if k.join_range(left, left + 1).is_ok() && state.auto_commit {
                    action = Some(AudioPanelAction::KaraokeCommit);
                }
            } else if prev_k
                && active_syl > 0
                && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowLeft))
            {
                let nidx = active_syl - 1;
                k.set_active_syllable(nidx);
                ui.ctx().request_repaint();
                if let Some((s, e)) = k.play_syllable_range(nidx) {
                    action = Some(AudioPanelAction::PlayRange(TimeRangeMs {
                        start_ms: s,
                        end_ms: e,
                    }));
                }
            } else if next_k
                && active_syl + 1 < syl_count
                && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowRight))
            {
                let nidx = active_syl + 1;
                k.set_active_syllable(nidx);
                ui.ctx().request_repaint();
                if let Some((s, e)) = k.play_syllable_range(nidx) {
                    action = Some(AudioPanelAction::PlayRange(TimeRangeMs {
                        start_ms: s,
                        end_ms: e,
                    }));
                }
            }
        }
    }

    if !state.karaoke_mode {
        state.kara_bar_focus = None;
        state.pending_karaoke_play = None;
    } else if action.is_none()
        && let Some(range) = state.pending_karaoke_play.take()
    {
        action = Some(AudioPanelAction::PlayRange(range));
    }

    action
}

#[derive(Clone, Copy)]
struct AudioDragSample {
    grab_off_id: egui::Id,
    local_x: f32,
    raw_ms: i64,
    threshold_ms: i64,
    shift_held: bool,
    alt_held: bool,
}

fn start_marker_or_boundary_drag(
    ui: &Ui,
    state: &mut AudioPanelState,
    timing: Option<&mut DialogueTimingController>,
    karaoke: Option<&mut KaraokeTimingController>,
    grab_off_id: egui::Id,
    origin_x: f32,
    hit: HitTarget,
) -> bool {
    match hit {
        HitTarget::SyllableBoundary(b_idx) => {
            if state.karaoke_mode
                && let Some(k) = karaoke
            {
                let snap = k.clone();
                if k.begin_drag_boundary(b_idx).is_ok() {
                    let bx = state.viewport.ms_to_x(k.boundaries_ms()[b_idx]);
                    ui.data_mut(|d| d.insert_temp(grab_off_id, origin_x - bx));
                    state.karaoke_drag_snapshot = Some(snap);
                    state.karaoke_dragging_boundary = Some(b_idx);
                    true
                } else {
                    false
                }
            } else {
                false
            }
        }
        HitTarget::StartMarker => {
            let marker_x = state.viewport.ms_to_x(state.active_selection.start_ms);
            ui.data_mut(|d| {
                d.insert_temp(grab_off_id, origin_x - marker_x);
            });
            state.dragging = Some(DragTarget::Start);
            if let Some(tc) = timing {
                tc.begin_drag(DragTarget::Start);
            }
            true
        }
        HitTarget::EndMarker => {
            let marker_x = state.viewport.ms_to_x(state.active_selection.end_ms);
            ui.data_mut(|d| {
                d.insert_temp(grab_off_id, origin_x - marker_x);
            });
            state.dragging = Some(DragTarget::End);
            if let Some(tc) = timing {
                tc.begin_drag(DragTarget::End);
            }
            true
        }
        HitTarget::SelectionBody
        | HitTarget::SyllableLabel(_)
        | HitTarget::Timeline
        | HitTarget::SecondSubStartHandle
        | HitTarget::SecondSubEndHandle => false,
    }
}

fn update_active_audio_drag(
    ui: &Ui,
    state: &mut AudioPanelState,
    markers: &TimelineMarkerIndex,
    snap_index: Option<&SnapIndex>,
    mut timing: Option<&mut DialogueTimingController>,
    karaoke: Option<&mut KaraokeTimingController>,
    sample: AudioDragSample,
) -> Option<AudioPanelAction> {
    if let Some(is_end) = state.second_sub_drag {
        if let Some((mut s, mut e)) = state.second_sub_range_ms {
            if is_end {
                e = sample.raw_ms.max(s);
            } else {
                s = sample.raw_ms.min(e);
            }
            state.second_sub_range_ms = Some((s, e));
            return Some(AudioPanelAction::SecondSubTiming {
                start_ms: s,
                end_ms: e,
                commit: false,
            });
        }
        return None;
    }
    if state.karaoke_dragging_boundary.is_some()
        && let Some(k) = karaoke
    {
        let grab_off = ui
            .data(|d| d.get_temp::<f32>(sample.grab_off_id))
            .unwrap_or(0.0);
        let drag_ms = state.viewport.x_to_ms(sample.local_x - grab_off).max(0);
        let snap = state.auto_snap_keyframes && state.draw_keyframes_karaoke && !sample.alt_held;
        let thresh = sample.threshold_ms;
        let snapped_ms = k.update_drag_boundary_shift(
            drag_ms,
            if snap { &markers.keyframes_ms } else { &[] },
            thresh,
            !snap,
            sample.shift_held,
        );
        state.active_snap_hint = if snap
            && let Some(ms) = snapped_ms
            && markers
                .snap_target(ms, thresh.max(1), true, false)
                .is_some_and(|(km, is_kf)| is_kf && km == ms)
        {
            Some(SnapHint {
                time_ms: ms,
                is_keyframe: true,
            })
        } else {
            None
        };
        return None;
    }
    let target = state.dragging?;
    let grab_off_px = if matches!(target, DragTarget::Start | DragTarget::End) {
        ui.data(|d| d.get_temp::<f32>(sample.grab_off_id))
            .unwrap_or(0.0)
    } else {
        0.0
    };
    let adj_ms = state.viewport.x_to_ms(sample.local_x - grab_off_px).max(0);
    let drag_ms = if matches!(target, DragTarget::Both { .. }) {
        sample.raw_ms
    } else {
        adj_ms
    };
    if let (Some(tc), Some(si)) = (timing.as_deref_mut(), snap_index) {
        if tc.active_drag().is_none() {
            tc.begin_drag(target);
        }
        let snap = tc.update_drag(drag_ms, sample.threshold_ms, sample.shift_held, si);
        state.active_selection = tc.selection_ms();
        state.active_snap_hint = snap_hint_from_result(snap);
        let kf_ms = (snap.source == Some(SnapSource::Keyframe)).then_some(snap.snapped_ms);
        match target {
            DragTarget::Start => {
                state.start_snapped_keyframe_ms = kf_ms;
            }
            DragTarget::End => {
                state.end_snapped_keyframe_ms = kf_ms;
            }
            DragTarget::Both { .. } => {
                if let Some(ms) = kf_ms {
                    if ms == state.active_selection.start_ms {
                        state.start_snapped_keyframe_ms = Some(ms);
                        state.end_snapped_keyframe_ms = None;
                    } else {
                        state.start_snapped_keyframe_ms = None;
                        state.end_snapped_keyframe_ms = Some(ms);
                    }
                } else {
                    state.start_snapped_keyframe_ms = None;
                    state.end_snapped_keyframe_ms = None;
                }
            }
        }
    } else {
        update_drag_without_snap_index(state, markers, timing, target, drag_ms, sample);
    }
    Some(AudioPanelAction::SelectionChanged(state.active_selection))
}

fn karaoke_boundary_rgba(_pal: &Palette) -> Rgba8 {
    // Aegisub 3.5.1 bright yellow `#FFE63B` syllable divider (`> 12:1` contrast over dark audio canvas).
    Rgba8::rgb(255, 230, 59)
}

fn karaoke_stroke_color(pal: &Palette, _spectrum_mode: bool) -> Color32 {
    rgba(karaoke_boundary_rgba(pal))
}

#[inline]
pub(crate) fn adjust_refine_cursor_on_scroll(
    prev_cursor: usize,
    delta_px: isize,
    tex_w: usize,
) -> usize {
    if prev_cursor >= tex_w || tex_w == 0 {
        return usize::MAX;
    }
    let d = delta_px.unsigned_abs();
    match delta_px.cmp(&0) {
        std::cmp::Ordering::Greater => {
            let shifted = prev_cursor.saturating_sub(d);
            if shifted >= tex_w.saturating_sub(d) {
                usize::MAX
            } else {
                shifted
            }
        }
        std::cmp::Ordering::Less => {
            let shifted = prev_cursor.saturating_add(d);
            if shifted >= tex_w {
                usize::MAX
            } else {
                shifted
            }
        }
        std::cmp::Ordering::Equal => prev_cursor,
    }
}

#[inline]
fn set_bit_range(mask: &mut [u64], start: usize, end: usize) {
    if start >= end {
        return;
    }
    let first_word = start >> 6;
    let last_word = (end - 1) >> 6;
    if first_word >= mask.len() {
        return;
    }
    let capped_last = last_word.min(mask.len() - 1);
    let start_bit = start & 63;
    let end_bit = end & 63;
    let end_mask = if end_bit == 0 {
        u64::MAX
    } else {
        (1u64 << end_bit) - 1
    };
    let start_mask = !0u64 << start_bit;
    if first_word == last_word {
        mask[first_word] |= start_mask & end_mask;
    } else {
        mask[first_word] |= start_mask;
        for w in &mut mask[(first_word + 1)..capped_last] {
            *w = u64::MAX;
        }
        if capped_last == last_word {
            mask[capped_last] |= end_mask;
        } else {
            mask[capped_last] = u64::MAX;
        }
    }
}

#[inline]
fn clear_bit_range(mask: &mut [u64], start: usize, end: usize) {
    if start >= end {
        return;
    }
    let first_word = start >> 6;
    let last_word = (end - 1) >> 6;
    if first_word >= mask.len() {
        return;
    }
    let capped_last = last_word.min(mask.len() - 1);
    let start_bit = start & 63;
    let end_bit = end & 63;
    let end_mask = if end_bit == 0 {
        u64::MAX
    } else {
        (1u64 << end_bit) - 1
    };
    let start_mask = !0u64 << start_bit;
    if first_word == last_word {
        mask[first_word] &= !(start_mask & end_mask);
    } else {
        mask[first_word] &= !start_mask;
        for w in &mut mask[(first_word + 1)..capped_last] {
            *w = 0;
        }
        if capped_last == last_word {
            mask[capped_last] &= !end_mask;
        } else {
            mask[capped_last] = 0;
        }
    }
}

#[inline]
pub(crate) fn mark_stale_ring_cols(
    mask: &mut Vec<u64>,
    any_stale: &mut bool,
    write_x: usize,
    d: usize,
    tex_w: usize,
) {
    if d == 0 || tex_w == 0 {
        return;
    }
    let words = tex_w.div_ceil(64);
    if !*any_stale || mask.len() != words {
        mask.resize(words, 0);
        mask.fill(0);
        *any_stale = true;
    }
    let clamped_d = d.min(tex_w);
    let first_w = clamped_d.min(tex_w.saturating_sub(write_x));
    let second_w = clamped_d - first_w;
    set_bit_range(mask, write_x, write_x + first_w);
    if second_w > 0 {
        set_bit_range(mask, 0, second_w);
    }
}

#[inline]
const fn viewport_scroll_ms(v: &AudioViewport) -> f64 {
    if v.scroll_ms.is_finite() {
        v.scroll_ms
    } else {
        0.0
    }
}

#[inline]
fn clamp_audio_ms(state: &AudioPanelState, ms: i64) -> i64 {
    if state.viewport.total_duration_ms > 0 {
        ms.clamp(0, state.viewport.total_duration_ms)
    } else {
        ms.max(0)
    }
}

#[inline]
fn clamp_viewport_scroll(viewport: &mut AudioViewport, duration_ms: i64) {
    let total_ms = viewport.total_duration_ms.max(duration_ms).max(1) as f64;
    let max_scroll = (total_ms - f64::from(viewport.width_px) * viewport.ms_per_px).max(0.0);
    viewport.scroll_ms = viewport.scroll_ms.clamp(0.0, max_scroll);
}

#[inline]
#[allow(clippy::cast_possible_truncation)]
fn compute_cpu_texture_uv_window(
    scroll_ms: f64,
    vis_span_ms: f64,
    tex_range: TimeRangeMs,
) -> (f32, f32) {
    let tex_start = tex_range.start_ms as f64;
    let tex_span = (tex_range.end_ms - tex_range.start_ms).max(1) as f64;
    let u0 = ((scroll_ms - tex_start) / tex_span).clamp(0.0, 1.0) as f32;
    let u1 = ((scroll_ms + vis_span_ms.max(1.0) - tex_start) / tex_span).clamp(0.0, 1.0) as f32;
    if u1 > u0 { (u0, u1) } else { (0.0, 1.0) }
}

#[allow(clippy::too_many_arguments)]
fn paint_cpu_ring_texture(
    painter: &egui::Painter,
    tex: &TextureHandle,
    rect: Rect,
    ppp: f32,
    ring_head: usize,
    tex_w: usize,
    u0_raw: f32,
    u1_raw: f32,
) {
    if ring_head == 0 || ring_head >= tex_w {
        painter.image(
            tex.id(),
            rect,
            Rect::from_min_max(Pos2::new(u0_raw, 0.0), Pos2::new(u1_raw, 1.0)),
            Color32::WHITE,
        );
        return;
    }
    let u_split = ring_head as f32 / tex_w as f32;
    let logic_split = 1.0 - u_split;
    let span_u = (u1_raw - u0_raw).max(f32::EPSILON);

    let a0 = u0_raw.max(0.0);
    let a1 = u1_raw.min(logic_split);
    if a1 > a0 {
        let sx0 = if a0 <= u0_raw {
            rect.left()
        } else {
            snap_px(rect.left() + ((a0 - u0_raw) / span_u) * rect.width(), ppp)
        };
        let sx1 = if a1 >= u1_raw {
            rect.right()
        } else {
            snap_px(rect.left() + ((a1 - u0_raw) / span_u) * rect.width(), ppp)
        };
        if sx1 > sx0 {
            painter.image(
                tex.id(),
                Rect::from_min_max(Pos2::new(sx0, rect.top()), Pos2::new(sx1, rect.bottom())),
                Rect::from_min_max(Pos2::new(a0 + u_split, 0.0), Pos2::new(a1 + u_split, 1.0)),
                Color32::WHITE,
            );
        }
    }

    let b0 = u0_raw.max(logic_split);
    let b1 = u1_raw.min(1.0);
    if b1 > b0 {
        let sx0 = if b0 <= u0_raw {
            rect.left()
        } else {
            snap_px(rect.left() + ((b0 - u0_raw) / span_u) * rect.width(), ppp)
        };
        let sx1 = if b1 >= u1_raw {
            rect.right()
        } else {
            snap_px(rect.left() + ((b1 - u0_raw) / span_u) * rect.width(), ppp)
        };
        if sx1 > sx0 {
            painter.image(
                tex.id(),
                Rect::from_min_max(Pos2::new(sx0, rect.top()), Pos2::new(sx1, rect.bottom())),
                Rect::from_min_max(
                    Pos2::new(b0 - logic_split, 0.0),
                    Pos2::new(b1 - logic_split, 1.0),
                ),
                Color32::WHITE,
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn refine_cpu_spectrum_step(
    ui: &Ui,
    state: &mut AudioPanelState,
    provider: &dyn AudioColumnProvider,
    vis: TimeRangeMs,
    tex_w: usize,
    tex_h: usize,
    sr: u32,
    palette: &Palette,
    palette_rev: u64,
    spec_floor_rgba: Rgba8,
    spectrum_cols_per_frame: usize,
) {
    let c0 = state.spectrum_refine_cursor;
    let c1 = (c0 + spectrum_cols_per_frame).min(tex_w);
    let d = c1 - c0;
    if d == 0 {
        state.spectrum_refine_cursor = usize::MAX;
        state.last_computed_columns = 0;
        return;
    }
    state.ensure_spectrum_lut(palette, palette_rev);
    let strip_total = d.saturating_mul(tex_h);
    if state.spectrum_rgba_buf.len() < strip_total {
        state.spectrum_rgba_buf.resize(strip_total, spec_floor_rgba);
    }
    let span_f = (vis.end_ms - vis.start_ms).max(1) as f64;
    #[allow(clippy::cast_possible_truncation)]
    let sub_s = vis.start_ms + ((c0 as f64 / tex_w as f64) * span_f).round() as i64;
    #[allow(clippy::cast_possible_truncation)]
    let sub_e = vis.start_ms + ((c1 as f64 / tex_w as f64) * span_f).round() as i64;
    let spec = SpectrumViewportSpec {
        width_px: d,
        height_px: tex_h,
        start_ms: sub_s,
        end_ms: sub_e.max(sub_s + 1),
        sample_rate: sr,
        v_zoom: state.v_zoom,
        freq_scale: state.spectrum_freq_scale,
    };
    let cutoff_hz = state.spectrum_cutoff_hz;
    let renderer = ensure_spectrum_renderer(
        &mut state.spectrum_renderer,
        &mut state.spectrum_renderer_fft,
        state.spectrum_quality,
    );
    renderer.set_cutoff_hz(cutoff_hz);
    if let Some((_, ref lut)) = state.spectrum_lut {
        let _trace = perf_metrics::frame_trace::span("ui.spectrum_fft");
        renderer.render_columns_range_with(
            spec,
            0..d,
            lut,
            |s0, count, buf| provider.read_mono_i16(s0, count, buf),
            &mut state.spectrum_rgba_buf[..strip_total],
        );
    }
    let ring_head = state.ring_head;
    let write_x = (ring_head + c0) % tex_w;
    write_spectrum_ring_strip(
        &state.spectrum_rgba_buf[..strip_total],
        &mut state.pixel_buf,
        state.texture.as_mut(),
        write_x,
        d,
        tex_w,
        tex_h,
    );
    if state.pixel_buf_any_stale {
        clear_stale_ring_cols(&mut state.pixel_buf_stale_cols, write_x, d, tex_w);
    }
    state.spectrum_refine_cursor = if c1 >= tex_w { usize::MAX } else { c1 };
    state.texture_uploads += 1;
    state.last_computed_columns = d;
    state.total_computed_columns += d as u64;
    if state.spectrum_refine_cursor < tex_w {
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_millis(8));
    }
}

#[inline]
pub(crate) fn clear_stale_ring_cols(mask: &mut [u64], write_x: usize, d: usize, tex_w: usize) {
    if d == 0 || tex_w == 0 || mask.is_empty() {
        return;
    }
    let clamped_d = d.min(tex_w);
    let first_w = clamped_d.min(tex_w.saturating_sub(write_x));
    let second_w = clamped_d - first_w;
    clear_bit_range(mask, write_x, write_x + first_w);
    if second_w > 0 {
        clear_bit_range(mask, 0, second_w);
    }
}

#[inline]
pub(crate) fn is_ring_col_stale(mask: &[u64], col: usize) -> bool {
    let word = col >> 6;
    mask.get(word)
        .is_some_and(|&w| (w & (1u64 << (col & 63))) != 0)
}

fn upload_spectrum_ring_strip(
    rgba_buf: &[Rgba8],
    tex: Option<&mut egui::TextureHandle>,
    write_x: usize,
    d: usize,
    tex_w: usize,
    tex_h: usize,
) {
    let Some(tex) = tex else {
        return;
    };
    if d == 0 || tex_w == 0 || tex_h == 0 {
        return;
    }
    let first_w = d.min(tex_w.saturating_sub(write_x));
    let second_w = d - first_w;
    let strip_total = d.saturating_mul(tex_h);
    if second_w == 0 {
        let pixels: Vec<Color32> = rgba_buf[..strip_total]
            .iter()
            .map(|c| Color32::from_rgb(c.r, c.g, c.b))
            .collect();
        let img = ColorImage::new([d, tex_h], pixels);
        tex.set_partial([write_x, 0], img, TextureOptions::NEAREST);
    } else {
        let mut p1 = Vec::with_capacity(first_w.saturating_mul(tex_h));
        let mut p2 = Vec::with_capacity(second_w.saturating_mul(tex_h));
        for y in 0..tex_h {
            let row = y * d;
            p1.extend(
                rgba_buf[row..(row + first_w)]
                    .iter()
                    .map(|c| Color32::from_rgb(c.r, c.g, c.b)),
            );
            p2.extend(
                rgba_buf[(row + first_w)..(row + d)]
                    .iter()
                    .map(|c| Color32::from_rgb(c.r, c.g, c.b)),
            );
        }
        tex.set_partial(
            [write_x, 0],
            ColorImage::new([first_w, tex_h], p1),
            TextureOptions::NEAREST,
        );
        tex.set_partial(
            [0, 0],
            ColorImage::new([second_w, tex_h], p2),
            TextureOptions::NEAREST,
        );
    }
}

pub(crate) fn write_spectrum_ring_strip(
    rgba_buf: &[Rgba8],
    pixel_buf: &mut [Color32],
    tex: Option<&mut egui::TextureHandle>,
    write_x: usize,
    d: usize,
    tex_w: usize,
    tex_h: usize,
) {
    if d == 0 || tex_w == 0 || tex_h == 0 {
        return;
    }
    let first_w = d.min(tex_w.saturating_sub(write_x));
    let second_w = d - first_w;
    let strip_total = d.saturating_mul(tex_h);
    let sync_buf = pixel_buf.len() == tex_w.saturating_mul(tex_h);
    if second_w == 0 {
        let pixels: Vec<Color32> = rgba_buf[..strip_total]
            .iter()
            .map(|c| Color32::from_rgb(c.r, c.g, c.b))
            .collect();
        if sync_buf {
            for (src_row, dst_row) in pixels
                .chunks_exact(d)
                .zip(pixel_buf.chunks_exact_mut(tex_w))
                .take(tex_h)
            {
                dst_row[write_x..(write_x + d)].copy_from_slice(src_row);
            }
        }
        if let Some(tex) = tex {
            let img = ColorImage::new([d, tex_h], pixels);
            tex.set_partial([write_x, 0], img, TextureOptions::NEAREST);
        }
    } else {
        let mut p1 = Vec::with_capacity(first_w.saturating_mul(tex_h));
        let mut p2 = Vec::with_capacity(second_w.saturating_mul(tex_h));
        for y in 0..tex_h {
            let row = y * d;
            p1.extend(
                rgba_buf[row..(row + first_w)]
                    .iter()
                    .map(|c| Color32::from_rgb(c.r, c.g, c.b)),
            );
            p2.extend(
                rgba_buf[(row + first_w)..(row + d)]
                    .iter()
                    .map(|c| Color32::from_rgb(c.r, c.g, c.b)),
            );
        }
        if sync_buf {
            for ((s1, s2), dst_row) in p1
                .chunks_exact(first_w)
                .zip(p2.chunks_exact(second_w))
                .zip(pixel_buf.chunks_exact_mut(tex_w))
                .take(tex_h)
            {
                dst_row[write_x..(write_x + first_w)].copy_from_slice(s1);
                dst_row[..second_w].copy_from_slice(s2);
            }
        }
        if let Some(tex) = tex {
            tex.set_partial(
                [write_x, 0],
                ColorImage::new([first_w, tex_h], p1),
                TextureOptions::NEAREST,
            );
            tex.set_partial(
                [0, 0],
                ColorImage::new([second_w, tex_h], p2),
                TextureOptions::NEAREST,
            );
        }
    }
}

pub(crate) fn update_plain_click_kf_indicators(
    state: &mut AudioPanelState,
    is_primary: bool,
    crossed: bool,
    hint: Option<SnapHint>,
) {
    let kf_ms = hint.filter(|h| h.is_keyframe).map(|h| h.time_ms);
    if is_primary {
        if crossed {
            state.start_snapped_keyframe_ms = None;
            state.end_snapped_keyframe_ms = kf_ms;
        } else {
            state.start_snapped_keyframe_ms = kf_ms;
        }
    } else if crossed {
        state.end_snapped_keyframe_ms = None;
        state.start_snapped_keyframe_ms = kf_ms;
    } else {
        state.end_snapped_keyframe_ms = kf_ms;
    }
}

fn update_drag_without_snap_index(
    state: &mut AudioPanelState,
    markers: &TimelineMarkerIndex,
    timing: Option<&mut DialogueTimingController>,
    target: DragTarget,
    drag_ms: i64,
    sample: AudioDragSample,
) {
    let total_upper = if state.viewport.total_duration_ms > 0 {
        state.viewport.total_duration_ms
    } else {
        i64::MAX
    };
    match target {
        DragTarget::Start => {
            let upper = state.active_selection.end_ms.clamp(0, total_upper);
            let clamped_drag_ms = drag_ms.clamp(0, upper);
            let (ms, mut hint) = apply_snap(clamped_drag_ms, sample.shift_held, state, markers);
            let final_start = ms.clamp(0, upper);
            if final_start != ms {
                hint = None;
            }
            state.active_snap_hint = hint;
            state.start_snapped_keyframe_ms = hint.filter(|h| h.is_keyframe).map(|h| h.time_ms);
            state.active_selection.start_ms = final_start;
        }
        DragTarget::End => {
            let lo = state.active_selection.start_ms.clamp(0, total_upper);
            let hi = total_upper.max(lo);
            let clamped_drag_ms = drag_ms.clamp(lo, hi);
            let (ms, mut hint) = apply_snap(clamped_drag_ms, sample.shift_held, state, markers);
            let final_end = ms.clamp(lo, hi);
            if final_end != ms {
                hint = None;
            }
            state.active_snap_hint = hint;
            state.end_snapped_keyframe_ms = hint.filter(|h| h.is_keyframe).map(|h| h.time_ms);
            state.active_selection.end_ms = final_end;
        }
        DragTarget::Both { anchor_offset_ms } => {
            let cur_start = state.active_selection.start_ms.clamp(0, total_upper);
            let cur_end = state.active_selection.end_ms.clamp(cur_start, total_upper);
            let dur = (cur_end - cur_start).max(0);
            let max_start = total_upper.saturating_sub(dur);
            let wanted_start = sample
                .raw_ms
                .clamp(0, total_upper)
                .saturating_sub(anchor_offset_ms)
                .clamp(0, max_start);
            let (snapped_start, mut hint) =
                apply_snap(wanted_start, sample.shift_held, state, markers);
            let final_start = snapped_start.clamp(0, max_start);
            if final_start != snapped_start {
                hint = None;
            }
            state.active_snap_hint = hint;
            state.start_snapped_keyframe_ms = hint.filter(|h| h.is_keyframe).map(|h| h.time_ms);
            state.end_snapped_keyframe_ms = None;
            state.active_selection.start_ms = final_start;
            state.active_selection.end_ms = final_start.saturating_add(dur);
        }
    }
    if let Some(tc) = timing {
        tc.set_uncommitted_selection(
            state.active_selection.start_ms,
            state.active_selection.end_ms,
        );
        state.active_selection = tc.selection_ms();
    }
}

fn finalize_audio_drag(
    state: &mut AudioPanelState,
    timing: Option<&mut DialogueTimingController>,
    karaoke: Option<&mut KaraokeTimingController>,
) -> Option<AudioPanelAction> {
    state.active_snap_hint = None;
    state.second_sub_drag_orig = None;
    state.drag_pointer_down_seen = false;
    if state.second_sub_drag.take().is_some() {
        return state.second_sub_range_ms.map(|(start_ms, end_ms)| {
            AudioPanelAction::SecondSubTiming {
                start_ms,
                end_ms,
                commit: true,
            }
        });
    }
    let mut out = None;
    if state.karaoke_dragging_boundary.take().is_some()
        && let Some(k) = karaoke
    {
        state.karaoke_drag_snapshot = None;
        k.end_drag_boundary();
        if state.auto_commit {
            out = Some(AudioPanelAction::KaraokeCommit);
        }
    } else {
        state.karaoke_drag_snapshot = None;
    }
    let had_marker_drag = state.dragging.take().is_some();
    if had_marker_drag {
        if let Some(tc) = timing {
            let sel = tc.selection_ms();
            tc.set_uncommitted_selection(sel.start_ms, sel.end_ms);
            state.active_selection = tc.selection_ms();
        }
        out = Some(AudioPanelAction::SelectionChanged(state.active_selection));
    }
    out
}

fn push_indexing_shimmer_mesh(
    shapes: &mut Vec<Shape>,
    rect: Rect,
    time_sec: f64,
    palette: &Palette,
) {
    const SEGMENTS: usize = 12;
    if !rect.is_finite() || rect.width() <= 0.5 || rect.height() <= 0.5 {
        return;
    }
    let mut mesh = egui::Mesh::default();
    mesh.vertices.reserve((SEGMENTS + 1) * 2);
    mesh.indices.reserve(SEGMENTS * 6);
    let uv = egui::epaint::WHITE_UV;
    let safe_t = if time_sec.is_finite() { time_sec } else { 0.0 };
    #[allow(clippy::cast_possible_truncation)]
    let wave_pos = ((safe_t * 1.15).fract() as f32) * 1.4 - 0.2;

    let stop0 = blend_color(
        rgba(palette.audio_bg),
        rgba(palette.audio_line_boundary),
        0.45,
    );
    let stop1 = rgba(palette.audio_line_boundary);
    let stop2 = rgba(palette.overlay_handle);
    let stop3 = blend_color(stop2, rgba(palette.audio_play_cursor), 0.55);
    let crest = rgba(palette.audio_play_cursor);

    for i in 0..=SEGMENTS {
        let u = (i as f32) / (SEGMENTS as f32);
        let x = rect.left() + u * rect.width();
        let base = if u < 0.42 {
            blend_color(stop0, stop1, u / 0.42)
        } else if u < 0.85 {
            blend_color(stop1, stop2, (u - 0.42) / 0.43)
        } else {
            blend_color(stop2, stop3, (u - 0.85) / 0.15)
        };
        let d = ((u - wave_pos) / 0.18).abs();
        let shimmer = if d < 1.0 {
            0.5 + 0.5 * (d * std::f32::consts::PI).cos()
        } else {
            0.0
        };
        let top_col = blend_color(base, crest, (shimmer * 0.72 + 0.12).clamp(0.0, 1.0));
        let bot_col = blend_color(base, crest, (shimmer * 0.48).clamp(0.0, 1.0));
        #[allow(clippy::cast_possible_truncation)]
        let idx = (i * 2) as u32;
        mesh.vertices.push(egui::epaint::Vertex {
            pos: Pos2::new(x, rect.top()),
            uv,
            color: top_col,
        });
        mesh.vertices.push(egui::epaint::Vertex {
            pos: Pos2::new(x, rect.bottom()),
            uv,
            color: bot_col,
        });
        if i > 0 {
            let p = idx - 2;
            mesh.indices
                .extend_from_slice(&[p, idx, p + 1, p + 1, idx, idx + 1]);
        }
    }
    shapes.push(Shape::Mesh(Arc::new(mesh)));
}

#[cfg(test)]
mod tests;
