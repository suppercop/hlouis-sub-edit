//! Pure-Rust scene-cut / keyframe detector on Y8 and 10-bit/12-bit luma planes.
//!
//! Replaces `VapourSynth` WWXD and Xvid `SCXvid` (`src/video_provider_ffmpegsource.cpp` /
//! `libaegisub/common/keyframe.cpp` workflow in Aegisub 3.5.1) with zero native C dependencies
//! and zero per-frame heap allocations in the hot path.
//!
//! Supports three detection modes:
//! - [`DetectionMode::Wwxd`]: fast luma SAD + 64-bin histogram L1 difference with adaptive rolling
//!   threshold, 1–2 frame flash suppression, and fade rejection.
//! - [`DetectionMode::Hybrid`]: sparse motion checks on abrupt changes, with adjacent-frame
//!   confirmation to distinguish cuts from motion, fades and short effects.
//! - [`DetectionMode::ScxvidBlockSad`]: macroblock motion-compensated SAD vs intra-block variance
//!   (modelled on Xvid's 2-pass keyframe decision / `SCXvid`).
//!
//! Output frame indices (`Vec<u32>`) plug directly into [`keyframes::write_aegisub_keyframes`] and
//! [`keyframes::write_plain_keyframes`].

#![deny(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

mod kernels;
mod simd;

use kernels::{
    HIST_BINS, PlaneTargets, copy_tight_u8, copy_tight_u16, downscale_4x4_u8, downscale_4x4_u16,
    normalized_hist_diff, scxvid_intra_block_ratio,
};
use std::sync::atomic::{AtomicBool, Ordering};
use thiserror::Error;

/// Errors returned by [`SceneDetector`].
#[derive(Debug, Error, PartialEq, Eq)]
pub enum SceneDetectError {
    /// Width or height was zero.
    #[error("invalid frame dimensions: {width}x{height}")]
    InvalidDimensions { width: usize, height: usize },
    /// Row stride was smaller than frame width.
    #[error("invalid stride {stride} for width {width}")]
    InvalidStride { stride: usize, width: usize },
    /// Input luma plane slice was too short for the given height and stride.
    #[error("luma plane too short: got {actual} samples, need at least {required}")]
    BufferTooShort { actual: usize, required: usize },
    /// High-bit-depth luma `bit_depth` was outside `8..=16`.
    #[error("invalid luma bit depth {bit_depth} (expected 8..=16)")]
    InvalidBitDepth { bit_depth: u8 },
    /// Frame dimensions changed mid-stream without calling [`SceneDetector::reset`].
    #[error("frame dimensions changed from {expected_w}x{expected_h} to {actual_w}x{actual_h}")]
    DimensionMismatch {
        expected_w: usize,
        expected_h: usize,
        actual_w: usize,
        actual_h: usize,
    },
    /// Processing was cancelled via the supplied [`AtomicBool`].
    #[error("scene detection cancelled at frame {frame}")]
    Cancelled { frame: u32 },
}

/// Detection algorithm variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetectionMode {
    /// Faithful WWXD-style luma SAD + histogram difference with adaptive rolling baseline
    /// and 1–2 frame flash suppression.
    Wwxd,
    /// `SCXvid`-style macroblock motion-compensated SAD vs intra-block deviation.
    ScxvidBlockSad,
    /// Motion-verified changes isolated from neighboring frame and animation-cel motion.
    Hybrid,
}

/// Configuration for [`SceneDetector`].
#[derive(Debug, Clone, Copy)]
pub struct SceneDetectConfig {
    /// Algorithm to run.
    pub mode: DetectionMode,
    /// Downscale input luma plane by 4× in each axis (16:1 pixel reduction) using a 4×4 box filter
    /// before computing metrics. Strongly recommended for 1080p+ video.
    pub quarter_res: bool,
    /// Normalized pixel-SAD threshold in `0.0..=1.0` (default `0.14`, ~36/255 average luma shift).
    pub sad_threshold: f32,
    /// Normalized L1 histogram difference threshold in `0.0..=2.0` (default `0.45`).
    pub hist_threshold: f32,
    /// Minimum adaptive ratio over recent rolling SAD mean (default `2.5`).
    pub adaptive_ratio: f32,
    /// Minimum frames between consecutive scene cuts (default `6`, avoids double-triggers).
    pub min_scene_len: u32,
    /// Enable 1–2 frame flash suppression (delays cut confirmation by up to 2 frames so brief
    /// camera flashes returning to the previous scene do not emit false keyframes).
    pub suppress_flashes: bool,
    /// For motion-aware modes, fraction of macroblocks preferring intra over
    /// motion-compensated inter prediction required to trigger a cut (default `0.55`).
    pub scxvid_intra_ratio: f32,
}

impl Default for SceneDetectConfig {
    fn default() -> Self {
        Self::wwxd()
    }
}

impl SceneDetectConfig {
    /// Returns the default WWXD-style configuration (quarter-res, flash suppression enabled).
    #[must_use]
    pub const fn wwxd() -> Self {
        Self {
            mode: DetectionMode::Wwxd,
            quarter_res: true,
            sad_threshold: 0.14,
            hist_threshold: 0.45,
            adaptive_ratio: 2.5,
            min_scene_len: 6,
            suppress_flashes: true,
            scxvid_intra_ratio: 0.55,
        }
    }

    /// Subtitle timing preset: allow short shots and low-contrast cuts only when supported
    /// by motion-compensated blocks and a sharp temporal peak.
    #[must_use]
    pub const fn hybrid() -> Self {
        Self {
            mode: DetectionMode::Hybrid,
            sad_threshold: 0.055,
            hist_threshold: 0.275,
            scxvid_intra_ratio: 0.33,
            min_scene_len: 3,
            ..Self::wwxd()
        }
    }

    /// Returns the default `SCXvid`-style macroblock configuration.
    #[must_use]
    pub const fn scxvid() -> Self {
        Self {
            mode: DetectionMode::ScxvidBlockSad,
            ..Self::wwxd()
        }
    }
}

/// Per-frame metric snapshot returned by [`SceneDetector::push_frame`].
#[derive(Debug, Clone, Copy)]
pub struct FrameMetrics {
    /// 0-based index of the pushed frame.
    pub frame_index: u32,
    /// Normalized pixel SAD (`0.0..=1.0`) against the previous frame.
    pub sad_norm: f32,
    /// Normalized 64-bin histogram L1 distance (`0.0..=2.0`) against the previous frame.
    pub hist_diff: f32,
    /// Fraction of intra-preferred blocks when motion was checked, else `0.0`.
    pub intra_ratio: f32,
    /// Confirmed keyframe emitted on this step (may lag `frame_index` by 1–2 frames when flash
    /// suppression is enabled).
    pub confirmed_keyframe: Option<u32>,
}

/// Sink trait for feeding progressive luma frames (Y8, 10/12/16-bit Y, or pre-downscaled Y8)
/// into a scene detector without coupling callers to concrete buffer management.
pub trait SceneFrameFeed {
    /// Feeds one 8-bit luma (`Y8`) frame.
    fn feed_y8(
        &mut self,
        y_plane: &[u8],
        width: usize,
        height: usize,
        stride: usize,
    ) -> Result<FrameMetrics, SceneDetectError>;

    /// Feeds one high-bit-depth (`8..=16`-bit `u16`) luma frame.
    fn feed_y16(
        &mut self,
        y_plane: &[u16],
        width: usize,
        height: usize,
        stride: usize,
        bit_depth: u8,
    ) -> Result<FrameMetrics, SceneDetectError>;

    /// Feeds one pre-downscaled 8-bit luma (`Y8`) frame directly at working resolution,
    /// bypassing the internal 4×4 box-filter downscale.
    fn feed_downscaled_y8(
        &mut self,
        y_plane: &[u8],
        width: usize,
        height: usize,
        stride: usize,
    ) -> Result<FrameMetrics, SceneDetectError>;

    /// Finalizes the stream, flushing any trailing candidate, and returns all keyframes.
    fn finish_stream(&mut self) -> &[u32];
}

const ROLLING_WINDOW: usize = 16;
// Low-contrast transitions must stand out on both sides of the boundary.
const PREVIOUS_CEL_RATIO: f32 = 0.5;
const NEXT_FRAME_RATIO: f32 = 0.4;
const ACTION_CEL_RATIO: f32 = 0.6;
const INITIAL_KEYFRAME_CAP: usize = 512;

/// Streaming pure-Rust scene-cut detector.
///
/// Reuses all internal plane buffers and keyframe storage across frames so steady-state
/// `push_frame`, `push_frame_u16`, and `push_downscaled_frame` perform zero heap allocations.
pub struct SceneDetector {
    config: SceneDetectConfig,
    src_w: usize,
    src_h: usize,
    work_w: usize,
    work_h: usize,
    /// Triple-buffered working planes: `cur_plane` holds latest, `prev_plane` holds `t-1`,
    /// `anchor_plane` holds the pre-candidate reference frame (for 1–2 frame flash suppression).
    cur_plane: Vec<u8>,
    prev_plane: Vec<u8>,
    anchor_plane: Vec<u8>,
    cur_hist: [u32; HIST_BINS],
    prev_hist: [u32; HIST_BINS],
    anchor_hist: [u32; HIST_BINS],
    rolling_sad: [f32; ROLLING_WINDOW],
    rolling_pos: usize,
    rolling_len: usize,
    frame_count: u32,
    last_keyframe: u32,
    pending_candidate: Option<u32>,
    pending_age: u8,
    pending_sad: f32,
    pending_hard_hist: f32,
    pending_step_limit: f32,
    keyframes: Vec<u32>,
    has_prev: bool,
    has_full_src: bool,
    last_frame_idx: Option<u32>,
    gap_seen: bool,
}

impl SceneDetector {
    /// Creates a new streaming detector with the given configuration.
    #[must_use]
    pub fn new(config: SceneDetectConfig) -> Self {
        Self {
            config,
            src_w: 0,
            src_h: 0,
            work_w: 0,
            work_h: 0,
            cur_plane: Vec::new(),
            prev_plane: Vec::new(),
            anchor_plane: Vec::new(),
            cur_hist: [0; HIST_BINS],
            prev_hist: [0; HIST_BINS],
            anchor_hist: [0; HIST_BINS],
            rolling_sad: [0.0; ROLLING_WINDOW],
            rolling_pos: 0,
            rolling_len: 0,
            frame_count: 0,
            last_keyframe: 0,
            pending_candidate: None,
            pending_age: 0,
            pending_sad: 0.0,
            pending_hard_hist: 0.0,
            pending_step_limit: 0.0,
            keyframes: Vec::with_capacity(INITIAL_KEYFRAME_CAP),
            has_prev: false,
            has_full_src: false,
            last_frame_idx: None,
            gap_seen: false,
        }
    }

    /// Returns the detector configuration.
    #[must_use]
    pub const fn config(&self) -> SceneDetectConfig {
        self.config
    }

    /// Returns the number of frames pushed so far.
    #[must_use]
    pub const fn frame_count(&self) -> u32 {
        self.frame_count
    }

    /// Returns `true` if any discontinuity / dropped frame was observed between explicit
    /// `frame_index` pushes.
    #[must_use]
    pub const fn gap_seen(&self) -> bool {
        self.gap_seen
    }

    /// Resets detector state while retaining allocated plane and keyframe buffers.
    pub fn reset(&mut self) {
        self.src_w = 0;
        self.src_h = 0;
        self.work_w = 0;
        self.work_h = 0;
        self.cur_hist = [0; HIST_BINS];
        self.prev_hist = [0; HIST_BINS];
        self.anchor_hist = [0; HIST_BINS];
        self.rolling_sad = [0.0; ROLLING_WINDOW];
        self.rolling_pos = 0;
        self.rolling_len = 0;
        self.frame_count = 0;
        self.last_keyframe = 0;
        self.pending_candidate = None;
        self.pending_age = 0;
        self.keyframes.clear();
        self.has_prev = false;
        self.has_full_src = false;
        self.last_frame_idx = None;
        self.gap_seen = false;
    }

    /// Pushes one Y8 luma frame (`width` × `height`, row stride `stride` bytes).
    ///
    /// # Errors
    /// Returns [`SceneDetectError`] if dimensions/stride/buffer length are invalid or if
    /// dimensions change mid-stream.
    pub fn push_frame(
        &mut self,
        y_plane: &[u8],
        width: usize,
        height: usize,
        stride: usize,
    ) -> Result<FrameMetrics, SceneDetectError> {
        self.push_frame_at(self.frame_count, y_plane, width, height, stride)
    }

    /// Pushes one Y8 luma frame tagged with its explicit stream `frame_index`.
    ///
    /// # Errors
    /// Returns [`SceneDetectError`] if dimensions/stride/buffer length are invalid or if
    /// dimensions change mid-stream.
    pub fn push_frame_at(
        &mut self,
        frame_index: u32,
        y_plane: &[u8],
        width: usize,
        height: usize,
        stride: usize,
    ) -> Result<FrameMetrics, SceneDetectError> {
        validate_frame(y_plane.len(), width, height, stride)?;
        self.check_or_init_dimensions(width, height, self.config.quarter_res)?;

        let (is_first, had_gap) = self.record_frame_position(frame_index);
        let compute_sad = !is_first && !had_gap;
        let (sad_norm, back_sad) =
            self.rotate_and_fill_u8(y_plane, width, height, stride, compute_sad, true);
        Ok(self.finalize_frame(frame_index, is_first, had_gap, sad_norm, back_sad))
    }

    /// Pushes one pre-downscaled Y8 luma frame directly at working resolution (`width` × `height`,
    /// row stride `stride` bytes), bypassing the internal 4×4 box filter even when
    /// [`SceneDetectConfig::quarter_res`] is `true`.
    ///
    /// # Errors
    /// Returns [`SceneDetectError`] if dimensions/stride/buffer length are invalid or if
    /// working dimensions change mid-stream.
    pub fn push_downscaled_frame(
        &mut self,
        y_plane: &[u8],
        width: usize,
        height: usize,
        stride: usize,
    ) -> Result<FrameMetrics, SceneDetectError> {
        self.push_downscaled_frame_at(self.frame_count, y_plane, width, height, stride)
    }

    /// Pushes one pre-downscaled Y8 luma frame tagged with its explicit stream `frame_index`.
    ///
    /// # Errors
    /// Returns [`SceneDetectError`] if dimensions/stride/buffer length are invalid or if
    /// working dimensions change mid-stream.
    pub fn push_downscaled_frame_at(
        &mut self,
        frame_index: u32,
        y_plane: &[u8],
        width: usize,
        height: usize,
        stride: usize,
    ) -> Result<FrameMetrics, SceneDetectError> {
        validate_frame(y_plane.len(), width, height, stride)?;
        if !self.has_prev {
            self.init_dimensions(width, height, false);
        } else if width != self.work_w || height != self.work_h {
            return Err(SceneDetectError::DimensionMismatch {
                expected_w: self.work_w,
                expected_h: self.work_h,
                actual_w: width,
                actual_h: height,
            });
        }

        let (is_first, had_gap) = self.record_frame_position(frame_index);
        let compute_sad = !is_first && !had_gap;
        let (sad_norm, back_sad) =
            self.rotate_and_fill_u8(y_plane, width, height, stride, compute_sad, false);
        Ok(self.finalize_frame(frame_index, is_first, had_gap, sad_norm, back_sad))
    }

    /// Pushes one 8-bit to 16-bit (`u16`) luma frame (`width` × `height`, row stride `stride`
    /// in `u16` elements, `bit_depth` in `8..=16`, typically `10` or `12`).
    ///
    /// Downscales and shifts samples directly into the working plane with zero intermediate
    /// full-resolution scratch buffers and zero steady-state heap allocations.
    ///
    /// # Errors
    /// Returns [`SceneDetectError`] if `bit_depth` is outside `8..=16`, dimensions/stride/buffer
    /// length are invalid, or dimensions change mid-stream.
    pub fn push_frame_u16(
        &mut self,
        y_plane: &[u16],
        width: usize,
        height: usize,
        stride: usize,
        bit_depth: u8,
    ) -> Result<FrameMetrics, SceneDetectError> {
        self.push_frame_u16_at(self.frame_count, y_plane, width, height, stride, bit_depth)
    }

    /// Pushes one `u16` luma frame tagged with its explicit stream `frame_index`.
    ///
    /// # Errors
    /// Returns [`SceneDetectError`] if `bit_depth` is outside `8..=16`, dimensions/stride/buffer
    /// length are invalid, or dimensions change mid-stream.
    pub fn push_frame_u16_at(
        &mut self,
        frame_index: u32,
        y_plane: &[u16],
        width: usize,
        height: usize,
        stride: usize,
        bit_depth: u8,
    ) -> Result<FrameMetrics, SceneDetectError> {
        if !(8..=16).contains(&bit_depth) {
            return Err(SceneDetectError::InvalidBitDepth { bit_depth });
        }
        validate_frame(y_plane.len(), width, height, stride)?;
        self.check_or_init_dimensions(width, height, self.config.quarter_res)?;

        let (is_first, had_gap) = self.record_frame_position(frame_index);
        let compute_sad = !is_first && !had_gap;
        let shift = bit_depth - 8;
        let (sad_norm, back_sad) =
            self.rotate_and_fill_u16(y_plane, width, height, stride, shift, compute_sad);
        Ok(self.finalize_frame(frame_index, is_first, had_gap, sad_norm, back_sad))
    }

    /// Finalizes the stream, flushing any unconfirmed trailing candidate, and returns all
    /// detected keyframe numbers. Idempotent on repeated calls.
    pub fn finish(&mut self) -> &[u32] {
        if let Some(cand) = self.pending_candidate.take() {
            self.pending_age = 0;
            if cand.saturating_sub(self.last_keyframe) >= self.config.min_scene_len {
                self.keyframes.push(cand);
                self.last_keyframe = cand;
                self.reset_rolling_sad();
            }
        }
        &self.keyframes
    }

    /// Returns all currently confirmed keyframe indices.
    #[must_use]
    pub fn keyframes(&self) -> &[u32] {
        &self.keyframes
    }

    /// Formats all keyframes (including any qualified trailing pending candidate) as an Aegisub
    /// `# keyframe format v1` string via the `keyframes` crate.
    #[must_use]
    pub fn to_aegisub_keyframes(&self, fps: Option<f64>) -> String {
        if let Some(cand) = self.qualified_pending_candidate() {
            let mut kfs = Vec::with_capacity(self.keyframes.len() + 1);
            kfs.extend_from_slice(&self.keyframes);
            kfs.push(cand);
            return keyframes::write_aegisub_keyframes(&kfs, fps);
        }
        keyframes::write_aegisub_keyframes(&self.keyframes, fps)
    }

    /// Formats all keyframes (including any qualified trailing pending candidate) as a plain
    /// one-frame-per-line list (Lavf / WWXD-compatible) via the `keyframes` crate.
    #[must_use]
    pub fn to_plain_keyframes(&self) -> String {
        if let Some(cand) = self.qualified_pending_candidate() {
            let mut kfs = Vec::with_capacity(self.keyframes.len() + 1);
            kfs.extend_from_slice(&self.keyframes);
            kfs.push(cand);
            return keyframes::write_plain_keyframes(&kfs);
        }
        keyframes::write_plain_keyframes(&self.keyframes)
    }

    /// Convenience driver for worker threads: iterates over a frame source with cooperative
    /// cancellation (`cancel`) and progress reporting (`on_progress(frame_index)`).
    ///
    /// # Errors
    /// Returns [`SceneDetectError::Cancelled`] if `cancel` is set, or any frame validation error.
    pub fn process_stream<'a, I, F>(
        &mut self,
        frames: I,
        width: usize,
        height: usize,
        stride: usize,
        cancel: &AtomicBool,
        mut on_progress: F,
    ) -> Result<Vec<u32>, SceneDetectError>
    where
        I: IntoIterator<Item = &'a [u8]>,
        F: FnMut(u32),
    {
        for plane in frames {
            if cancel.load(Ordering::Relaxed) {
                return Err(SceneDetectError::Cancelled {
                    frame: self.frame_count,
                });
            }
            let metrics = self.push_frame(plane, width, height, stride)?;
            on_progress(metrics.frame_index);
        }
        Ok(self.finish().to_vec())
    }

    #[inline]
    const fn need_hist(&self) -> bool {
        !matches!(self.config.mode, DetectionMode::ScxvidBlockSad) || self.config.suppress_flashes
    }

    #[inline]
    fn qualified_pending_candidate(&self) -> Option<u32> {
        self.pending_candidate
            .filter(|&cand| cand.saturating_sub(self.last_keyframe) >= self.config.min_scene_len)
    }

    fn record_frame_position(&mut self, frame_index: u32) -> (bool, bool) {
        let is_first = !self.has_prev;
        let had_gap = self
            .last_frame_idx
            .is_some_and(|prev| frame_index != prev.saturating_add(1));
        if had_gap {
            self.gap_seen = true;
            self.pending_candidate = None;
            self.pending_age = 0;
            if frame_index < self.last_keyframe {
                self.keyframes.retain(|&k| k < frame_index || k == 0);
                self.last_keyframe = self.keyframes.last().copied().unwrap_or(0);
            }
            self.reset_rolling_sad();
        }
        self.frame_count = self.frame_count.saturating_add(1);
        self.has_prev = true;
        self.last_frame_idx = Some(frame_index);
        (is_first, had_gap)
    }

    fn check_or_init_dimensions(
        &mut self,
        width: usize,
        height: usize,
        allow_quarter_res: bool,
    ) -> Result<(), SceneDetectError> {
        let (req_work_w, req_work_h) = if allow_quarter_res && width >= 8 && height >= 8 {
            (width.div_ceil(4), height.div_ceil(4))
        } else {
            (width, height)
        };
        if !self.has_prev {
            self.init_dimensions(width, height, allow_quarter_res);
            self.has_full_src = true;
            Ok(())
        } else if self.has_full_src {
            if width != self.src_w || height != self.src_h {
                Err(SceneDetectError::DimensionMismatch {
                    expected_w: self.src_w,
                    expected_h: self.src_h,
                    actual_w: width,
                    actual_h: height,
                })
            } else {
                Ok(())
            }
        } else if req_work_w != self.work_w || req_work_h != self.work_h {
            Err(SceneDetectError::DimensionMismatch {
                expected_w: self.work_w,
                expected_h: self.work_h,
                actual_w: req_work_w,
                actual_h: req_work_h,
            })
        } else {
            self.src_w = width;
            self.src_h = height;
            self.has_full_src = true;
            Ok(())
        }
    }

    fn init_dimensions(&mut self, width: usize, height: usize, allow_quarter_res: bool) {
        self.src_w = width;
        self.src_h = height;
        if allow_quarter_res && width >= 8 && height >= 8 {
            self.work_w = width.div_ceil(4);
            self.work_h = height.div_ceil(4);
        } else {
            self.work_w = width;
            self.work_h = height;
        }
        let n = self.work_w * self.work_h;
        self.cur_plane.resize(n, 0);
        self.prev_plane.resize(n, 0);
        self.anchor_plane.resize(n, 0);
    }

    #[inline]
    fn rotate_planes(&mut self) {
        // Only preserve `prev_plane` into `anchor_plane` on the frame immediately following a new
        // flash candidate (`pending_age == 0`). In steady state (`pending_candidate.is_none()`)
        // or on the 2nd confirmation frame (`pending_age == 1`), only ping-pong `prev_plane` <->
        // `cur_plane` so steady-state processing stays in a 2-plane working set instead of 3.
        if self.pending_candidate.is_some() && self.pending_age == 0 {
            std::mem::swap(&mut self.anchor_plane, &mut self.prev_plane);
            std::mem::swap(&mut self.prev_plane, &mut self.cur_plane);
            self.anchor_hist = self.prev_hist;
            self.prev_hist = self.cur_hist;
        } else {
            std::mem::swap(&mut self.prev_plane, &mut self.cur_plane);
            self.prev_hist = self.cur_hist;
        }
    }

    fn rotate_and_fill_u8(
        &mut self,
        y_plane: &[u8],
        width: usize,
        height: usize,
        stride: usize,
        compute_sad: bool,
        allow_quarter_res: bool,
    ) -> (f32, f32) {
        self.rotate_planes();

        let compute_anchor = compute_sad && self.pending_candidate.is_some();
        let need_hist = self.need_hist();
        let targets = PlaneTargets {
            dst: &mut self.cur_plane,
            prev: compute_sad.then_some(self.prev_plane.as_slice()),
            anchor: compute_anchor.then_some(self.anchor_plane.as_slice()),
            hist: need_hist.then_some(&mut self.cur_hist),
        };

        if allow_quarter_res && self.config.quarter_res && width >= 8 && height >= 8 {
            if need_hist {
                downscale_4x4_u8::<true>(y_plane, width, height, stride, targets)
            } else {
                downscale_4x4_u8::<false>(y_plane, width, height, stride, targets)
            }
        } else if need_hist {
            copy_tight_u8::<true>(y_plane, width, height, stride, targets)
        } else {
            copy_tight_u8::<false>(y_plane, width, height, stride, targets)
        }
    }

    fn rotate_and_fill_u16(
        &mut self,
        y_plane: &[u16],
        width: usize,
        height: usize,
        stride: usize,
        shift: u8,
        compute_sad: bool,
    ) -> (f32, f32) {
        self.rotate_planes();

        let compute_anchor = compute_sad && self.pending_candidate.is_some();
        let need_hist = self.need_hist();
        let targets = PlaneTargets {
            dst: &mut self.cur_plane,
            prev: compute_sad.then_some(self.prev_plane.as_slice()),
            anchor: compute_anchor.then_some(self.anchor_plane.as_slice()),
            hist: need_hist.then_some(&mut self.cur_hist),
        };

        if self.config.quarter_res && width >= 8 && height >= 8 {
            downscale_4x4_u16(y_plane, width, height, stride, shift, targets)
        } else {
            copy_tight_u16(y_plane, width, height, stride, shift, targets)
        }
    }

    fn finalize_frame(
        &mut self,
        frame_idx: u32,
        is_first: bool,
        had_gap: bool,
        sad_norm: f32,
        back_sad: f32,
    ) -> FrameMetrics {
        // Frame 0 (or the first pushed frame / first frame after a non-contiguous gap) has no
        // reliable prior baseline to diff against.
        if is_first || had_gap {
            let confirmed = if is_first {
                let c = (frame_idx == 0).then(|| {
                    self.keyframes.push(0);
                    self.last_keyframe = 0;
                    0
                });
                if c.is_none() {
                    self.last_keyframe = frame_idx;
                }
                c
            } else if frame_idx == 0 && self.keyframes.first() != Some(&0) {
                self.keyframes.insert(0, 0);
                self.last_keyframe = 0;
                Some(0)
            } else {
                None
            };
            return FrameMetrics {
                frame_index: frame_idx,
                sad_norm: 0.0,
                hist_diff: 0.0,
                intra_ratio: 0.0,
                confirmed_keyframe: confirmed,
            };
        }

        let need_hist = self.need_hist();
        let num_px = self.work_w * self.work_h;
        let hist_diff = if need_hist {
            normalized_hist_diff(&self.cur_hist, &self.prev_hist, num_px)
        } else {
            0.0
        };

        let intra_ratio = match self.config.mode {
            DetectionMode::Wwxd => 0.0,
            DetectionMode::Hybrid
                if sad_norm < self.config.sad_threshold
                    || (hist_diff < self.config.hist_threshold && sad_norm < 0.35) =>
            {
                0.0
            }
            DetectionMode::ScxvidBlockSad | DetectionMode::Hybrid => scxvid_intra_block_ratio(
                &self.cur_plane,
                &self.prev_plane,
                self.work_w,
                self.work_h,
            ),
        };

        let mut confirmed_keyframe = None;
        if self.resolve_pending_candidate(
            sad_norm,
            back_sad,
            num_px,
            need_hist,
            &mut confirmed_keyframe,
        ) {
            return FrameMetrics {
                frame_index: frame_idx,
                sad_norm,
                hist_diff,
                intra_ratio,
                confirmed_keyframe: None,
            };
        }

        let baseline = self.rolling_baseline();
        let is_candidate = self.evaluate_cut(sad_norm, hist_diff, intra_ratio, baseline, frame_idx);

        if is_candidate {
            if self.config.suppress_flashes {
                self.begin_pending(frame_idx, sad_norm, hist_diff, intra_ratio);
            } else {
                self.keyframes.push(frame_idx);
                self.last_keyframe = frame_idx;
                if confirmed_keyframe.is_none() {
                    confirmed_keyframe = Some(frame_idx);
                }
                self.reset_rolling_sad();
            }
        } else if frame_idx.saturating_sub(self.last_keyframe) >= self.config.min_scene_len {
            self.push_rolling_sad(sad_norm);
        }

        FrameMetrics {
            frame_index: frame_idx,
            sad_norm,
            hist_diff,
            intra_ratio,
            confirmed_keyframe,
        }
    }

    fn begin_pending(&mut self, frame_idx: u32, sad_norm: f32, hist_diff: f32, intra_ratio: f32) {
        self.pending_candidate = Some(frame_idx);
        self.pending_sad = sad_norm;
        self.pending_hard_hist = if self.hard_change(sad_norm, hist_diff, intra_ratio) {
            hist_diff
        } else {
            0.0
        };
        // A WWXD-scale change can cut directly into camera movement
        // from a quiet cel; do not relax both sides of a moving shot.
        let wwxd = SceneDetectConfig::wwxd();
        let action = self.pending_hard_hist == 0.0
            && self.recent_peak() <= sad_norm * NEXT_FRAME_RATIO
            && sad_norm >= wwxd.sad_threshold
            && (hist_diff >= wwxd.hist_threshold * 0.75 || sad_norm >= wwxd.sad_threshold * 2.5);
        self.pending_step_limit = sad_norm
            * if action {
                ACTION_CEL_RATIO
            } else {
                NEXT_FRAME_RATIO
            };
        self.pending_age = 0;
    }

    /// Returns `true` if `finalize_frame` should return early without evaluating a new cut
    /// (either a 1–2 frame flash was suppressed, or we are waiting 1 more frame to check).
    fn resolve_pending_candidate(
        &mut self,
        sad_norm: f32,
        back_sad: f32,
        num_px: usize,
        need_hist: bool,
        confirmed_keyframe: &mut Option<u32>,
    ) -> bool {
        let Some(cand) = self.pending_candidate else {
            return false;
        };
        let back_hist = if need_hist {
            normalized_hist_diff(&self.cur_hist, &self.anchor_hist, num_px)
        } else {
            0.0
        };
        let is_flash = back_sad < self.config.sad_threshold * 0.6
            && (!need_hist || back_hist < self.config.hist_threshold * 0.6);
        // A cut into a moving shot need not have a quiet successor. For strong
        // changes, check that the new distribution persists relative to the
        // pre-cut anchor instead. Reject short returns and continued fades.
        let hybrid = self.config.mode == DetectionMode::Hybrid;
        let is_flash = is_flash || hybrid && back_sad < self.pending_sad * 0.4;
        let continuing_motion = hybrid
            && sad_norm > self.pending_step_limit
            && (self.pending_hard_hist == 0.0
                || back_sad > self.pending_sad * 1.75
                || (self.recent_peak() > self.pending_sad / 3.0
                    && back_sad < self.pending_sad
                    && back_hist < self.pending_hard_hist * 0.8));
        if is_flash || continuing_motion {
            self.pending_candidate = None;
            self.pending_age = 0;
            if is_flash {
                return true;
            }
            // Keep rejected motion in the baseline, or the last step of a fast
            // fade can look like an isolated cut. Evaluate the current frame too.
            self.push_rolling_sad(self.pending_sad);
            return false;
        }
        if self.pending_age == 0 {
            self.pending_age = 1;
            return true;
        }
        self.pending_candidate = None;
        self.pending_age = 0;
        if cand.saturating_sub(self.last_keyframe) >= self.config.min_scene_len {
            self.keyframes.push(cand);
            self.last_keyframe = cand;
            *confirmed_keyframe = Some(cand);
            self.reset_rolling_sad();
        }
        false
    }

    fn rolling_baseline(&self) -> f32 {
        if self.rolling_len == 0 {
            return 0.02;
        }
        let sum: f32 = self.rolling_sad[..self.rolling_len].iter().sum();
        let mean = sum / (self.rolling_len as f32);
        mean.max(0.015)
    }

    fn push_rolling_sad(&mut self, sad: f32) {
        self.rolling_sad[self.rolling_pos] = sad;
        self.rolling_pos = (self.rolling_pos + 1) % ROLLING_WINDOW;
        if self.rolling_len < ROLLING_WINDOW {
            self.rolling_len += 1;
        }
    }

    fn reset_rolling_sad(&mut self) {
        self.rolling_pos = 0;
        self.rolling_len = 0;
    }

    // A WWXD-strength jump corroborated by motion-compensated blocks can
    // lead straight into action; a dimmer change needs a quieter neighborhood.
    fn hard_change(&self, sad: f32, hist: f32, intra: f32) -> bool {
        let strong = SceneDetectConfig::wwxd();
        self.config.mode == DetectionMode::Hybrid
            && sad >= strong.sad_threshold
            && hist >= strong.hist_threshold
            && intra >= 0.6
    }

    // Looking only at the previous frame misses motion across held animation cels.
    fn recent_peak(&self) -> f32 {
        (1..=self.rolling_len.min(3))
            .map(|i| self.rolling_sad[(self.rolling_pos + ROLLING_WINDOW - i) % ROLLING_WINDOW])
            .fold(0.0, f32::max)
    }

    fn evaluate_cut(
        &self,
        sad_norm: f32,
        hist_diff: f32,
        intra_ratio: f32,
        baseline: f32,
        frame_idx: u32,
    ) -> bool {
        if frame_idx.saturating_sub(self.last_keyframe) < self.config.min_scene_len {
            return false;
        }
        match self.config.mode {
            DetectionMode::Wwxd => {
                // WWXD-style decision:
                // 1) Very strong simultaneous pixel & histogram jump (hard cut), OR
                // 2) Both pixel SAD and histogram diff exceed thresholds AND spike well above
                //    the rolling motion/noise baseline (rejects steady pans, noise, and smooth fades), OR
                // 3) Extreme spatial pixel SAD jump even when global histograms are equal (e.g.
                //    split-screen / spatial-layout flip with identical luma distribution).
                let strong_cut = sad_norm >= self.config.sad_threshold * 1.8
                    && hist_diff >= self.config.hist_threshold;
                let adaptive_cut = sad_norm >= self.config.sad_threshold
                    && hist_diff >= self.config.hist_threshold * 0.75
                    && sad_norm >= baseline * self.config.adaptive_ratio;
                let extreme_sad_cut = sad_norm >= self.config.sad_threshold * 2.5
                    && sad_norm >= baseline * self.config.adaptive_ratio;
                strong_cut || adaptive_cut || extreme_sad_cut
            }
            DetectionMode::Hybrid => {
                let wwxd = SceneDetectConfig::wwxd();
                // A large change can still mark a cut out of an action shot.
                // Keep tighter isolation for dim transitions only.
                let prior_limit =
                    if sad_norm >= wwxd.sad_threshold && hist_diff >= wwxd.hist_threshold {
                        ACTION_CEL_RATIO
                    } else {
                        PREVIOUS_CEL_RATIO
                    };
                let strong = self.hard_change(sad_norm, hist_diff, intra_ratio)
                    && sad_norm >= wwxd.sad_threshold * 1.8;
                let isolated = sad_norm >= baseline * self.config.adaptive_ratio
                    && sad_norm * prior_limit >= self.recent_peak();
                intra_ratio > 0.0
                    && intra_ratio >= self.config.scxvid_intra_ratio
                    && (strong || isolated)
            }
            DetectionMode::ScxvidBlockSad => {
                // `SCXvid`-style decision: majority of macroblocks prefer intra over motion-comp inter,
                // backed by a meaningful frame-level luma change.
                intra_ratio >= self.config.scxvid_intra_ratio
                    && sad_norm >= self.config.sad_threshold * 0.75
                    && sad_norm >= baseline * 1.8
            }
        }
    }
}

impl SceneFrameFeed for SceneDetector {
    fn feed_y8(
        &mut self,
        y_plane: &[u8],
        width: usize,
        height: usize,
        stride: usize,
    ) -> Result<FrameMetrics, SceneDetectError> {
        self.push_frame(y_plane, width, height, stride)
    }

    fn feed_y16(
        &mut self,
        y_plane: &[u16],
        width: usize,
        height: usize,
        stride: usize,
        bit_depth: u8,
    ) -> Result<FrameMetrics, SceneDetectError> {
        self.push_frame_u16(y_plane, width, height, stride, bit_depth)
    }

    fn feed_downscaled_y8(
        &mut self,
        y_plane: &[u8],
        width: usize,
        height: usize,
        stride: usize,
    ) -> Result<FrameMetrics, SceneDetectError> {
        self.push_downscaled_frame(y_plane, width, height, stride)
    }

    fn finish_stream(&mut self) -> &[u32] {
        self.finish()
    }
}

fn validate_frame(
    plane_len: usize,
    width: usize,
    height: usize,
    stride: usize,
) -> Result<(), SceneDetectError> {
    if width == 0 || height == 0 {
        return Err(SceneDetectError::InvalidDimensions { width, height });
    }
    if stride < width {
        return Err(SceneDetectError::InvalidStride { stride, width });
    }
    let required = (height - 1)
        .checked_mul(stride)
        .and_then(|n| n.checked_add(width))
        .ok_or(SceneDetectError::InvalidDimensions { width, height })?;
    if plane_len < required {
        return Err(SceneDetectError::BufferTooShort {
            actual: plane_len,
            required,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid_frame(w: usize, h: usize, stride: usize, val: u8) -> Vec<u8> {
        let mut buf = vec![0u8; h * stride];
        for y in 0..h {
            buf[y * stride..y * stride + w].fill(val);
        }
        buf
    }

    fn pattern_frame(w: usize, h: usize, seed: u8) -> Vec<u8> {
        let mut buf = vec![0u8; w * h];
        for y in 0..h {
            for x in 0..w {
                #[allow(clippy::cast_possible_truncation)]
                let v =
                    ((x.wrapping_mul(3) ^ y.wrapping_mul(5)).wrapping_add(usize::from(seed))) as u8;
                buf[y * w + x] = v;
            }
        }
        buf
    }

    #[test]
    fn synthetic_cuts_fades_flashes_static_and_noise() {
        let w = 160;
        let h = 96;
        let mut det = SceneDetector::new(SceneDetectConfig::default());

        // Frames 0..15: static dark scene (luma 24)
        for _ in 0..15 {
            det.push_frame(&solid_frame(w, h, w, 24), w, h, w)
                .expect("push");
        }
        // Frame 15: hard cut to bright scene (luma 210) for frames 15..30
        for _ in 15..30 {
            det.push_frame(&solid_frame(w, h, w, 210), w, h, w)
                .expect("push");
        }
        // Frame 30: 1-frame white flash (luma 255) -> returns to 210 on frame 31..35
        det.push_frame(&solid_frame(w, h, w, 255), w, h, w)
            .expect("push");
        for _ in 31..35 {
            det.push_frame(&solid_frame(w, h, w, 210), w, h, w)
                .expect("push");
        }
        // Frames 35..37: 2-frame white flash (luma 255) -> returns to 210 on frame 37..42
        det.push_frame(&solid_frame(w, h, w, 255), w, h, w)
            .expect("push");
        det.push_frame(&solid_frame(w, h, w, 255), w, h, w)
            .expect("push");
        for _ in 37..42 {
            det.push_frame(&solid_frame(w, h, w, 210), w, h, w)
                .expect("push");
        }
        // Frames 42..62: smooth fade down from 210 -> 30 (~9 luma/frame)
        for step in 0..20u8 {
            let luma = 210 - step * 9;
            det.push_frame(&solid_frame(w, h, w, luma), w, h, w)
                .expect("push");
        }
        // Frames 62..77: noisy static dark scene (luma 30 +/- 4)
        for f in 0..15u8 {
            let mut frame = solid_frame(w, h, w, 30);
            for (i, px) in frame.iter_mut().enumerate() {
                #[allow(clippy::cast_possible_truncation)]
                let n = ((i.wrapping_mul(17).wrapping_add(usize::from(f) * 31)) & 7) as u8;
                *px = px.saturating_add(n);
            }
            det.push_frame(&frame, w, h, w).expect("push");
        }
        // Frame 77: hard cut to textured bright scene for frames 77..87
        for _ in 77..87 {
            det.push_frame(&pattern_frame(w, h, 140), w, h, w)
                .expect("push");
        }

        let kfs = det.finish().to_vec();
        assert_eq!(kfs, vec![0, 15, 77], "got keyframes: {kfs:?}");

        let formatted = det.to_aegisub_keyframes(Some(24000.0 / 1001.0));
        assert!(formatted.starts_with("# keyframe format v1\n"));
        assert!(formatted.contains("15\n"));
        assert!(formatted.contains("77\n"));
    }

    #[test]
    fn equal_histogram_spatial_flip_and_to_aegisub_includes_pending() {
        let w = 64;
        let h = 64;
        let mut left_dark = vec![20u8; w * h];
        let mut right_dark = vec![20u8; w * h];
        for y in 0..h {
            for x in 0..w {
                left_dark[y * w + x] = if x < w / 2 { 20 } else { 220 };
                right_dark[y * w + x] = if x < w / 2 { 220 } else { 20 };
            }
        }
        let mut det = SceneDetector::new(SceneDetectConfig::default());
        for _ in 0..8 {
            det.push_frame(&left_dark, w, h, w).expect("push");
        }
        // Trailing cut at frame 8 with identical global histogram.
        det.push_frame(&right_dark, w, h, w).expect("push");
        let aeg = det.to_aegisub_keyframes(None);
        assert!(
            aeg.contains("8\n"),
            "pending candidate must be included: {aeg}"
        );
        let plain = det.to_plain_keyframes();
        assert_eq!(plain, "0\n8\n");
    }

    #[test]
    fn scxvid_block_sad_mode_detects_cut_and_supports_stride_and_cancel() {
        let w = 160;
        let h = 96;
        let stride = 192; // padded stride > width
        let cfg = SceneDetectConfig {
            mode: DetectionMode::ScxvidBlockSad,
            quarter_res: false,
            suppress_flashes: false,
            ..SceneDetectConfig::default()
        };
        let mut det = SceneDetector::new(cfg);

        let a = solid_frame(w, h, stride, 20);
        let b = solid_frame(w, h, stride, 220);
        let frames: Vec<&[u8]> = (0..10)
            .map(|_| a.as_slice())
            .chain((0..10).map(|_| b.as_slice()))
            .collect();

        let cancel = AtomicBool::new(false);
        let mut last_prog = 0;
        let kfs = det
            .process_stream(frames, w, h, stride, &cancel, |idx| last_prog = idx)
            .expect("stream");
        assert_eq!(last_prog, 19);
        assert_eq!(kfs, vec![0, 10]);

        // Small 16x16 frame boundary test for scxvid_intra_block_ratio
        let small_a = vec![20u8; 16 * 16];
        let small_b = vec![220u8; 16 * 16];
        assert!(scxvid_intra_block_ratio(&small_b, &small_a, 16, 16) > 0.9);

        // Cancellation test
        det.reset();
        cancel.store(true, Ordering::Relaxed);
        let err = det
            .process_stream([a.as_slice()], w, h, stride, &cancel, |_| {})
            .expect_err("cancelled");
        assert_eq!(err, SceneDetectError::Cancelled { frame: 0 });
    }

    #[test]
    fn push_frame_u16_10bit_detects_cuts() {
        let w = 64;
        let h = 64;
        let a = vec![80u16; w * h];
        let b = vec![900u16; w * h];
        let mut det = SceneDetector::new(SceneDetectConfig::default());
        for _ in 0..8 {
            det.push_frame_u16(&a, w, h, w, 10).expect("10bit");
        }
        for _ in 0..5 {
            det.push_frame_u16(&b, w, h, w, 10).expect("10bit");
        }
        assert_eq!(det.finish(), &[0, 8]);
    }

    #[test]
    fn validate_frame_rejects_dimension_stride_overflow() {
        let mut det = SceneDetector::new(SceneDetectConfig::default());
        let err = det
            .push_frame(&[0u8; 16], usize::MAX / 2, 4, usize::MAX / 2)
            .expect_err("overflow must be rejected");
        assert!(matches!(err, SceneDetectError::InvalidDimensions { .. }));
    }

    #[test]
    fn push_frame_u16_validates_bit_depth_and_dimension_mismatch() {
        let w = 32;
        let h = 32;
        let frame = vec![512u16; w * h];
        let mut det = SceneDetector::new(SceneDetectConfig::default());

        for bad_depth in [0u8, 7, 17, 24, 255] {
            let err = det
                .push_frame_u16(&frame, w, h, w, bad_depth)
                .expect_err("invalid bit depth must fail");
            assert_eq!(
                err,
                SceneDetectError::InvalidBitDepth {
                    bit_depth: bad_depth
                }
            );
            assert_eq!(det.frame_count(), 0);
        }

        // Prime with 32x32, then push mismatched 16x16.
        det.push_frame_u16(&frame, w, h, w, 10).expect("prime");
        let small = vec![512u16; 16 * 16];
        let err = det
            .push_frame_u16(&small, 16, 16, 16, 10)
            .expect_err("dimension mismatch must fail");
        assert_eq!(
            err,
            SceneDetectError::DimensionMismatch {
                expected_w: 32,
                expected_h: 32,
                actual_w: 16,
                actual_h: 16,
            }
        );
        assert_eq!(det.frame_count(), 1);
    }

    #[test]
    fn pending_confirmation_and_new_cut_on_same_frame() {
        let width = 64;
        let height = 64;
        let scene_a = solid_frame(width, height, width, 20);
        let scene_b = solid_frame(width, height, width, 120);
        let scene_c = solid_frame(width, height, width, 230);

        let mut det = SceneDetector::new(SceneDetectConfig {
            min_scene_len: 2,
            suppress_flashes: true,
            ..SceneDetectConfig::default()
        });
        for _ in 0..4 {
            det.push_frame(&scene_a, width, height, width).expect("a");
        }
        // Frame 4: cut A -> B (pending=4)
        assert_eq!(
            det.push_frame(&scene_b, width, height, width)
                .expect("b4")
                .confirmed_keyframe,
            None
        );
        // Frame 5: B (pending=4, age->1)
        assert_eq!(
            det.push_frame(&scene_b, width, height, width)
                .expect("b5")
                .confirmed_keyframe,
            None
        );
        // Frame 6: cut B -> C confirms 4 AND queues 6 as pending!
        let m6 = det.push_frame(&scene_c, width, height, width).expect("c6");
        assert_eq!(m6.confirmed_keyframe, Some(4));
        // Frame 7: C (pending=6, age->1)
        assert_eq!(
            det.push_frame(&scene_c, width, height, width)
                .expect("c7")
                .confirmed_keyframe,
            None
        );
        // Frame 8: C confirms 6
        let m8 = det.push_frame(&scene_c, width, height, width).expect("c8");
        assert_eq!(m8.confirmed_keyframe, Some(6));
        assert_eq!(det.finish(), &[0, 4, 6]);
    }

    #[test]
    fn finish_is_idempotent_and_to_aegisub_handles_edge_cases() {
        let mut det = SceneDetector::new(SceneDetectConfig::default());
        assert_eq!(det.finish(), &[]);
        assert_eq!(det.finish(), &[]);
        assert_eq!(
            det.to_aegisub_keyframes(None),
            "# keyframe format v1\nfps 0\n"
        );
        assert_eq!(
            det.to_aegisub_keyframes(Some(f64::NAN)),
            "# keyframe format v1\nfps 0\n"
        );
        assert_eq!(
            det.to_aegisub_keyframes(Some(-24.0)),
            "# keyframe format v1\nfps 0\n"
        );
        assert_eq!(det.to_plain_keyframes(), "");

        let w = 64;
        let h = 64;
        let a = solid_frame(w, h, w, 20);
        let b = solid_frame(w, h, w, 220);
        for _ in 0..8 {
            det.push_frame(&a, w, h, w).expect("a");
        }
        det.push_frame(&b, w, h, w).expect("b");
        let before_finish = det.to_aegisub_keyframes(Some(24.0));
        assert_eq!(det.finish(), &[0, 8]);
        assert_eq!(det.finish(), &[0, 8]);
        assert_eq!(det.to_aegisub_keyframes(Some(24.0)), before_finish);
    }

    #[test]
    fn non_multiple_of_4_quarter_res_includes_edge_pixels() {
        let w = 10;
        let h = 10;
        let mut det = SceneDetector::new(SceneDetectConfig {
            quarter_res: true,
            suppress_flashes: false,
            sad_threshold: 0.05,
            hist_threshold: 0.1,
            ..SceneDetectConfig::default()
        });
        let base = solid_frame(w, h, w, 20);
        // Only change the trailing 2 columns & 2 rows (x >= 8 || y >= 8).
        let mut edge_cut = base.clone();
        for y in 0..h {
            for x in 0..w {
                if x >= 8 || y >= 8 {
                    edge_cut[y * w + x] = 240;
                }
            }
        }
        for _ in 0..8 {
            det.push_frame(&base, w, h, w).expect("base");
        }
        let metrics = det.push_frame(&edge_cut, w, h, w).expect("edge_cut");
        assert!(
            metrics.sad_norm > 0.2,
            "trailing edge pixels must contribute to quarter_res SAD, got {}",
            metrics.sad_norm
        );
        assert_eq!(det.finish(), &[0, 8]);

        // Also test 10-bit non-multiple-of-4 dimensions.
        let mut det16 = SceneDetector::new(SceneDetectConfig {
            quarter_res: true,
            suppress_flashes: false,
            sad_threshold: 0.05,
            hist_threshold: 0.1,
            ..SceneDetectConfig::default()
        });
        let base16: Vec<u16> = base.iter().map(|&p| u16::from(p) << 2).collect();
        let edge16: Vec<u16> = edge_cut.iter().map(|&p| u16::from(p) << 2).collect();
        for _ in 0..8 {
            det16.push_frame_u16(&base16, w, h, w, 10).expect("base16");
        }
        let m16 = det16.push_frame_u16(&edge16, w, h, w, 10).expect("edge16");
        assert!(m16.sad_norm > 0.2);
        assert_eq!(det16.finish(), &[0, 8]);
    }

    #[test]
    fn scxvid_small_working_plane_and_edge_cases() {
        // Empty / mismatched slices return 0.0 safely.
        assert_eq!(scxvid_intra_block_ratio(&[], &[], 0, 0), 0.0);
        assert_eq!(scxvid_intra_block_ratio(&[0u8; 4], &[0u8; 4], 8, 8), 0.0);

        // 4x4 working plane (< 8x8) still detects intra vs inter cuts.
        let a4 = vec![20u8; 16];
        let b4 = vec![220u8; 16];
        assert_eq!(scxvid_intra_block_ratio(&a4, &a4, 4, 4), 0.0);
        assert_eq!(scxvid_intra_block_ratio(&b4, &a4, 4, 4), 1.0);

        // 16x16 video in quarter_res (4x4 working plane) detects cuts in ScxvidBlockSad mode.
        let mut det = SceneDetector::new(SceneDetectConfig {
            suppress_flashes: false,
            ..SceneDetectConfig::scxvid()
        });
        let a16 = solid_frame(16, 16, 16, 20);
        let b16 = solid_frame(16, 16, 16, 220);
        for _ in 0..8 {
            det.push_frame(&a16, 16, 16, 16).expect("a16");
        }
        det.push_frame(&b16, 16, 16, 16).expect("b16");
        assert_eq!(det.finish(), &[0, 8]);
    }

    #[test]
    fn push_downscaled_frame_and_scene_frame_feed_trait() {
        let w = 64;
        let h = 36;
        let a = solid_frame(w, h, w, 30);
        let b = solid_frame(w, h, w, 210);

        let mut det = SceneDetector::new(SceneDetectConfig::wwxd());
        let feed: &mut dyn SceneFrameFeed = &mut det;
        for _ in 0..8 {
            feed.feed_downscaled_y8(&a, w, h, w).expect("a");
        }
        for _ in 0..4 {
            feed.feed_downscaled_y8(&b, w, h, w).expect("b");
        }
        assert_eq!(feed.finish_stream(), &[0, 8]);
    }

    #[test]
    fn w14_p1_explicit_frame_index_tracks_gaps_and_preserves_cut_alignment() {
        let w = 64;
        let h = 36;
        let a = solid_frame(w, h, w, 30);
        let b = solid_frame(w, h, w, 210);

        let mut det = SceneDetector::new(SceneDetectConfig {
            suppress_flashes: false,
            min_scene_len: 1,
            ..SceneDetectConfig::wwxd()
        });
        for idx in 0..4u32 {
            det.push_downscaled_frame_at(idx, &a, w, h, w).unwrap();
        }
        assert!(!det.gap_seen());
        // Simulate frame 4 dropped mid-queue: push frame 5 and cut at frame 7.
        det.push_downscaled_frame_at(5, &a, w, h, w).unwrap();
        assert!(det.gap_seen());
        det.push_downscaled_frame_at(6, &a, w, h, w).unwrap();
        let cut = det.push_downscaled_frame_at(7, &b, w, h, w).unwrap();
        assert_eq!(cut.frame_index, 7);
        assert_eq!(cut.confirmed_keyframe, Some(7));
        assert_eq!(det.finish(), &[0, 7]);
    }

    #[test]
    fn opus_39_rejects_downscaled_mixed_with_full_res_and_avoids_false_cut_across_gaps() {
        let w = 64;
        let h = 36;
        let a = solid_frame(w, h, w, 25);
        let b = solid_frame(w, h, w, 220);

        // 1. Mixing push_downscaled_frame(64, 36) with quarter_res=true push_frame(64, 36) errors cleanly.
        let mut mix = SceneDetector::new(SceneDetectConfig {
            quarter_res: true,
            ..SceneDetectConfig::wwxd()
        });
        mix.push_downscaled_frame(&a, w, h, w).expect("downscaled");
        let err = mix
            .push_frame(&a, w, h, w)
            .expect_err("must reject mismatch");
        assert!(matches!(err, SceneDetectError::DimensionMismatch { .. }));

        // 2. Non-contiguous gap 0 -> 50 onto a different scene reloads baseline with no false cut on 50.
        let mut gap = SceneDetector::new(SceneDetectConfig {
            suppress_flashes: false,
            min_scene_len: 1,
            ..SceneDetectConfig::wwxd()
        });
        gap.push_downscaled_frame_at(0, &a, w, h, w).expect("f0");
        let m50 = gap.push_downscaled_frame_at(50, &b, w, h, w).expect("f50");
        assert!(gap.gap_seen());
        assert_eq!(m50.confirmed_keyframe, None);
        assert_eq!(m50.sad_norm, 0.0);
        // Contiguous frames 51..52 then a real cut at 53 still detect cleanly.
        gap.push_downscaled_frame_at(51, &b, w, h, w).expect("f51");
        let cut52 = gap.push_downscaled_frame_at(52, &a, w, h, w).expect("f52");
        assert_eq!(cut52.confirmed_keyframe, Some(52));
        assert_eq!(gap.finish(), &[0, 52]);
    }
}
