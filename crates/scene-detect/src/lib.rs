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

const HIST_BINS: usize = 64;
const ROLLING_WINDOW: usize = 16;
const INITIAL_KEYFRAME_CAP: usize = 512;

/// Streaming pure-Rust scene-cut detector.
///
/// Reuses all internal plane buffers and keyframe storage across frames so steady-state
/// `push_frame` performs zero heap allocations.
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
    scratch_u8: Vec<u8>,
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
            scratch_u8: Vec::new(),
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
        self.scratch_u8.clear();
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

        if self.frame_count == 0 {
            self.init_dimensions(width, height);
        } else if width != self.src_w || height != self.src_h {
            return Err(SceneDetectError::DimensionMismatch {
                expected_w: self.src_w,
                expected_h: self.src_h,
                actual_w: width,
                actual_h: height,
            });
        }

        let frame_idx = self.frame_count;
        self.frame_count = self.frame_count.saturating_add(1);

        let need_hist =
            self.config.mode != DetectionMode::ScxvidBlockSad || self.config.suppress_flashes;
        let sad_norm =
            self.rotate_and_fill_plane(y_plane, width, height, stride, frame_idx, need_hist);

        // Frame 0 is always a keyframe (matches Aegisub / WWXD / `SCXvid` convention).
        if frame_idx == 0 {
            self.keyframes.push(0);
            self.last_keyframe = 0;
            return Ok(FrameMetrics {
                frame_index: 0,
                sad_norm: 0.0,
                hist_diff: 0.0,
                intra_ratio: 0.0,
                confirmed_keyframe: Some(0),
            });
        }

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
        if self.resolve_pending_candidate(num_px, need_hist, &mut confirmed_keyframe) {
            return Ok(FrameMetrics {
                frame_index: frame_idx,
                sad_norm,
                hist_diff,
                intra_ratio,
                confirmed_keyframe: None,
            });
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
                confirmed_keyframe = Some(frame_idx);
                self.reset_rolling_sad();
            }
        } else if frame_idx.saturating_sub(self.last_keyframe) >= self.config.min_scene_len {
            self.push_rolling_sad(sad_norm);
        }

        Ok(FrameMetrics {
            frame_index: frame_idx,
            sad_norm,
            hist_diff,
            intra_ratio,
            confirmed_keyframe,
        })
    }

    /// Pushes one 10-bit or 12-bit (`u16`) luma frame (`width` × `height`, row stride `stride`
    /// in `u16` elements, `bit_depth` typically `10` or `12`).
    ///
    /// Samples are downshifted to 8-bit into an internal reusable buffer so steady-state calls
    /// perform zero heap allocations.
    ///
    /// # Errors
    /// Returns [`SceneDetectError`] if dimensions/stride/buffer length are invalid or if
    /// dimensions change mid-stream.
    pub fn push_frame_u16(
        &mut self,
        y_plane: &[u16],
        width: usize,
        height: usize,
        stride: usize,
        bit_depth: u8,
    ) -> Result<FrameMetrics, SceneDetectError> {
        validate_frame(y_plane.len(), width, height, stride)?;

        let mut scratch = std::mem::take(&mut self.scratch_u8);
        scratch.resize(width * height, 0);
        let shift = bit_depth.saturating_sub(8);
        for y in 0..height {
            let src_row = &y_plane[y * stride..y * stride + width];
            let dst_row = &mut scratch[y * width..(y + 1) * width];
            for (dst, &px) in dst_row.iter_mut().zip(src_row.iter()) {
                #[allow(clippy::cast_possible_truncation)]
                {
                    *dst = (px >> shift).min(255) as u8;
                }
            }
        }
        let res = self.push_frame(&scratch, width, height, width);
        self.scratch_u8 = scratch;
        res
    }

    /// Finalizes the stream, flushing any unconfirmed trailing candidate, and returns all
    /// detected keyframe numbers.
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
        if let Some(cand) = self.pending_candidate
            && cand.saturating_sub(self.last_keyframe) >= self.config.min_scene_len
        {
            let mut kfs = Vec::with_capacity(self.keyframes.len() + 1);
            kfs.extend_from_slice(&self.keyframes);
            kfs.push(cand);
            return keyframes::write_aegisub_keyframes(&kfs, fps);
        }
        keyframes::write_aegisub_keyframes(&self.keyframes, fps)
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

    fn rotate_and_fill_plane(
        &mut self,
        y_plane: &[u8],
        width: usize,
        height: usize,
        stride: usize,
        frame_idx: u32,
        need_hist: bool,
    ) -> f32 {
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

        let compute_sad = frame_idx > 0;
        if self.config.quarter_res && width >= 8 && height >= 8 {
            downscale_4x4_and_hist(
                y_plane,
                stride,
                self.work_w,
                self.work_h,
                &mut self.cur_plane,
                compute_sad.then_some(self.prev_plane.as_slice()),
                need_hist.then_some(&mut self.cur_hist),
            )
        } else {
            copy_tight_and_hist(
                y_plane,
                width,
                height,
                stride,
                &mut self.cur_plane,
                need_hist.then_some(&mut self.cur_hist),
            );
            if compute_sad {
                normalized_sad(&self.cur_plane, &self.prev_plane)
            } else {
                0.0
            }
        }
    }

    /// Returns `true` if `push_frame` should return early without evaluating a new cut
    /// (either a 1–2 frame flash was suppressed, or we are waiting 1 more frame to check).
    fn resolve_pending_candidate(
        &mut self,
        num_px: usize,
        need_hist: bool,
        confirmed_keyframe: &mut Option<u32>,
    ) -> bool {
        let Some(cand) = self.pending_candidate else {
            return false;
        };
        let back_sad = normalized_sad(&self.cur_plane, &self.anchor_plane);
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

    fn init_dimensions(&mut self, width: usize, height: usize) {
        self.src_w = width;
        self.src_h = height;
        if self.config.quarter_res && width >= 8 && height >= 8 {
            self.work_w = width / 4;
            self.work_h = height / 4;
        } else {
            self.work_w = width;
            self.work_h = height;
        }
        let n = self.work_w * self.work_h;
        self.cur_plane.resize(n, 0);
        self.prev_plane.resize(n, 0);
        self.anchor_plane.resize(n, 0);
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

/// Decoupled auto-vectorizable 4×4 box-filter downscale + L1-hot 4-bank unrolled 64-bin histogram
/// + fused L1-hot SAD against `prev`.
fn downscale_4x4_and_hist(
    src: &[u8],
    stride: usize,
    dst_w: usize,
    dst_h: usize,
    dst: &mut [u8],
    prev: Option<&[u8]>,
    hist: Option<&mut [u32; HIST_BINS]>,
) -> f32 {
    let mut h0 = [0u32; HIST_BINS];
    let mut h1 = [0u32; HIST_BINS];
    let mut h2 = [0u32; HIST_BINS];
    let mut h3 = [0u32; HIST_BINS];
    let need_hist = hist.is_some();
    let mut sad_sum = 0u64;

    for dy in 0..dst_h {
        let sy = dy * 4;
        let r0 = &src[sy * stride..sy * stride + dst_w * 4];
        let r1 = &src[(sy + 1) * stride..(sy + 1) * stride + dst_w * 4];
        let r2 = &src[(sy + 2) * stride..(sy + 2) * stride + dst_w * 4];
        let r3 = &src[(sy + 3) * stride..(sy + 3) * stride + dst_w * 4];
        let out_row = &mut dst[dy * dst_w..(dy + 1) * dst_w];

        let c0 = r0.as_chunks::<4>().0;
        let c1 = r1.as_chunks::<4>().0;
        let c2 = r2.as_chunks::<4>().0;
        let c3 = r3.as_chunks::<4>().0;

        // Pass 1: Pure vectorizable 4x4 box-filter vertical + horizontal u16 sums into out_row.
        for (out_px, (((p0, p1), p2), p3)) in out_row
            .iter_mut()
            .zip(c0.iter().zip(c1.iter()).zip(c2.iter()).zip(c3.iter()))
        {
            let v0 = u16::from(p0[0]) + u16::from(p1[0]) + u16::from(p2[0]) + u16::from(p3[0]);
            let v1 = u16::from(p0[1]) + u16::from(p1[1]) + u16::from(p2[1]) + u16::from(p3[1]);
            let v2 = u16::from(p0[2]) + u16::from(p1[2]) + u16::from(p2[2]) + u16::from(p3[2]);
            let v3 = u16::from(p0[3]) + u16::from(p1[3]) + u16::from(p2[3]) + u16::from(p3[3]);
            #[allow(clippy::cast_possible_truncation)]
            {
                *out_px = ((v0 + v1 + v2 + v3 + 8) >> 4) as u8;
            }
        }

        // Pass 2: 4-bank unrolled histogram over out_row while hot in L1 cache.
        if need_hist {
            let (chunks, rem) = out_row.as_chunks::<4>();
            for c in chunks {
                h0[usize::from(c[0] >> 2)] += 1;
                h1[usize::from(c[1] >> 2)] += 1;
                h2[usize::from(c[2] >> 2)] += 1;
                h3[usize::from(c[3] >> 2)] += 1;
            }
            for &px in rem {
                h0[usize::from(px >> 2)] += 1;
            }
        }

        // Pass 3: Fused SAD over out_row while still hot in L1 cache.
        if let Some(prev_buf) = prev {
            let prev_row = &prev_buf[dy * dst_w..(dy + 1) * dst_w];
            sad_sum += row_sad_u32(out_row, prev_row);
        }
    }

    if let Some(hist_out) = hist {
        for i in 0..HIST_BINS {
            hist_out[i] = h0[i] + h1[i] + h2[i] + h3[i];
        }
    }

    if prev.is_some() && !dst.is_empty() {
        let denom = (dst.len() as f64) * 255.0;
        #[allow(clippy::cast_possible_truncation)]
        {
            ((sad_sum as f64) / denom) as f32
        }
    } else {
        0.0
    }
}

fn copy_tight_and_hist(
    src: &[u8],
    width: usize,
    height: usize,
    stride: usize,
    dst: &mut [u8],
    hist: Option<&mut [u32; HIST_BINS]>,
) {
    let mut h0 = [0u32; HIST_BINS];
    let mut h1 = [0u32; HIST_BINS];
    let mut h2 = [0u32; HIST_BINS];
    let mut h3 = [0u32; HIST_BINS];
    let need_hist = hist.is_some();

    for y in 0..height {
        let row = &src[y * stride..y * stride + width];
        let out_row = &mut dst[y * width..(y + 1) * width];
        out_row.copy_from_slice(row);
        if need_hist {
            let (chunks, rem) = out_row.as_chunks::<4>();
            for c in chunks {
                h0[usize::from(c[0] >> 2)] += 1;
                h1[usize::from(c[1] >> 2)] += 1;
                h2[usize::from(c[2] >> 2)] += 1;
                h3[usize::from(c[3] >> 2)] += 1;
            }
            for &px in rem {
                h0[usize::from(px >> 2)] += 1;
            }
        }
    }

    if let Some(hist_out) = hist {
        for i in 0..HIST_BINS {
            hist_out[i] = h0[i] + h1[i] + h2[i] + h3[i];
        }
    }
}

/// Auto-vectorizable 32-byte chunked row SAD.
#[inline]
fn row_sad_u32(a: &[u8], b: &[u8]) -> u64 {
    let mut sum = 0u64;
    let (a_chunks, a_rem) = a.as_chunks::<32>();
    let (b_chunks, b_rem) = b.as_chunks::<32>();
    for (ca, cb) in a_chunks.iter().zip(b_chunks.iter()) {
        let mut local = 0u32;
        for i in 0..32 {
            local += u32::from(ca[i].abs_diff(cb[i]));
        }
        sum += u64::from(local);
    }
    for (&pa, &pb) in a_rem.iter().zip(b_rem.iter()) {
        sum += u64::from(pa.abs_diff(pb));
    }
    sum
}

/// Auto-vectorizable normalized SAD in `0.0..=1.0`.
#[inline]
fn normalized_sad(a: &[u8], b: &[u8]) -> f32 {
    if a.is_empty() {
        return 0.0;
    }
    let sum = row_sad_u32(a, b);
    let denom = (a.len() as f64) * 255.0;
    #[allow(clippy::cast_possible_truncation)]
    {
        ((sum as f64) / denom) as f32
    }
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

/// `SCXvid`-like macroblock motion-compensated SAD vs intra block deviation.
///
/// Uses 8×8 blocks on the working plane (equivalent to 32×32 on 1080p at 1/4 res) and evaluates a
/// 9-point `[-4, 0, +4]` motion vector search around each block starting with `(0, 0)` and
/// early-exiting as soon as inter SAD beats the intra threshold.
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

    if w < BLK || h < BLK {
        return 0.0;
    }

    let cols = w / BLK;
    let rows = h / BLK;
    let mut total_blocks = 0u32;
    let mut intra_blocks = 0u32;
    let mut cur_blk = [0u8; 64];

    for by in 0..rows {
        let y0 = by * BLK;
        for bx in 0..cols {
            let x0 = bx * BLK;
            total_blocks += 1;

            // Load 8x8 current block into contiguous 64-byte stack array.
            let mut sum = 0u32;
            for dy in 0..BLK {
                let row = &cur[(y0 + dy) * w + x0..(y0 + dy) * w + x0 + BLK];
                let dst = &mut cur_blk[dy * BLK..(dy + 1) * BLK];
                dst.copy_from_slice(row);
                for &p in row {
                    sum += u32::from(p);
                }
            }
            #[allow(clippy::cast_possible_truncation)]
            let mean = (sum >> 6) as u8;
            let mut intra_dev = 0u32;
            for &p in &cur_blk {
                intra_dev += u32::from(p.abs_diff(mean));
            }
            let intra_limit = intra_dev.saturating_add(512);

            // (0,0)-first 9-point motion-compensated inter SAD with early exit.
            let mut is_intra = true;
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
                let mut sad = 0u32;
                for dy in 0..BLK {
                    let crow = &cur_blk[dy * BLK..(dy + 1) * BLK];
                    let prow = &prev[(py0 + dy) * w + px0..(py0 + dy) * w + px0 + BLK];
                    for i in 0..BLK {
                        sad += u32::from(crow[i].abs_diff(prow[i]));
                    }
                }
                if sad <= intra_limit {
                    is_intra = false;
                    break;
                }
            }

            if is_intra {
                intra_blocks += 1;
            }
        }
    }

    if total_blocks == 0 {
        return 0.0;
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
}
