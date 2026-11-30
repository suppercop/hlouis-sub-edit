//! Pure-Rust scene-cut / keyframe detector on Y8 and 10-bit/12-bit luma planes.
//!
//! Replaces `VapourSynth` WWXD and Xvid `SCXvid` (`src/video_provider_ffmpegsource.cpp` /
//! `libaegisub/common/keyframe.cpp` workflow in Aegisub 3.5.1) with zero native C dependencies
//! and zero per-frame heap allocations in the hot path.
//!
//! Supports two detection modes:
//! - [`DetectionMode::Wwxd`]: fast luma SAD + 64-bin histogram L1 difference with adaptive rolling
//!   threshold, 1–2 frame flash suppression, and fade rejection.
//! - [`DetectionMode::ScxvidBlockSad`]: macroblock motion-compensated SAD vs intra-block variance
//!   (modelled on Xvid's 2-pass keyframe decision / `SCXvid`).
//!
//! Output frame indices (`Vec<u32>`) plug directly into [`keyframes::write_aegisub_keyframes`] and
//! [`keyframes::write_plain_keyframes`].

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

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
    /// For [`DetectionMode::ScxvidBlockSad`], fraction of macroblocks preferring intra over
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
    /// Fraction of intra-preferred blocks in [`DetectionMode::ScxvidBlockSad`], else `0.0`.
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

const HIST_BINS: usize = 64;
const ROLLING_WINDOW: usize = 16;
const INITIAL_KEYFRAME_CAP: usize = 512;

/// Output plane & optional reference/histogram targets for a single frame ingestion pass.
struct PlaneTargets<'a> {
    dst: &'a mut [u8],
    prev: Option<&'a [u8]>,
    anchor: Option<&'a [u8]>,
    hist: Option<&'a mut [u32; HIST_BINS]>,
}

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
    keyframes: Vec<u32>,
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
            keyframes: Vec::with_capacity(INITIAL_KEYFRAME_CAP),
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
        validate_frame(y_plane.len(), width, height, stride)?;
        self.check_or_init_dimensions(width, height, self.config.quarter_res)?;

        let frame_idx = self.frame_count;
        self.frame_count = self.frame_count.saturating_add(1);

        let (sad_norm, back_sad) =
            self.rotate_and_fill_u8(y_plane, width, height, stride, frame_idx, true);
        Ok(self.finalize_frame(frame_idx, sad_norm, back_sad))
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
        validate_frame(y_plane.len(), width, height, stride)?;
        if self.frame_count == 0 {
            self.init_dimensions(width, height, false);
        } else if width != self.work_w || height != self.work_h {
            return Err(SceneDetectError::DimensionMismatch {
                expected_w: self.work_w,
                expected_h: self.work_h,
                actual_w: width,
                actual_h: height,
            });
        }

        let frame_idx = self.frame_count;
        self.frame_count = self.frame_count.saturating_add(1);

        let (sad_norm, back_sad) =
            self.rotate_and_fill_u8(y_plane, width, height, stride, frame_idx, false);
        Ok(self.finalize_frame(frame_idx, sad_norm, back_sad))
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
        if !(8..=16).contains(&bit_depth) {
            return Err(SceneDetectError::InvalidBitDepth { bit_depth });
        }
        validate_frame(y_plane.len(), width, height, stride)?;
        self.check_or_init_dimensions(width, height, self.config.quarter_res)?;

        let frame_idx = self.frame_count;
        self.frame_count = self.frame_count.saturating_add(1);

        let shift = bit_depth - 8;
        let (sad_norm, back_sad) =
            self.rotate_and_fill_u16(y_plane, width, height, stride, shift, frame_idx);
        Ok(self.finalize_frame(frame_idx, sad_norm, back_sad))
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

    fn check_or_init_dimensions(
        &mut self,
        width: usize,
        height: usize,
        allow_quarter_res: bool,
    ) -> Result<(), SceneDetectError> {
        if self.frame_count == 0 {
            self.init_dimensions(width, height, allow_quarter_res);
            Ok(())
        } else if width != self.src_w || height != self.src_h {
            Err(SceneDetectError::DimensionMismatch {
                expected_w: self.src_w,
                expected_h: self.src_h,
                actual_w: width,
                actual_h: height,
            })
        } else {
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
        // Preserve `anchor` across the 2nd frame of a pending candidate so 2-frame flashes can
        // still compare against the pre-flash scene.
        if self.pending_candidate.is_some() && self.pending_age == 1 {
            std::mem::swap(&mut self.prev_plane, &mut self.cur_plane);
            self.prev_hist = self.cur_hist;
        } else {
            std::mem::swap(&mut self.anchor_plane, &mut self.prev_plane);
            std::mem::swap(&mut self.prev_plane, &mut self.cur_plane);
            self.anchor_hist = self.prev_hist;
            self.prev_hist = self.cur_hist;
        }
    }

    fn rotate_and_fill_u8(
        &mut self,
        y_plane: &[u8],
        width: usize,
        height: usize,
        stride: usize,
        frame_idx: u32,
        allow_quarter_res: bool,
    ) -> (f32, f32) {
        self.rotate_planes();

        let compute_sad = frame_idx > 0;
        let compute_anchor = self.pending_candidate.is_some();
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
        frame_idx: u32,
    ) -> (f32, f32) {
        self.rotate_planes();

        let compute_sad = frame_idx > 0;
        let compute_anchor = self.pending_candidate.is_some();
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

    fn finalize_frame(&mut self, frame_idx: u32, sad_norm: f32, back_sad: f32) -> FrameMetrics {
        // Frame 0 is always a keyframe (matches Aegisub / WWXD / `SCXvid` convention).
        if frame_idx == 0 {
            self.keyframes.push(0);
            self.last_keyframe = 0;
            return FrameMetrics {
                frame_index: 0,
                sad_norm: 0.0,
                hist_diff: 0.0,
                intra_ratio: 0.0,
                confirmed_keyframe: Some(0),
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
            DetectionMode::ScxvidBlockSad => scxvid_intra_block_ratio(
                &self.cur_plane,
                &self.prev_plane,
                self.work_w,
                self.work_h,
            ),
        };

        let mut confirmed_keyframe = None;
        if self.resolve_pending_candidate(back_sad, num_px, need_hist, &mut confirmed_keyframe) {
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
                self.pending_candidate = Some(frame_idx);
                self.pending_age = 0;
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

    /// Returns `true` if `finalize_frame` should return early without evaluating a new cut
    /// (either a 1–2 frame flash was suppressed, or we are waiting 1 more frame to check).
    fn resolve_pending_candidate(
        &mut self,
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
        if is_flash {
            self.pending_candidate = None;
            self.pending_age = 0;
            return true;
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

/// 4-bank L1-resident histogram accumulator with 64-bit word loads (8 pixels per load).
#[inline]
fn accum_hist_row(
    row: &[u8],
    h0: &mut [u32; HIST_BINS],
    h1: &mut [u32; HIST_BINS],
    h2: &mut [u32; HIST_BINS],
    h3: &mut [u32; HIST_BINS],
) {
    let (chunks, rem) = row.as_chunks::<8>();
    for c in chunks {
        let w = u64::from_le_bytes(*c);
        #[allow(clippy::cast_possible_truncation)]
        {
            h0[((w >> 2) & 0x3F) as usize] += 1;
            h1[((w >> 10) & 0x3F) as usize] += 1;
            h2[((w >> 18) & 0x3F) as usize] += 1;
            h3[((w >> 26) & 0x3F) as usize] += 1;
            h0[((w >> 34) & 0x3F) as usize] += 1;
            h1[((w >> 42) & 0x3F) as usize] += 1;
            h2[((w >> 50) & 0x3F) as usize] += 1;
            h3[(w >> 58) as usize] += 1;
        }
    }
    for &px in rem {
        h0[usize::from(px >> 2)] += 1;
    }
}

#[inline]
fn merge_hist_banks(
    dst: &mut [u32; HIST_BINS],
    h0: &[u32; HIST_BINS],
    h1: &[u32; HIST_BINS],
    h2: &[u32; HIST_BINS],
    h3: &[u32; HIST_BINS],
) {
    for i in 0..HIST_BINS {
        dst[i] = h0[i] + h1[i] + h2[i] + h3[i];
    }
}

#[inline]
fn normalize_sad_sum(sad_sum: u64, num_px: usize) -> f32 {
    if num_px == 0 {
        return 0.0;
    }
    let denom = (num_px as f64) * 255.0;
    #[allow(clippy::cast_possible_truncation)]
    {
        ((sad_sum as f64) / denom) as f32
    }
}

/// Auto-vectorizable 4×4 box-filter downscale for 4 source rows into `out_row[..full_w]`.
///
/// Processes 32 source pixels per row -> 8 output pixels per iteration so LLVM emits
/// vectorized vertical `u16` sums and packed horizontal 4-pixel reductions.
#[inline]
fn downscale_4x4_row_u8(r0: &[u8], r1: &[u8], r2: &[u8], r3: &[u8], out_row: &mut [u8]) {
    let (c0_32, rem0) = r0.as_chunks::<32>();
    let (c1_32, rem1) = r1.as_chunks::<32>();
    let (c2_32, rem2) = r2.as_chunks::<32>();
    let (c3_32, rem3) = r3.as_chunks::<32>();
    let (out_8, out_rem) = out_row.as_chunks_mut::<8>();

    for (out, (((p0, p1), p2), p3)) in out_8.iter_mut().zip(
        c0_32
            .iter()
            .zip(c1_32.iter())
            .zip(c2_32.iter())
            .zip(c3_32.iter()),
    ) {
        let mut v = [0u16; 32];
        for i in 0..32 {
            v[i] = u16::from(p0[i]) + u16::from(p1[i]) + u16::from(p2[i]) + u16::from(p3[i]);
        }
        for (dst_px, grp) in out.iter_mut().zip(v.as_chunks::<4>().0) {
            let s = grp[0] + grp[1] + grp[2] + grp[3] + 8;
            #[allow(clippy::cast_possible_truncation)]
            {
                *dst_px = (s >> 4) as u8;
            }
        }
    }

    let c0_4 = rem0.as_chunks::<4>().0;
    let c1_4 = rem1.as_chunks::<4>().0;
    let c2_4 = rem2.as_chunks::<4>().0;
    let c3_4 = rem3.as_chunks::<4>().0;
    for (out_px, (((p0, p1), p2), p3)) in out_rem.iter_mut().zip(
        c0_4.iter()
            .zip(c1_4.iter())
            .zip(c2_4.iter())
            .zip(c3_4.iter()),
    ) {
        let v0 = u16::from(p0[0]) + u16::from(p1[0]) + u16::from(p2[0]) + u16::from(p3[0]);
        let v1 = u16::from(p0[1]) + u16::from(p1[1]) + u16::from(p2[1]) + u16::from(p3[1]);
        let v2 = u16::from(p0[2]) + u16::from(p1[2]) + u16::from(p2[2]) + u16::from(p3[2]);
        let v3 = u16::from(p0[3]) + u16::from(p1[3]) + u16::from(p2[3]) + u16::from(p3[3]);
        #[allow(clippy::cast_possible_truncation)]
        {
            *out_px = ((v0 + v1 + v2 + v3 + 8) >> 4) as u8;
        }
    }
}

/// Computes the partial bottom row (`rem_h` in `1..=3`) for non-multiple-of-4 `u8` heights.
#[cold]
fn downscale_rem_row_u8(
    src: &[u8],
    src_w: usize,
    stride: usize,
    sy: usize,
    rem_h: usize,
    out_row: &mut [u8],
) {
    let full_w = src_w / 4;
    let rem_w = src_w % 4;
    #[allow(clippy::cast_possible_truncation)]
    let full_cnt = (4 * rem_h) as u32;
    for (dx, out_px) in out_row[..full_w].iter_mut().enumerate() {
        let x0 = dx * 4;
        let mut sum = 0u32;
        for oy in 0..rem_h {
            let row = &src[(sy + oy) * stride + x0..(sy + oy) * stride + x0 + 4];
            sum += u32::from(row[0]) + u32::from(row[1]) + u32::from(row[2]) + u32::from(row[3]);
        }
        #[allow(clippy::cast_possible_truncation)]
        {
            *out_px = ((sum + full_cnt / 2) / full_cnt) as u8;
        }
    }
    if rem_w > 0 {
        let x0 = full_w * 4;
        let mut sum = 0u32;
        for oy in 0..rem_h {
            for &p in &src[(sy + oy) * stride + x0..(sy + oy) * stride + src_w] {
                sum += u32::from(p);
            }
        }
        #[allow(clippy::cast_possible_truncation)]
        let cnt = (rem_w * rem_h) as u32;
        #[allow(clippy::cast_possible_truncation)]
        {
            out_row[full_w] = ((sum + cnt / 2) / cnt) as u8;
        }
    }
}

/// Decoupled auto-vectorizable 4×4 box-filter downscale + L1-hot 4-bank histogram
/// + fused L1-hot SAD against `prev` and optional `anchor`.
fn downscale_4x4_u8<const NEED_HIST: bool>(
    src: &[u8],
    src_w: usize,
    src_h: usize,
    stride: usize,
    targets: PlaneTargets<'_>,
) -> (f32, f32) {
    let dst_w = src_w.div_ceil(4);
    let full_w = src_w / 4;
    let full_h = src_h / 4;
    let rem_w = src_w % 4;
    let rem_h = src_h % 4;

    let mut h0 = [0u32; HIST_BINS];
    let mut h1 = [0u32; HIST_BINS];
    let mut h2 = [0u32; HIST_BINS];
    let mut h3 = [0u32; HIST_BINS];
    let mut sad_sum = 0u64;
    let mut anchor_sum = 0u64;

    for dy in 0..full_h {
        let sy = dy * 4;
        let r0 = &src[sy * stride..sy * stride + full_w * 4];
        let r1 = &src[(sy + 1) * stride..(sy + 1) * stride + full_w * 4];
        let r2 = &src[(sy + 2) * stride..(sy + 2) * stride + full_w * 4];
        let r3 = &src[(sy + 3) * stride..(sy + 3) * stride + full_w * 4];
        let out_row = &mut targets.dst[dy * dst_w..(dy + 1) * dst_w];

        downscale_4x4_row_u8(r0, r1, r2, r3, &mut out_row[..full_w]);

        if rem_w > 0 {
            let x0 = full_w * 4;
            let mut sum = 0u32;
            for oy in 0..4 {
                for &p in &src[(sy + oy) * stride + x0..(sy + oy) * stride + src_w] {
                    sum += u32::from(p);
                }
            }
            #[allow(clippy::cast_possible_truncation)]
            let cnt = (rem_w * 4) as u32;
            #[allow(clippy::cast_possible_truncation)]
            {
                out_row[full_w] = ((sum + cnt / 2) / cnt) as u8;
            }
        }

        if NEED_HIST {
            accum_hist_row(out_row, &mut h0, &mut h1, &mut h2, &mut h3);
        }
        if let Some(prev_buf) = targets.prev {
            sad_sum += row_sad_u32(out_row, &prev_buf[dy * dst_w..(dy + 1) * dst_w]);
        }
        if let Some(anchor_buf) = targets.anchor {
            anchor_sum += row_sad_u32(out_row, &anchor_buf[dy * dst_w..(dy + 1) * dst_w]);
        }
    }

    if rem_h > 0 {
        let out_row = &mut targets.dst[full_h * dst_w..(full_h + 1) * dst_w];
        downscale_rem_row_u8(src, src_w, stride, full_h * 4, rem_h, out_row);
        if NEED_HIST {
            accum_hist_row(out_row, &mut h0, &mut h1, &mut h2, &mut h3);
        }
        if let Some(prev_buf) = targets.prev {
            sad_sum += row_sad_u32(out_row, &prev_buf[full_h * dst_w..(full_h + 1) * dst_w]);
        }
        if let Some(anchor_buf) = targets.anchor {
            anchor_sum += row_sad_u32(out_row, &anchor_buf[full_h * dst_w..(full_h + 1) * dst_w]);
        }
    }

    if NEED_HIST && let Some(hist_out) = targets.hist {
        merge_hist_banks(hist_out, &h0, &h1, &h2, &h3);
    }

    let sad_norm = if targets.prev.is_some() {
        normalize_sad_sum(sad_sum, targets.dst.len())
    } else {
        0.0
    };
    let anchor_norm = if targets.anchor.is_some() {
        normalize_sad_sum(anchor_sum, targets.dst.len())
    } else {
        0.0
    };
    (sad_norm, anchor_norm)
}

/// Fused tight-copy + L1-hot 4-bank histogram + L1-hot SAD against `prev` and optional `anchor`.
///
/// Reads from the source `row` (already hot in L1 from `copy_from_slice`) for SAD and histogram
/// to avoid store-to-load forwarding stalls against `out_row`.
fn copy_tight_u8<const NEED_HIST: bool>(
    src: &[u8],
    width: usize,
    height: usize,
    stride: usize,
    targets: PlaneTargets<'_>,
) -> (f32, f32) {
    let mut h0 = [0u32; HIST_BINS];
    let mut h1 = [0u32; HIST_BINS];
    let mut h2 = [0u32; HIST_BINS];
    let mut h3 = [0u32; HIST_BINS];
    let mut sad_sum = 0u64;
    let mut anchor_sum = 0u64;

    if width == stride {
        const TILE: usize = 4096;
        let total = width * height;
        let src_all = &src[..total];
        let mut off = 0usize;
        while off < total {
            let end = (off + TILE).min(total);
            let row = &src_all[off..end];
            targets.dst[off..end].copy_from_slice(row);
            if let Some(prev_buf) = targets.prev {
                sad_sum += row_sad_u32(row, &prev_buf[off..end]);
            }
            if let Some(anchor_buf) = targets.anchor {
                anchor_sum += row_sad_u32(row, &anchor_buf[off..end]);
            }
            if NEED_HIST {
                accum_hist_row(row, &mut h0, &mut h1, &mut h2, &mut h3);
            }
            off = end;
        }
    } else {
        for y in 0..height {
            let row = &src[y * stride..y * stride + width];
            let out_row = &mut targets.dst[y * width..(y + 1) * width];
            out_row.copy_from_slice(row);
            if let Some(prev_buf) = targets.prev {
                sad_sum += row_sad_u32(row, &prev_buf[y * width..(y + 1) * width]);
            }
            if let Some(anchor_buf) = targets.anchor {
                anchor_sum += row_sad_u32(row, &anchor_buf[y * width..(y + 1) * width]);
            }
            if NEED_HIST {
                accum_hist_row(row, &mut h0, &mut h1, &mut h2, &mut h3);
            }
        }
    }

    if NEED_HIST && let Some(hist_out) = targets.hist {
        merge_hist_banks(hist_out, &h0, &h1, &h2, &h3);
    }

    let sad_norm = if targets.prev.is_some() {
        normalize_sad_sum(sad_sum, targets.dst.len())
    } else {
        0.0
    };
    let anchor_norm = if targets.anchor.is_some() {
        normalize_sad_sum(anchor_sum, targets.dst.len())
    } else {
        0.0
    };
    (sad_norm, anchor_norm)
}

#[inline]
fn downscale_4x4_row_u16(
    r0: &[u16],
    r1: &[u16],
    r2: &[u16],
    r3: &[u16],
    shift: u8,
    out_row: &mut [u8],
) {
    let (c0_32, rem0) = r0.as_chunks::<32>();
    let (c1_32, rem1) = r1.as_chunks::<32>();
    let (c2_32, rem2) = r2.as_chunks::<32>();
    let (c3_32, rem3) = r3.as_chunks::<32>();
    let (out_8, out_rem) = out_row.as_chunks_mut::<8>();

    for (out, (((p0, p1), p2), p3)) in out_8.iter_mut().zip(
        c0_32
            .iter()
            .zip(c1_32.iter())
            .zip(c2_32.iter())
            .zip(c3_32.iter()),
    ) {
        let mut v = [0u16; 32];
        for i in 0..32 {
            v[i] = (p0[i] >> shift).min(255)
                + (p1[i] >> shift).min(255)
                + (p2[i] >> shift).min(255)
                + (p3[i] >> shift).min(255);
        }
        for (dst_px, grp) in out.iter_mut().zip(v.as_chunks::<4>().0) {
            let s = grp[0] + grp[1] + grp[2] + grp[3] + 8;
            #[allow(clippy::cast_possible_truncation)]
            {
                *dst_px = (s >> 4) as u8;
            }
        }
    }

    let c0_4 = rem0.as_chunks::<4>().0;
    let c1_4 = rem1.as_chunks::<4>().0;
    let c2_4 = rem2.as_chunks::<4>().0;
    let c3_4 = rem3.as_chunks::<4>().0;
    for (out_px, (((p0, p1), p2), p3)) in out_rem.iter_mut().zip(
        c0_4.iter()
            .zip(c1_4.iter())
            .zip(c2_4.iter())
            .zip(c3_4.iter()),
    ) {
        let mut s = 8u16;
        for i in 0..4 {
            s += (p0[i] >> shift).min(255)
                + (p1[i] >> shift).min(255)
                + (p2[i] >> shift).min(255)
                + (p3[i] >> shift).min(255);
        }
        #[allow(clippy::cast_possible_truncation)]
        {
            *out_px = (s >> 4) as u8;
        }
    }
}

/// Computes the partial bottom row (`rem_h` in `1..=3`) for non-multiple-of-4 `u16` heights.
#[cold]
fn downscale_rem_row_u16(
    src: &[u16],
    src_w: usize,
    stride: usize,
    shift: u8,
    sy: usize,
    rem_h: usize,
    out_row: &mut [u8],
) {
    let full_w = src_w / 4;
    let rem_w = src_w % 4;
    #[allow(clippy::cast_possible_truncation)]
    let full_cnt = (4 * rem_h) as u32;
    for (dx, out_px) in out_row[..full_w].iter_mut().enumerate() {
        let x0 = dx * 4;
        let mut sum = 0u32;
        for oy in 0..rem_h {
            for &p in &src[(sy + oy) * stride + x0..(sy + oy) * stride + x0 + 4] {
                sum += u32::from((p >> shift).min(255));
            }
        }
        #[allow(clippy::cast_possible_truncation)]
        {
            *out_px = ((sum + full_cnt / 2) / full_cnt) as u8;
        }
    }
    if rem_w > 0 {
        let x0 = full_w * 4;
        let mut sum = 0u32;
        for oy in 0..rem_h {
            for &p in &src[(sy + oy) * stride + x0..(sy + oy) * stride + src_w] {
                sum += u32::from((p >> shift).min(255));
            }
        }
        #[allow(clippy::cast_possible_truncation)]
        let cnt = (rem_w * rem_h) as u32;
        #[allow(clippy::cast_possible_truncation)]
        {
            out_row[full_w] = ((sum + cnt / 2) / cnt) as u8;
        }
    }
}

/// Direct 4×4 box-filter downscale from `u16` (8..=16-bit) into `u8` working plane
/// with fused L1-hot histogram and SAD (no full-res intermediate `scratch_u8` buffer).
fn downscale_4x4_u16(
    src: &[u16],
    src_w: usize,
    src_h: usize,
    stride: usize,
    shift: u8,
    targets: PlaneTargets<'_>,
) -> (f32, f32) {
    let dst_w = src_w.div_ceil(4);
    let full_w = src_w / 4;
    let full_h = src_h / 4;
    let rem_w = src_w % 4;
    let rem_h = src_h % 4;
    let need_hist = targets.hist.is_some();

    let mut h0 = [0u32; HIST_BINS];
    let mut h1 = [0u32; HIST_BINS];
    let mut h2 = [0u32; HIST_BINS];
    let mut h3 = [0u32; HIST_BINS];
    let mut sad_sum = 0u64;
    let mut anchor_sum = 0u64;

    for dy in 0..full_h {
        let sy = dy * 4;
        let r0 = &src[sy * stride..sy * stride + full_w * 4];
        let r1 = &src[(sy + 1) * stride..(sy + 1) * stride + full_w * 4];
        let r2 = &src[(sy + 2) * stride..(sy + 2) * stride + full_w * 4];
        let r3 = &src[(sy + 3) * stride..(sy + 3) * stride + full_w * 4];
        let out_row = &mut targets.dst[dy * dst_w..(dy + 1) * dst_w];

        downscale_4x4_row_u16(r0, r1, r2, r3, shift, &mut out_row[..full_w]);

        if rem_w > 0 {
            let x0 = full_w * 4;
            let mut sum = 0u32;
            for oy in 0..4 {
                for &p in &src[(sy + oy) * stride + x0..(sy + oy) * stride + src_w] {
                    sum += u32::from((p >> shift).min(255));
                }
            }
            #[allow(clippy::cast_possible_truncation)]
            let cnt = (rem_w * 4) as u32;
            #[allow(clippy::cast_possible_truncation)]
            {
                out_row[full_w] = ((sum + cnt / 2) / cnt) as u8;
            }
        }

        if need_hist {
            accum_hist_row(out_row, &mut h0, &mut h1, &mut h2, &mut h3);
        }
        if let Some(prev_buf) = targets.prev {
            sad_sum += row_sad_u32(out_row, &prev_buf[dy * dst_w..(dy + 1) * dst_w]);
        }
        if let Some(anchor_buf) = targets.anchor {
            anchor_sum += row_sad_u32(out_row, &anchor_buf[dy * dst_w..(dy + 1) * dst_w]);
        }
    }

    if rem_h > 0 {
        let out_row = &mut targets.dst[full_h * dst_w..(full_h + 1) * dst_w];
        downscale_rem_row_u16(src, src_w, stride, shift, full_h * 4, rem_h, out_row);
        if need_hist {
            accum_hist_row(out_row, &mut h0, &mut h1, &mut h2, &mut h3);
        }
        if let Some(prev_buf) = targets.prev {
            sad_sum += row_sad_u32(out_row, &prev_buf[full_h * dst_w..(full_h + 1) * dst_w]);
        }
        if let Some(anchor_buf) = targets.anchor {
            anchor_sum += row_sad_u32(out_row, &anchor_buf[full_h * dst_w..(full_h + 1) * dst_w]);
        }
    }

    if let Some(hist_out) = targets.hist {
        merge_hist_banks(hist_out, &h0, &h1, &h2, &h3);
    }

    let sad_norm = if targets.prev.is_some() {
        normalize_sad_sum(sad_sum, targets.dst.len())
    } else {
        0.0
    };
    let anchor_norm = if targets.anchor.is_some() {
        normalize_sad_sum(anchor_sum, targets.dst.len())
    } else {
        0.0
    };
    (sad_norm, anchor_norm)
}

/// Fused `u16 -> u8` downshift + L1-hot 4-bank histogram + L1-hot SAD against `prev` and `anchor`.
fn copy_tight_u16(
    src: &[u16],
    width: usize,
    height: usize,
    stride: usize,
    shift: u8,
    targets: PlaneTargets<'_>,
) -> (f32, f32) {
    let mut h0 = [0u32; HIST_BINS];
    let mut h1 = [0u32; HIST_BINS];
    let mut h2 = [0u32; HIST_BINS];
    let mut h3 = [0u32; HIST_BINS];
    let need_hist = targets.hist.is_some();
    let mut sad_sum = 0u64;
    let mut anchor_sum = 0u64;

    for y in 0..height {
        let row = &src[y * stride..y * stride + width];
        let out_row = &mut targets.dst[y * width..(y + 1) * width];
        for (out_px, &px) in out_row.iter_mut().zip(row.iter()) {
            #[allow(clippy::cast_possible_truncation)]
            {
                *out_px = (px >> shift).min(255) as u8;
            }
        }
        if let Some(prev_buf) = targets.prev {
            sad_sum += row_sad_u32(out_row, &prev_buf[y * width..(y + 1) * width]);
        }
        if let Some(anchor_buf) = targets.anchor {
            anchor_sum += row_sad_u32(out_row, &anchor_buf[y * width..(y + 1) * width]);
        }
        if need_hist {
            accum_hist_row(out_row, &mut h0, &mut h1, &mut h2, &mut h3);
        }
    }

    if let Some(hist_out) = targets.hist {
        merge_hist_banks(hist_out, &h0, &h1, &h2, &h3);
    }

    let sad_norm = if targets.prev.is_some() {
        normalize_sad_sum(sad_sum, targets.dst.len())
    } else {
        0.0
    };
    let anchor_norm = if targets.anchor.is_some() {
        normalize_sad_sum(anchor_sum, targets.dst.len())
    } else {
        0.0
    };
    (sad_norm, anchor_norm)
}

/// Auto-vectorizable 32-byte chunked row SAD (`u16` local accumulator fits 32×255 = 8160).
#[inline]
fn row_sad_u32(a: &[u8], b: &[u8]) -> u64 {
    let mut sum = 0u64;
    let (a_chunks, a_rem) = a.as_chunks::<32>();
    let (b_chunks, b_rem) = b.as_chunks::<32>();
    for (ca, cb) in a_chunks.iter().zip(b_chunks.iter()) {
        let mut local = 0u16;
        for i in 0..32 {
            local += u16::from(ca[i].abs_diff(cb[i]));
        }
        sum += u64::from(local);
    }
    for (&pa, &pb) in a_rem.iter().zip(b_rem.iter()) {
        sum += u64::from(pa.abs_diff(pb));
    }
    sum
}

#[inline]
fn normalized_hist_diff(a: &[u32; HIST_BINS], b: &[u32; HIST_BINS], num_px: usize) -> f32 {
    if num_px == 0 {
        return 0.0;
    }
    let mut diff = 0u64;
    for i in 0..HIST_BINS {
        diff += u64::from(a[i].abs_diff(b[i]));
    }
    #[allow(clippy::cast_possible_truncation)]
    {
        ((diff as f64) / (num_px as f64)) as f32
    }
}

/// Direct 8×8 block SAD (auto-vectorizes cleanly per 8-byte row).
#[inline]
fn block_sad_8x8(cur_blk: &[u8; 64], prev: &[u8], w: usize, px0: usize, py0: usize) -> u32 {
    let mut sad = 0u32;
    let mut off = py0 * w + px0;
    for crow in cur_blk.as_chunks::<8>().0 {
        let prow = &prev[off..off + 8];
        let mut row_sad = 0u32;
        for i in 0..8 {
            row_sad += u32::from(crow[i].abs_diff(prow[i]));
        }
        sad += row_sad;
        off += w;
    }
    sad
}

/// Single-block fallback for tiny working planes (`w < 8 || h < 8`, e.g. 16×16 in quarter-res).
#[cold]
fn scxvid_small_plane_ratio(cur: &[u8], prev: &[u8]) -> f32 {
    let len_u64 = cur.len() as u64;
    let sum: u64 = cur.iter().map(|&p| u64::from(p)).sum();
    #[allow(clippy::cast_possible_truncation)]
    let mean = ((sum + len_u64 / 2) / len_u64) as u8;
    let intra_dev: u64 = cur.iter().map(|&p| u64::from(p.abs_diff(mean))).sum();
    let intra_limit = intra_dev.saturating_add(len_u64.saturating_mul(8));
    let inter_sad: u64 = cur
        .iter()
        .zip(prev.iter())
        .map(|(&a, &b)| u64::from(a.abs_diff(b)))
        .sum();
    if inter_sad <= intra_limit { 0.0 } else { 1.0 }
}

/// `SCXvid`-like macroblock motion-compensated SAD vs intra block deviation.
///
/// Uses 8×8 blocks on the working plane (equivalent to 32×32 on 1080p at 1/4 res) and evaluates a
/// 9-point `[-4, 0, +4]` motion vector search around each block starting with `(0, 0)` and
/// early-exiting as soon as inter SAD beats the intra threshold. For tiny working planes smaller
/// than 8×8, evaluates the full plane as a single block.
fn scxvid_intra_block_ratio(cur: &[u8], prev: &[u8], w: usize, h: usize) -> f32 {
    const BLK: usize = 8;
    const SEARCH_ORDER: [(isize, isize); 9] = [
        (0, 0),
        (-4, 0),
        (4, 0),
        (0, -4),
        (0, 4),
        (-4, -4),
        (4, -4),
        (-4, 4),
        (4, 4),
    ];

    let Some(plane_len) = w.checked_mul(h) else {
        return 0.0;
    };
    if plane_len == 0 || cur.len() < plane_len || prev.len() < plane_len {
        return 0.0;
    }
    if w < BLK || h < BLK {
        return scxvid_small_plane_ratio(&cur[..plane_len], &prev[..plane_len]);
    }

    let cols = w / BLK;
    let rows = h / BLK;
    let total_blocks = cols * rows;
    let mut intra_blocks = 0u32;
    let mut cur_blk = [0u8; 64];

    for by in 0..rows {
        let y0 = by * BLK;
        let y_off = y0 * w;
        let y_interior = y0 >= 4 && y0 + BLK + 4 <= h;
        for bx in 0..cols {
            let x0 = bx * BLK;
            let interior = y_interior && x0 >= 4 && x0 + BLK + 4 <= w;

            // Load 8x8 current block into flat 64-byte stack array.
            let mut row_off = y_off + x0;
            for dst_row in cur_blk.as_chunks_mut::<BLK>().0 {
                dst_row.copy_from_slice(&cur[row_off..row_off + BLK]);
                row_off += w;
            }

            // Full 16-byte vectorizable sum and intra deviation over the 64-byte block.
            let mut sum = 0u16;
            for &p in &cur_blk {
                sum += u16::from(p);
            }
            #[allow(clippy::cast_possible_truncation)]
            let mean = ((sum + 32) >> 6) as u8;
            let mut intra_dev = 0u16;
            for &p in &cur_blk {
                intra_dev += u16::from(p.abs_diff(mean));
            }
            let intra_limit = u32::from(intra_dev) + 512;

            // (0,0)-first 9-point motion-compensated inter SAD with early exit.
            let mut is_intra = true;
            if interior {
                for &(mx, my) in &SEARCH_ORDER {
                    let px0 = x0.wrapping_add_signed(mx);
                    let py0 = y0.wrapping_add_signed(my);
                    if block_sad_8x8(&cur_blk, prev, w, px0, py0) <= intra_limit {
                        is_intra = false;
                        break;
                    }
                }
            } else {
                for &(mx, my) in &SEARCH_ORDER {
                    let Some(py0) = y0.checked_add_signed(my) else {
                        continue;
                    };
                    if py0 + BLK > h {
                        continue;
                    }
                    let Some(px0) = x0.checked_add_signed(mx) else {
                        continue;
                    };
                    if px0 + BLK > w {
                        continue;
                    }
                    if block_sad_8x8(&cur_blk, prev, w, px0, py0) <= intra_limit {
                        is_intra = false;
                        break;
                    }
                }
            }

            if is_intra {
                intra_blocks += 1;
            }
        }
    }

    (intra_blocks as f32) / (total_blocks as f32)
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
}
