//! Real-time audio time-stretching trait and pure-Rust WSOLA reference implementation.
//!
//! # Reference Stretcher Choice: Pitch-Preserving WSOLA
//!
//! [`WsolaTimeStretcher`] implements **Waveform Similarity Overlap-Add (WSOLA)** rather than
//! simple linear/cubic resampling:
//! - **Subtitle-timing clarity:** Speech and dialogue remain intelligible from `0.25x` up to
//!   `4.0x` (`0.25x`, `0.5x`, `0.75x`, `1.25x`, `1.5x`, `2.0x`, `3.0x`, `4.0x`) because voice pitch
//!   is preserved (no chipmunk/slow-mo shift).
//! - **Pure Rust & zero dependencies:** Uses only `std`, no `unsafe`, and pre-allocates all
//!   working buffers in [`WsolaTimeStretcher::new`] so [`AudioTimeStretcher::process`] performs
//!   **0 heap allocations**.
//! - **Fast real-time cost:** Uses a two-stage coarse-to-fine similarity search (stride 4, then
//!   local ±3 refinement) over a 20 ms window with 10 ms raised-cosine COLA crossfade.
//! - **Bit-identical 1.0x pass-through:** At `speed == 1.0` with empty internal queues, input
//!   samples are copied directly to output bit-for-bit with zero algorithmic latency.

use crate::{DEFAULT_PLAYBACK_SPEED, snap_playback_speed};

/// Result of one [`AudioTimeStretcher::process`] call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StretchOutcome {
    /// Number of interleaved input **frames** consumed from `input`.
    pub input_frames_consumed: usize,
    /// Number of interleaved output **frames** written into `output`.
    pub output_frames_written: usize,
}

/// Real-time audio time-stretching interface for variable-speed playback (`0.25x` .. `4.0x`),
/// designed for `audio-out` (e.g. WASAPI callback pipeline) to implement or wrap.
///
/// Buffers are interleaved `f32` samples with [`Self::channels`] samples per frame.
/// Implementations must be allocation-free inside [`Self::process`] after construction.
pub trait AudioTimeStretcher: Send {
    /// Sets the target playback speed multiplier (e.g. `0.25`, `0.5`, `0.75`, `1.0`, `1.25`,
    /// `1.5`, `2.0`, `3.0`, `4.0`).
    fn set_speed(&mut self, speed: f64);

    /// Returns the active playback speed multiplier.
    #[must_use]
    fn speed(&self) -> f64;

    /// Returns the configured sample rate in Hz.
    #[must_use]
    fn sample_rate(&self) -> u32;

    /// Returns the configured interleaved channel count.
    #[must_use]
    fn channels(&self) -> usize;

    /// Returns the algorithmic latency in output frames (used for A/V clock compensation).
    #[must_use]
    fn latency_frames(&self) -> usize;

    /// Clears internal overlap/history buffers (call on seek or transport stop).
    fn reset(&mut self);

    /// Stretches interleaved `f32` `input` into interleaved `f32` `output` with zero heap
    /// allocations.
    ///
    /// At `speed == 1.0` with no buffered tail, implementations should pass samples through
    /// bit-identically.
    fn process(&mut self, input: &[f32], output: &mut [f32]) -> StretchOutcome;
}

/// Pure-Rust, allocation-free, pitch-preserving WSOLA reference [`AudioTimeStretcher`].
#[derive(Debug, Clone)]
pub struct WsolaTimeStretcher {
    sample_rate: u32,
    channels: usize,
    speed: f64,
    win_frames: usize,
    syn_hop: usize,
    search_radius: usize,
    fade_in: Vec<f32>,
    in_buf: Vec<f32>,
    in_frames: usize,
    in_cap_frames: usize,
    out_buf: Vec<f32>,
    out_read: usize,
    out_write: usize,
    out_cap_frames: usize,
    prev_tail: Vec<f32>,
    has_prev: bool,
    ana_pos: f64,
    out_seg_ring: [(usize, f64); 16],
    out_seg_head: usize,
    out_seg_len: usize,
    last_src_advanced: f64,
    // Pre-allocated Stage-1 search scratch for `ch >= 3` (zero heap allocations in `process`).
    planar_prev: Vec<f32>,
    planar_in: Vec<f32>,
    prefix_e: Vec<f64>,
    planar_prev_stride: usize,
    planar_in_stride: usize,
}

impl WsolaTimeStretcher {
    /// Creates a new WSOLA stretcher pre-allocated for `sample_rate` Hz and `channels`.
    ///
    /// All internal buffers are allocated up front; subsequent calls to
    /// [`AudioTimeStretcher::process`] perform zero heap allocations.
    #[must_use]
    pub fn new(sample_rate: u32, channels: usize) -> Self {
        let sr = sample_rate.clamp(8_000, 384_000);
        let ch = channels.max(1);
        // 20 ms analysis window (even frame count), 10 ms synthesis hop, 5 ms search radius.
        let raw_win = ((sr as usize) * 20 / 1_000).max(64);
        let win_frames = raw_win + (raw_win & 1);
        let syn_hop = win_frames / 2;
        let search_radius = ((sr as usize) * 5 / 1_000).max(16);

        let mut fade_in = Vec::with_capacity(syn_hop);
        let denom = syn_hop as f64;
        for i in 0..syn_hop {
            let phase = std::f64::consts::PI * (i as f64) / denom;
            #[allow(clippy::cast_possible_truncation)]
            let w = (0.5 * (1.0 - phase.cos())) as f32;
            fade_in.push(w);
        }

        let in_cap_frames = 8 * win_frames + 4 * search_radius;
        let out_cap_frames = 4 * win_frames;

        let max_n_steps = syn_hop.div_ceil(4);
        let max_n_cand = (2 * search_radius) / 4 + 1;
        let planar_in_stride = if ch >= 3 {
            max_n_cand + max_n_steps + 16
        } else {
            0
        };
        let planar_prev_stride = if ch >= 3 { max_n_steps } else { 0 };
        let (planar_prev, planar_in, prefix_e) = if ch >= 3 {
            (
                vec![0.0; ch * planar_prev_stride],
                vec![0.0; ch * planar_in_stride],
                vec![0.0; planar_in_stride + 1],
            )
        } else {
            (Vec::new(), Vec::new(), Vec::new())
        };

        Self {
            sample_rate: sr,
            channels: ch,
            speed: DEFAULT_PLAYBACK_SPEED,
            win_frames,
            syn_hop,
            search_radius,
            fade_in,
            in_buf: vec![0.0; in_cap_frames * ch],
            in_frames: 0,
            in_cap_frames,
            out_buf: vec![0.0; out_cap_frames * ch],
            out_read: 0,
            out_write: 0,
            out_cap_frames,
            prev_tail: vec![0.0; syn_hop * ch],
            has_prev: false,
            ana_pos: 0.0,
            out_seg_ring: [(0, DEFAULT_PLAYBACK_SPEED); 16],
            out_seg_head: 0,
            out_seg_len: 0,
            last_src_advanced: 0.0,
            planar_prev,
            planar_in,
            prefix_e,
            planar_prev_stride,
            planar_in_stride,
        }
    }

    /// Exact fractional source frames represented by the output written during the most recent
    /// [`AudioTimeStretcher::process`] call (accounting for hop-0 `1.0x` latency and buffered
    /// speed segments).
    #[inline]
    #[must_use]
    pub const fn last_src_advanced(&self) -> f64 {
        self.last_src_advanced
    }

    #[inline]
    fn push_out_segment(&mut self, frames: usize, rate: f64) {
        if frames == 0 {
            return;
        }
        if self.out_seg_len < self.out_seg_ring.len() {
            let tail = (self.out_seg_head + self.out_seg_len) & 15;
            self.out_seg_ring[tail] = (frames, rate);
            self.out_seg_len += 1;
        } else {
            // Merge into last slot if ring somehow fills (cap is 8 hops <= 16 slots).
            let last = (self.out_seg_head + self.out_seg_len - 1) & 15;
            let (prev_f, prev_r) = self.out_seg_ring[last];
            let total_f = prev_f + frames;
            let weighted = (prev_f as f64 * prev_r + frames as f64 * rate) / (total_f as f64);
            self.out_seg_ring[last] = (total_f, weighted);
        }
    }

    #[inline]
    fn consume_out_segments(&mut self, mut frames: usize) -> f64 {
        let mut src_adv = 0.0_f64;
        while frames > 0 && self.out_seg_len > 0 {
            let head = self.out_seg_head;
            let (seg_f, seg_r) = self.out_seg_ring[head];
            if seg_f <= frames {
                src_adv += (seg_f as f64) * seg_r;
                frames -= seg_f;
                self.out_seg_head = (head + 1) & 15;
                self.out_seg_len -= 1;
            } else {
                src_adv += (frames as f64) * seg_r;
                self.out_seg_ring[head].0 = seg_f - frames;
                frames = 0;
            }
        }
        if frames > 0 {
            src_adv += (frames as f64) * self.speed;
        }
        src_adv
    }

    /// Upper bound on WSOLA algorithmic latency (`syn_hop`) across all non-1.0x speeds.
    ///
    /// Unlike [`AudioTimeStretcher::latency_frames`], this never drops to `0` at `1.0x` bypass,
    /// so downstream FIFO capacities allocated at startup remain sufficient when speed changes
    /// dynamically on the real-time thread.
    #[must_use]
    pub const fn max_latency_frames(&self) -> usize {
        self.syn_hop
    }

    /// Maximum input staging capacity (frames) that WSOLA can buffer before synthesizing a hop.
    #[must_use]
    pub const fn max_refill_frames(&self) -> usize {
        self.in_cap_frames
    }

    #[inline]
    fn out_available(&self) -> usize {
        self.out_write - self.out_read
    }

    #[inline]
    fn compact_out_if_needed(&mut self) {
        if self.out_read == self.out_write {
            self.out_read = 0;
            self.out_write = 0;
        } else if self.out_cap_frames - self.out_write < self.syn_hop && self.out_read > 0 {
            let rem = self.out_write - self.out_read;
            let ch = self.channels;
            self.out_buf
                .copy_within(self.out_read * ch..self.out_write * ch, 0);
            self.out_read = 0;
            self.out_write = rem;
        }
    }

    #[inline]
    fn similarity_score_mono(prev: &[f32], cand_slice: &[f32], step: usize, end: usize) -> f32 {
        let mut dot0 = 0.0f32;
        let mut dot1 = 0.0f32;
        let mut dot2 = 0.0f32;
        let mut dot3 = 0.0f32;
        let mut eng0 = 0.0f32;
        let mut eng1 = 0.0f32;
        let mut eng2 = 0.0f32;
        let mut eng3 = 0.0f32;

        let step4 = step * 4;
        let mut off = 0usize;
        while off + step4 <= end {
            let a0 = prev[off];
            let b0 = cand_slice[off];
            let a1 = prev[off + step];
            let b1 = cand_slice[off + step];
            let a2 = prev[off + step * 2];
            let b2 = cand_slice[off + step * 2];
            let a3 = prev[off + step * 3];
            let b3 = cand_slice[off + step * 3];
            dot0 += a0 * b0;
            eng0 += b0 * b0;
            dot1 += a1 * b1;
            eng1 += b1 * b1;
            dot2 += a2 * b2;
            eng2 += b2 * b2;
            dot3 += a3 * b3;
            eng3 += b3 * b3;
            off += step4;
        }
        let mut dot = (dot0 + dot1) + (dot2 + dot3);
        let mut energy = 1e-12f32 + (eng0 + eng1) + (eng2 + eng3);
        while off < end {
            let a = prev[off];
            let b = cand_slice[off];
            dot += a * b;
            energy += b * b;
            off += step;
        }
        (dot * dot.abs()) / energy
    }

    #[inline]
    fn similarity_score_stereo(prev: &[f32], cand_slice: &[f32], step: usize, end: usize) -> f32 {
        let mut dot0 = 0.0f32;
        let mut dot1 = 0.0f32;
        let mut dot2 = 0.0f32;
        let mut dot3 = 0.0f32;
        let mut eng0 = 0.0f32;
        let mut eng1 = 0.0f32;
        let mut eng2 = 0.0f32;
        let mut eng3 = 0.0f32;

        let step2 = step * 2;
        let step3 = step * 3;
        let step4 = step * 4;
        let mut off = 0usize;
        while off + step4 <= end {
            let s1 = off + step;
            let s2 = off + step2;
            let s3 = off + step3;
            let al0 = prev[off];
            let ar0 = prev[off + 1];
            let bl0 = cand_slice[off];
            let br0 = cand_slice[off + 1];
            let al1 = prev[s1];
            let ar1 = prev[s1 + 1];
            let bl1 = cand_slice[s1];
            let br1 = cand_slice[s1 + 1];
            let al2 = prev[s2];
            let ar2 = prev[s2 + 1];
            let bl2 = cand_slice[s2];
            let br2 = cand_slice[s2 + 1];
            let al3 = prev[s3];
            let ar3 = prev[s3 + 1];
            let bl3 = cand_slice[s3];
            let br3 = cand_slice[s3 + 1];
            dot0 += al0 * bl0 + ar0 * br0;
            eng0 += bl0 * bl0 + br0 * br0;
            dot1 += al1 * bl1 + ar1 * br1;
            eng1 += bl1 * bl1 + br1 * br1;
            dot2 += al2 * bl2 + ar2 * br2;
            eng2 += bl2 * bl2 + br2 * br2;
            dot3 += al3 * bl3 + ar3 * br3;
            eng3 += bl3 * bl3 + br3 * br3;
            off += step4;
        }
        let mut dot = (dot0 + dot1) + (dot2 + dot3);
        let mut energy = 1e-12f32 + (eng0 + eng1) + (eng2 + eng3);
        while off + 1 < end {
            let al = prev[off];
            let ar = prev[off + 1];
            let bl = cand_slice[off];
            let br = cand_slice[off + 1];
            dot += al * bl + ar * br;
            energy += bl * bl + br * br;
            off += step;
        }
        (dot * dot.abs()) / energy
    }

    /// Evaluates a signed, strictly monotonic similarity metric `dot * |dot| / energy` between
    /// `prev_tail` and `in_buf[cand..cand + syn_hop]`. Because `sign(d) * (d / sqrt(e))^2` is
    /// strictly increasing in `d / sqrt(e)` for all `e > 0`, its `argmax` is identical to
    /// `dot / energy.sqrt()` without paying for `sqrt` on every candidate.
    #[inline]
    fn similarity_score_monotonic(&self, cand: usize, sample_stride: usize) -> f32 {
        let ch = self.channels;
        let step = sample_stride * ch;
        let end = self.syn_hop * ch;
        let prev = &self.prev_tail[..end];
        let cand_slice = &self.in_buf[cand * ch..cand * ch + end];

        if ch == 1 {
            return Self::similarity_score_mono(prev, cand_slice, step, end);
        }
        if ch == 2 {
            return Self::similarity_score_stereo(prev, cand_slice, step, end);
        }

        let mut dot = 0.0f32;
        let mut energy = 1e-12f32;
        let mut off = 0usize;
        while off + ch <= end {
            let a = &prev[off..off + ch];
            let b = &cand_slice[off..off + ch];
            for c in 0..ch {
                dot += a[c] * b[c];
                energy += b[c] * b[c];
            }
            off += step;
        }
        (dot * dot.abs()) / energy
    }

    #[inline]
    fn similarity_score_coarse16_stereo(&self, c0: usize) -> [f32; 16] {
        // Evaluates 16 Stage-1 stereo candidates (`c0 + 4*lane`, lane 0..16) in one pass over
        // `prev_tail`, sliding a 23-frame register/L1 window so each `(L, R)` sample and its
        // energy are loaded/squared once across overlapping candidates instead of 16 times.
        const STRIDE_SAMPLES: usize = 4;
        const CH: usize = 2;
        const STEP: usize = STRIDE_SAMPLES * CH;

        let n_steps = self.syn_hop.div_ceil(STRIDE_SAMPLES);
        if n_steps == 0 {
            return [0.0; 16];
        }
        let prev_end = (n_steps - 1) * STEP + CH;
        let in_start = c0 * CH;
        let in_end = in_start + (n_steps + 14) * STEP + CH;
        let prev = &self.prev_tail[..prev_end];
        let in_slice = &self.in_buf[in_start..in_end];

        let mut dot = [0.0f32; 16];
        let mut eng = [1e-12f32; 16];
        let mut buf_l = [0.0f32; 23];
        let mut buf_r = [0.0f32; 23];
        let mut buf_e = [0.0f32; 23];

        let mut k = 0usize;
        if n_steps >= 8 {
            for i in 0..15 {
                let off = i * STEP;
                let cl = in_slice[off];
                let cr = in_slice[off + 1];
                buf_l[i] = cl;
                buf_r[i] = cr;
                buf_e[i] = cl * cl + cr * cr;
            }
            while k + 8 <= n_steps {
                let load_base = (k + 15) * STEP;
                for j in 0..8 {
                    let off = load_base + j * STEP;
                    let cl = in_slice[off];
                    let cr = in_slice[off + 1];
                    buf_l[15 + j] = cl;
                    buf_r[15 + j] = cr;
                    buf_e[15 + j] = cl * cl + cr * cr;
                }
                for step in 0..8 {
                    let p_off = (k + step) * STEP;
                    let al = prev[p_off];
                    let ar = prev[p_off + 1];
                    let wl = &buf_l[step..step + 16];
                    let wr = &buf_r[step..step + 16];
                    let we = &buf_e[step..step + 16];
                    for lane in 0..16 {
                        dot[lane] += al * wl[lane] + ar * wr[lane];
                        eng[lane] += we[lane];
                    }
                }
                buf_l.copy_within(8..23, 0);
                buf_r.copy_within(8..23, 0);
                buf_e.copy_within(8..23, 0);
                k += 8;
            }
        }
        while k < n_steps {
            let p_off = k * STEP;
            let al = prev[p_off];
            let ar = prev[p_off + 1];
            let base = k * STEP;
            for lane in 0..16 {
                let off = base + lane * STEP;
                let cl = in_slice[off];
                let cr = in_slice[off + 1];
                dot[lane] += al * cl + ar * cr;
                eng[lane] += cl * cl + cr * cr;
            }
            k += 1;
        }

        let mut out = [0.0f32; 16];
        for lane in 0..16 {
            out[lane] = (dot[lane] * dot[lane].abs()) / eng[lane];
        }
        out
    }

    #[inline]
    fn similarity_score_coarse8_stereo(&self, c0: usize) -> [f32; 8] {
        // Evaluates 8 Stage-1 stereo candidates (`c0 + 4*lane`, lane 0..8) in one pass over
        // `prev_tail` with 8 independent vectorizable accumulator lanes.
        const STRIDE_SAMPLES: usize = 4;
        const CH: usize = 2;
        const STEP: usize = STRIDE_SAMPLES * CH;

        let n_steps = self.syn_hop.div_ceil(STRIDE_SAMPLES);
        let prev_end = n_steps.saturating_sub(1) * STEP + CH;
        let in_start = c0 * CH;
        let in_end = in_start + (n_steps + 7) * STEP;
        let prev = &self.prev_tail[..prev_end];
        let in_slice = &self.in_buf[in_start..in_end];

        let mut dot = [0.0f32; 8];
        let mut eng = [1e-12f32; 8];
        let mut k = 0usize;
        while k + 1 < n_steps {
            let p0 = k * STEP;
            let p1 = p0 + STEP;
            let al0 = prev[p0];
            let ar0 = prev[p0 + 1];
            let al1 = prev[p1];
            let ar1 = prev[p1 + 1];

            let mut bl0 = [0.0f32; 8];
            let mut br0 = [0.0f32; 8];
            let mut bl1 = [0.0f32; 8];
            let mut br1 = [0.0f32; 8];
            let base0 = k * STEP;
            for lane in 0..8 {
                let off0 = base0 + lane * STEP;
                let off1 = off0 + STEP;
                bl0[lane] = in_slice[off0];
                br0[lane] = in_slice[off0 + 1];
                bl1[lane] = in_slice[off1];
                br1[lane] = in_slice[off1 + 1];
            }
            for lane in 0..8 {
                let cl0 = bl0[lane];
                let cr0 = br0[lane];
                let cl1 = bl1[lane];
                let cr1 = br1[lane];
                dot[lane] += (al0 * cl0 + ar0 * cr0) + (al1 * cl1 + ar1 * cr1);
                eng[lane] += (cl0 * cl0 + cr0 * cr0) + (cl1 * cl1 + cr1 * cr1);
            }
            k += 2;
        }
        if k < n_steps {
            let p0 = k * STEP;
            let al = prev[p0];
            let ar = prev[p0 + 1];
            let base = k * STEP;
            for lane in 0..8 {
                let off = base + lane * STEP;
                let cl = in_slice[off];
                let cr = in_slice[off + 1];
                dot[lane] += al * cl + ar * cr;
                eng[lane] += cl * cl + cr * cr;
            }
        }

        let mut out = [0.0f32; 8];
        for lane in 0..8 {
            out[lane] = (dot[lane] * dot[lane].abs()) / eng[lane];
        }
        out
    }

    #[inline]
    fn find_best_fine_stereo(&self, refine_lo: usize, refine_hi: usize) -> usize {
        // Evaluates up to 8 contiguous Stage-2 candidates (`refine_lo..=refine_hi`, sample stride 2)
        // in a single pass over `prev_tail`, loading each `in_buf` window contiguously.
        const STRIDE_SAMPLES: usize = 2;
        const CH: usize = 2;
        const STEP: usize = STRIDE_SAMPLES * CH;

        let count = refine_hi.saturating_sub(refine_lo) + 1;
        if count == 0 || count > 8 {
            let mut best = refine_lo;
            let mut best_s = f32::NEG_INFINITY;
            for cand in refine_lo..=refine_hi {
                let s = self.similarity_score_monotonic(cand, STRIDE_SAMPLES);
                if s > best_s {
                    best_s = s;
                    best = cand;
                }
            }
            return best;
        }
        let n_steps = self.syn_hop.div_ceil(STRIDE_SAMPLES);
        let prev_end = n_steps.saturating_sub(1) * STEP + CH;
        let in_start = refine_lo * CH;
        let in_end = in_start + n_steps.saturating_sub(1) * STEP + 8 * CH;
        if in_end > self.in_buf.len() {
            let mut best = refine_lo;
            let mut best_s = f32::NEG_INFINITY;
            for cand in refine_lo..=refine_hi {
                let s = self.similarity_score_monotonic(cand, STRIDE_SAMPLES);
                if s > best_s {
                    best_s = s;
                    best = cand;
                }
            }
            return best;
        }
        let prev = &self.prev_tail[..prev_end];
        let in_slice = &self.in_buf[in_start..in_end];

        let mut dot = [0.0f32; 8];
        let mut eng = [1e-12f32; 8];
        for k in 0..n_steps {
            let p_off = k * STEP;
            let in_off = k * STEP;
            let al = prev[p_off];
            let ar = prev[p_off + 1];
            let w = &in_slice[in_off..in_off + 16];
            for lane in 0..8 {
                let cl = w[lane * 2];
                let cr = w[lane * 2 + 1];
                dot[lane] += al * cl + ar * cr;
                eng[lane] += cl * cl + cr * cr;
            }
        }

        let mut fine_best = refine_lo;
        let mut fine_score = f32::NEG_INFINITY;
        for lane in 0..count {
            let s = (dot[lane] * dot[lane].abs()) / eng[lane];
            if s > fine_score {
                fine_score = s;
                fine_best = refine_lo + lane;
            }
        }
        fine_best
    }

    fn pack_multichannel_stage1(&mut self, lo: usize, n_steps: usize, n_total: usize) {
        let ch = self.channels;
        let p_stride = self.planar_prev_stride;
        for k in 0..n_steps {
            let src = &self.prev_tail[k * 4 * ch..k * 4 * ch + ch];
            for c in 0..ch {
                self.planar_prev[c * p_stride + k] = src[c];
            }
        }
        let in_stride = self.planar_in_stride;
        self.prefix_e[0] = 0.0;
        let mut acc_e = 0.0_f64;
        let mut f_off = lo * ch;
        for m in 0..n_total {
            let src = &self.in_buf[f_off..f_off + ch];
            let mut fe = 0.0_f64;
            for c in 0..ch {
                let v = src[c];
                self.planar_in[c * in_stride + m] = v;
                fe += f64::from(v) * f64::from(v);
            }
            acc_e += fe;
            self.prefix_e[m + 1] = acc_e;
            f_off += 4 * ch;
        }
    }

    #[inline]
    fn score_planar_window(
        prefix_e: &[f64],
        dot: f32,
        cand_idx: usize,
        n_steps: usize,
        lo: usize,
        best_score: &mut f32,
        best_cand: &mut usize,
    ) {
        #[allow(clippy::cast_possible_truncation)]
        let eng = ((prefix_e[cand_idx + n_steps] - prefix_e[cand_idx]) as f32).max(0.0) + 1e-12;
        let s = (dot * dot.abs()) / eng;
        if s > *best_score {
            *best_score = s;
            *best_cand = lo + cand_idx * 4;
        }
    }

    fn find_best_match_multichannel(&mut self, lo: usize, hi: usize) -> usize {
        let ch = self.channels;
        let n_steps = self.syn_hop.div_ceil(4);
        let num_cand = (hi - lo) / 4 + 1;
        let n_total = num_cand + n_steps - 1;
        let max_in_frame = lo + (n_total - 1) * 4;
        if n_steps == 0
            || n_steps > self.planar_prev_stride
            || n_total > self.planar_in_stride
            || max_in_frame >= self.in_buf.len() / ch
        {
            return self.find_best_match_scalar(lo, hi);
        }

        self.pack_multichannel_stage1(lo, n_steps, n_total);
        let p_stride = self.planar_prev_stride;
        let in_stride = self.planar_in_stride;
        let mut best_cand = lo;
        let mut best_score = f32::NEG_INFINITY;
        let mut j = 0usize;

        while j + 16 <= num_cand {
            let mut dot = [0.0f32; 16];
            for c in 0..ch {
                let p_row = &self.planar_prev[c * p_stride..c * p_stride + n_steps];
                let in_row = &self.planar_in[c * in_stride..];
                for (k, &a) in p_row.iter().enumerate() {
                    let w = &in_row[j + k..j + k + 16];
                    for lane in 0..16 {
                        dot[lane] += a * w[lane];
                    }
                }
            }
            for (lane, &d) in dot.iter().enumerate() {
                Self::score_planar_window(
                    &self.prefix_e,
                    d,
                    j + lane,
                    n_steps,
                    lo,
                    &mut best_score,
                    &mut best_cand,
                );
            }
            j += 16;
        }

        while j + 4 <= num_cand {
            let mut dot = [0.0f32; 4];
            for c in 0..ch {
                let p_row = &self.planar_prev[c * p_stride..c * p_stride + n_steps];
                let in_row = &self.planar_in[c * in_stride..];
                for (k, &a) in p_row.iter().enumerate() {
                    let w = &in_row[j + k..j + k + 4];
                    for lane in 0..4 {
                        dot[lane] += a * w[lane];
                    }
                }
            }
            for (lane, &d) in dot.iter().enumerate() {
                Self::score_planar_window(
                    &self.prefix_e,
                    d,
                    j + lane,
                    n_steps,
                    lo,
                    &mut best_score,
                    &mut best_cand,
                );
            }
            j += 4;
        }

        while j < num_cand {
            let mut dot = 0.0f32;
            for c in 0..ch {
                let p_row = &self.planar_prev[c * p_stride..c * p_stride + n_steps];
                let in_row = &self.planar_in[c * in_stride..];
                for (k, &a) in p_row.iter().enumerate() {
                    dot += a * in_row[j + k];
                }
            }
            Self::score_planar_window(
                &self.prefix_e,
                dot,
                j,
                n_steps,
                lo,
                &mut best_score,
                &mut best_cand,
            );
            j += 1;
        }

        // Stage 2: fine refinement across the <= 8 candidates around `best_cand` (stride 2).
        let refine_lo = best_cand.saturating_sub(3).max(lo);
        let refine_hi = (best_cand + 3).min(hi);
        self.find_best_fine_multichannel(refine_lo, refine_hi)
    }

    fn find_best_fine_multichannel(&self, refine_lo: usize, refine_hi: usize) -> usize {
        const STRIDE_SAMPLES: usize = 2;
        let ch = self.channels;
        let count = refine_hi.saturating_sub(refine_lo) + 1;
        if count == 0 || count > 8 {
            return self.find_best_fine_scalar(refine_lo, refine_hi);
        }
        let n_steps = self.syn_hop.div_ceil(STRIDE_SAMPLES);
        let step = STRIDE_SAMPLES * ch;
        let in_start = refine_lo * ch;
        let in_needed = n_steps.saturating_sub(1) * step + count * ch;
        if in_start + in_needed > self.in_buf.len() {
            return self.find_best_fine_scalar(refine_lo, refine_hi);
        }

        let prev = &self.prev_tail[..n_steps.saturating_sub(1) * step + ch];
        let in_slice = &self.in_buf[in_start..in_start + in_needed];
        let mut dot = [0.0f32; 8];
        let mut eng = [1e-12f32; 8];
        for k in 0..n_steps {
            let p_base = k * step;
            let in_base = k * step;
            let a_frame = &prev[p_base..p_base + ch];
            let w_block = &in_slice[in_base..in_base + count * ch];
            for lane in 0..count {
                let b_frame = &w_block[lane * ch..lane * ch + ch];
                let mut d_lane = 0.0f32;
                let mut e_lane = 0.0f32;
                for c in 0..ch {
                    let b = b_frame[c];
                    d_lane += a_frame[c] * b;
                    e_lane += b * b;
                }
                dot[lane] += d_lane;
                eng[lane] += e_lane;
            }
        }

        let mut fine_best = refine_lo;
        let mut fine_score = f32::NEG_INFINITY;
        for lane in 0..count {
            let s = (dot[lane] * dot[lane].abs()) / eng[lane];
            if s > fine_score {
                fine_score = s;
                fine_best = refine_lo + lane;
            }
        }
        fine_best
    }

    fn find_best_fine_scalar(&self, refine_lo: usize, refine_hi: usize) -> usize {
        let mut fine_best = refine_lo;
        let mut fine_score = f32::NEG_INFINITY;
        for cand in refine_lo..=refine_hi {
            let s = self.similarity_score_monotonic(cand, 2);
            if s > fine_score {
                fine_score = s;
                fine_best = cand;
            }
        }
        fine_best
    }

    fn find_best_match_scalar(&self, lo: usize, hi: usize) -> usize {
        let mut best_cand = lo;
        let mut best_score = f32::NEG_INFINITY;
        let mut c = lo;
        while c <= hi {
            let s = self.similarity_score_monotonic(c, 4);
            if s > best_score {
                best_score = s;
                best_cand = c;
            }
            c += 4;
        }
        let refine_lo = best_cand.saturating_sub(3).max(lo);
        let refine_hi = (best_cand + 3).min(hi);
        self.find_best_fine_scalar(refine_lo, refine_hi)
    }

    fn find_best_match(&mut self, lo: usize, hi: usize) -> usize {
        if lo >= hi {
            return lo;
        }
        if self.channels >= 3 {
            return self.find_best_match_multichannel(lo, hi);
        }
        // Stage 1: coarse search (stride 4 frames, sample stride 4).
        let mut best_cand = lo;
        let mut best_score = f32::NEG_INFINITY;
        let mut c = lo;
        if self.channels == 2 {
            while c + 60 <= hi {
                let scores = self.similarity_score_coarse16_stereo(c);
                for (lane, &s) in scores.iter().enumerate() {
                    if s > best_score {
                        best_score = s;
                        best_cand = c + lane * 4;
                    }
                }
                c += 64;
            }
            while c + 28 <= hi {
                let scores = self.similarity_score_coarse8_stereo(c);
                for (lane, &s) in scores.iter().enumerate() {
                    if s > best_score {
                        best_score = s;
                        best_cand = c + lane * 4;
                    }
                }
                c += 32;
            }
        }
        while c <= hi {
            let s = self.similarity_score_monotonic(c, 4);
            if s > best_score {
                best_score = s;
                best_cand = c;
            }
            c += 4;
        }
        // Stage 2: fine refinement around best coarse candidate (stride 1, sample stride 2).
        let refine_lo = best_cand.saturating_sub(3).max(lo);
        let refine_hi = (best_cand + 3).min(hi);
        if self.channels == 2 {
            return self.find_best_fine_stereo(refine_lo, refine_hi);
        }
        self.find_best_fine_scalar(refine_lo, refine_hi)
    }

    /// Synthesizes one `syn_hop` block into `out_buf` if enough input frames are buffered.
    fn synthesize_one_hop(&mut self) -> bool {
        self.compact_out_if_needed();
        if self.out_cap_frames - self.out_write < self.syn_hop {
            return false;
        }

        let ch = self.channels;
        let ana_hop = (self.syn_hop as f64) * self.speed;

        if !self.has_prev {
            if self.in_frames < self.win_frames {
                return false;
            }
            let out_off = self.out_write * ch;
            let hop_samples = self.syn_hop * ch;
            self.out_buf[out_off..out_off + hop_samples]
                .copy_from_slice(&self.in_buf[..hop_samples]);
            self.prev_tail[..hop_samples]
                .copy_from_slice(&self.in_buf[hop_samples..self.win_frames * ch]);
            self.out_write += self.syn_hop;
            // Hop 0 copies raw 1:1 PCM (`in_buf[..syn_hop]`), so its effective source rate is 1.0x
            // regardless of the configured target playback speed.
            self.push_out_segment(self.syn_hop, DEFAULT_PLAYBACK_SPEED);
            self.has_prev = true;
            self.ana_pos = ana_hop;
            return true;
        }

        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let nom = self.ana_pos.round().max(0.0) as usize;
        let lo = nom.saturating_sub(self.search_radius);
        let hi = nom + self.search_radius;
        if self.in_frames < hi + self.win_frames {
            return false;
        }

        let best = self.find_best_match(lo, hi);
        let out_base = self.out_write * ch;
        let in_base = best * ch;

        if ch == 2 {
            let out_slice = &mut self.out_buf[out_base..out_base + self.syn_hop * 2];
            let prev_slice = &self.prev_tail[..self.syn_hop * 2];
            let in_slice = &self.in_buf[in_base..in_base + self.syn_hop * 2];
            for (i, &w_in) in self.fade_in.iter().enumerate() {
                let w_out = 1.0 - w_in;
                let row = i * 2;
                out_slice[row] = prev_slice[row] * w_out + in_slice[row] * w_in;
                out_slice[row + 1] = prev_slice[row + 1] * w_out + in_slice[row + 1] * w_in;
            }
        } else {
            for (i, &w_in) in self.fade_in.iter().enumerate() {
                let w_out = 1.0 - w_in;
                let row = i * ch;
                for c in 0..ch {
                    self.out_buf[out_base + row + c] =
                        self.prev_tail[row + c] * w_out + self.in_buf[in_base + row + c] * w_in;
                }
            }
        }

        let tail_start = (best + self.syn_hop) * ch;
        let tail_end = (best + self.win_frames) * ch;
        self.prev_tail[..self.syn_hop * ch].copy_from_slice(&self.in_buf[tail_start..tail_end]);
        self.out_write += self.syn_hop;
        self.push_out_segment(self.syn_hop, self.speed);
        self.ana_pos += ana_hop;

        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let discard = (self.ana_pos.floor().max(0.0) as usize).saturating_sub(self.search_radius);
        let drop = discard.min(self.in_frames);
        if drop > 0 {
            let rem = self.in_frames - drop;
            if rem > 0 {
                self.in_buf.copy_within(drop * ch..self.in_frames * ch, 0);
            }
            self.in_frames = rem;
            self.ana_pos -= drop as f64;
        }

        true
    }

    #[inline(never)]
    fn process_stretched(&mut self, input: &[f32], output: &mut [f32]) -> StretchOutcome {
        let ch = self.channels;
        let total_in_frames = input.len() / ch;
        let total_out_frames = output.len() / ch;
        if total_out_frames == 0 {
            return StretchOutcome::default();
        }

        let mut in_consumed = 0usize;
        let mut out_written = 0usize;

        while out_written < total_out_frames {
            // 1. Drain any already-synthesized output first.
            let avail = self.out_available();
            if avail > 0 {
                let take = avail.min(total_out_frames - out_written);
                let src_start = self.out_read * ch;
                let dst_start = out_written * ch;
                output[dst_start..dst_start + take * ch]
                    .copy_from_slice(&self.out_buf[src_start..src_start + take * ch]);
                self.out_read += take;
                out_written += take;
                self.last_src_advanced += self.consume_out_segments(take);
                if out_written == total_out_frames {
                    break;
                }
            }

            // 2. Feed input frames into internal staging buffer, sanitizing non-finite samples
            //    so NaN/Inf cannot poison WSOLA overlap buffers.
            let in_rem = total_in_frames - in_consumed;
            let in_space = self.in_cap_frames - self.in_frames;
            let feed = in_rem.min(in_space);
            if feed > 0 {
                let src_start = in_consumed * ch;
                let dst_start = self.in_frames * ch;
                let n_samples = feed * ch;
                for (dst, &src) in self.in_buf[dst_start..dst_start + n_samples]
                    .iter_mut()
                    .zip(&input[src_start..src_start + n_samples])
                {
                    *dst = if src.is_finite() { src } else { 0.0 };
                }
                self.in_frames += feed;
                in_consumed += feed;
            }

            // 3. Synthesize one hop; if not enough input yet, we are done for this call.
            if !self.synthesize_one_hop() {
                break;
            }
        }

        StretchOutcome {
            input_frames_consumed: in_consumed,
            output_frames_written: out_written,
        }
    }
}

impl AudioTimeStretcher for WsolaTimeStretcher {
    fn set_speed(&mut self, speed: f64) {
        self.speed = snap_playback_speed(speed);
    }

    #[inline]
    fn speed(&self) -> f64 {
        self.speed
    }

    #[inline]
    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    #[inline]
    fn channels(&self) -> usize {
        self.channels
    }

    #[inline]
    fn latency_frames(&self) -> usize {
        if self.speed.to_bits() == DEFAULT_PLAYBACK_SPEED.to_bits()
            && self.out_available() == 0
            && !self.has_prev
        {
            0
        } else {
            self.syn_hop
        }
    }

    fn reset(&mut self) {
        self.in_frames = 0;
        self.out_read = 0;
        self.out_write = 0;
        self.has_prev = false;
        self.ana_pos = 0.0;
        self.out_seg_head = 0;
        self.out_seg_len = 0;
        self.last_src_advanced = 0.0;
        self.prev_tail.fill(0.0);
    }

    #[inline]
    fn process(&mut self, input: &[f32], output: &mut [f32]) -> StretchOutcome {
        self.last_src_advanced = 0.0;
        // Exact bit-identical 1.0x pass-through when no WSOLA history is buffered.
        if self.speed.to_bits() == DEFAULT_PLAYBACK_SPEED.to_bits()
            && self.out_read == self.out_write
            && self.in_frames == 0
            && !self.has_prev
        {
            let ch = self.channels;
            let min_samples = input.len().min(output.len());
            let (n, copy_len) = match ch {
                2 => {
                    let frames = min_samples >> 1;
                    (frames, frames << 1)
                }
                1 => (min_samples, min_samples),
                _ => {
                    let frames = min_samples / ch;
                    (frames, frames * ch)
                }
            };
            if copy_len > 0 {
                output[..copy_len].copy_from_slice(&input[..copy_len]);
            }
            self.last_src_advanced = n as f64;
            return StretchOutcome {
                input_frames_consumed: n,
                output_frames_written: n,
            };
        }

        self.process_stretched(input, output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bypass_1_0x_fast_path_matches_all_channel_counts_and_unaligned_slices() {
        for ch in [1usize, 2, 6, 8] {
            let mut s = WsolaTimeStretcher::new(48_000, ch);
            // Unaligned tail sample: must copy only whole frames and leave tail untouched.
            let input: Vec<f32> = (0..(ch * 5 + ch.saturating_sub(1)))
                .map(|i| i as f32 * 0.125)
                .collect();
            let mut output = vec![-9.0f32; ch * 4 + ch.saturating_sub(1)];
            let res = s.process(&input, &mut output);
            assert_eq!(res.input_frames_consumed, 4);
            assert_eq!(res.output_frames_written, 4);
            assert_eq!(&output[..ch * 4], &input[..ch * 4]);
            for &tail in &output[ch * 4..] {
                assert_eq!(tail.to_bits(), (-9.0f32).to_bits());
            }

            // Empty output slice returns 0 frames cleanly.
            let empty_res = s.process(&input, &mut []);
            assert_eq!(empty_res, StretchOutcome::default());
        }
    }

    #[test]
    fn extreme_sample_rate_and_nan_inf_inputs_are_safe() {
        let s = WsolaTimeStretcher::new(u32::MAX, 64);
        assert_eq!(s.sample_rate(), 384_000);
        assert_eq!(s.channels(), 64);
        let mut s_low = WsolaTimeStretcher::new(0, 0);
        assert_eq!(s_low.sample_rate(), 8_000);
        assert_eq!(s_low.channels(), 1);
        s_low.set_speed(1.5);

        let mut input = vec![0.25f32; 2_000];
        input[10] = f32::NAN;
        input[11] = f32::INFINITY;
        input[12] = f32::NEG_INFINITY;
        let mut out = vec![0.0f32; 2_000];
        let res = s_low.process(&input, &mut out);
        assert!(res.output_frames_written > 0);
        for &v in &out[..res.output_frames_written] {
            assert!(v.is_finite(), "WSOLA emitted non-finite sample {v}");
        }
    }

    #[test]
    fn monotonic_similarity_matches_sqrt_argmax_exactly() {
        let mut s = WsolaTimeStretcher::new(48_000, 2);
        s.set_speed(1.5);
        for i in 0..s.prev_tail.len() {
            s.prev_tail[i] = ((i as f32) * 0.043).sin() * 0.6;
        }
        for i in 0..s.in_buf.len() {
            s.in_buf[i] = ((i as f32) * 0.043 + 0.3).sin() * 0.6;
        }
        let lo = 100usize;
        let hi = lo + 2 * s.search_radius;
        for stride in [2usize, 4usize] {
            let mut best_fast = lo;
            let mut best_fast_score = f32::NEG_INFINITY;
            let mut best_ref = lo;
            let mut best_ref_score = f32::NEG_INFINITY;
            for cand in lo..=hi {
                let fast = s.similarity_score_monotonic(cand, stride);
                if fast > best_fast_score {
                    best_fast_score = fast;
                    best_fast = cand;
                }
                let mut dot = 0.0f32;
                let mut eng = 1e-12f32;
                let mut i = 0;
                while i < s.syn_hop {
                    let off = i * 2;
                    let a = s.prev_tail[off];
                    let b = s.in_buf[cand * 2 + off];
                    dot += a * b;
                    eng += b * b;
                    i += stride;
                }
                let ref_score = dot / eng.sqrt();
                if ref_score > best_ref_score {
                    best_ref_score = ref_score;
                    best_ref = cand;
                }
            }
            assert_eq!(best_fast, best_ref, "stride {stride} argmax mismatch");
        }
    }

    #[test]
    fn wsola_3x_and_4x_small_chunks_make_forward_progress_without_deadlock() {
        let sr = 48_000u32;
        let ch = 2usize;
        let total_in_frames = 48_000usize;
        let mut sine = Vec::with_capacity(total_in_frames * ch);
        for n in 0..total_in_frames {
            #[allow(clippy::cast_possible_truncation)]
            let v = (2.0 * std::f64::consts::PI * 440.0 * (n as f64) / f64::from(sr)).sin() as f32
                * 0.5;
            sine.push(v);
            sine.push(v);
        }

        for speed in [3.0_f64, 4.0_f64] {
            let mut s = WsolaTimeStretcher::new(sr, ch);
            s.set_speed(speed);
            assert_eq!(s.speed().to_bits(), speed.to_bits());

            let mut in_pos = 0usize;
            let mut rendered = Vec::new();
            let mut chunk_out = vec![0.0f32; 128 * ch];
            let mut iters = 0usize;
            while in_pos < total_in_frames {
                iters += 1;
                assert!(iters < 5_000, "WSOLA stalled on small chunks at {speed}x");
                let end = (in_pos + 128).min(total_in_frames);
                let res = s.process(&sine[in_pos * ch..end * ch], &mut chunk_out);
                in_pos += res.input_frames_consumed;
                rendered.extend_from_slice(&chunk_out[..res.output_frames_written * ch]);
                if res.input_frames_consumed == 0 && res.output_frames_written == 0 {
                    break;
                }
            }
            loop {
                let res = s.process(&[], &mut chunk_out);
                rendered.extend_from_slice(&chunk_out[..res.output_frames_written * ch]);
                if res.output_frames_written == 0 {
                    break;
                }
            }

            assert_eq!(
                in_pos, total_in_frames,
                "must consume all input at {speed}x"
            );
            let out_frames = rendered.len() / ch;
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let expected = (total_in_frames as f64 / speed) as usize;
            let len_err = (out_frames as f64 - expected as f64).abs() / (expected as f64);
            assert!(
                len_err < 0.05,
                "length err {len_err:.3} at {speed}x (got {out_frames}, expected ~{expected})"
            );
            for &sample in &rendered {
                assert!(sample.is_finite());
            }
        }
    }

    #[test]
    fn wsola_supports_36_channels_without_clamping() {
        let ch = 36usize;
        let mut s = WsolaTimeStretcher::new(48_000, ch);
        assert_eq!(s.channels(), ch);

        let frames = 1024usize;
        let mut input = vec![0.0f32; frames * ch];
        for f in 0..frames {
            for c in 0..ch {
                input[f * ch + c] = ((f as f32) * 0.01 + (c as f32) * 0.05).sin() * 0.5;
            }
        }

        // 1.0x pass-through must match frame count and samples across all 36 channels.
        let mut passthrough = vec![0.0f32; frames * ch];
        let res_1x = s.process(&input, &mut passthrough);
        assert_eq!(res_1x.input_frames_consumed, frames);
        assert_eq!(res_1x.output_frames_written, frames);
        assert_eq!(passthrough, input);

        // 2.0x stretch across 36 channels must finish cleanly without panic or channel mismatch.
        s.set_speed(2.0);
        let mut stretched = Vec::new();
        let mut out_chunk = vec![0.0f32; 512 * ch];
        let total_frames = 48_000usize;
        let long_in: Vec<f32> = input
            .iter()
            .copied()
            .cycle()
            .take(total_frames * ch)
            .collect();
        let mut pos = 0usize;
        while pos < total_frames {
            let end = (pos + 256).min(total_frames);
            let res = s.process(&long_in[pos * ch..end * ch], &mut out_chunk);
            pos += res.input_frames_consumed;
            stretched.extend_from_slice(&out_chunk[..res.output_frames_written * ch]);
            if res.input_frames_consumed == 0 && res.output_frames_written == 0 {
                break;
            }
        }
        assert_eq!(pos, total_frames);
        let out_frames = stretched.len() / ch;
        let expected = total_frames / 2;
        let err = (out_frames as f64 - expected as f64).abs() / expected as f64;
        assert!(err < 0.05, "unexpected 36ch 2.0x length err {err}");
    }

    #[test]
    fn max_latency_and_refill_budget_cover_high_rate_4x() {
        for sr in [192_000u32, 384_000u32] {
            let mut s = WsolaTimeStretcher::new(sr, 2);
            assert_eq!(s.latency_frames(), 0);
            assert!(
                s.max_latency_frames() >= (sr as usize) * 10 / 1_000,
                "max_latency_frames must remain non-zero at 1.0x for {sr} Hz"
            );
            assert!(s.max_refill_frames() >= s.max_latency_frames() * 8);
            s.set_speed(4.0);
            assert_eq!(s.latency_frames(), s.max_latency_frames());
        }
    }

    #[test]
    fn w14_p1_multichannel_similarity_correlates_non_fl_channels_when_fl_is_silent() {
        const SR: u32 = 48_000;
        const PERIOD: usize = 120; // 400 Hz period in samples at 48 kHz

        for (ch, active_ch) in [(2usize, 1usize), (6usize, 2usize)] {
            let mut s = WsolaTimeStretcher::new(SR, ch);
            s.set_speed(1.5);
            // Channel 0 (FL) is completely silent; only `active_ch` (FR or 5.1 FC) has signal.
            let fill_wave = |buf: &mut [f32], frames: usize, start_phase_frame: usize| {
                buf.fill(0.0);
                for f in 0..frames {
                    let phase = 2.0 * std::f32::consts::PI * ((f + start_phase_frame) as f32)
                        / (PERIOD as f32);
                    buf[f * ch + active_ch] = phase.sin() * 0.7;
                }
            };
            let prev_len = s.syn_hop;
            fill_wave(&mut s.prev_tail, prev_len, 0);
            let in_frames = s.in_cap_frames;
            fill_wave(&mut s.in_buf, in_frames, 37);

            // Search window covering at least one full period starting slightly offset from `lo`.
            let lo = 200usize;
            let hi = lo + PERIOD * 2;
            let best = s.find_best_match(lo, hi);

            // True aligned phase: `(best + 37) % PERIOD == 0` -> `best` must match phase 0 within +/- 2 samples.
            let phase_err = (best + 37) % PERIOD;
            let wrapped_err = phase_err.min(PERIOD - phase_err);
            assert!(
                wrapped_err <= 2,
                "ch={ch}, active_ch={active_ch}: find_best_match returned {best} (phase error {wrapped_err} samples; expected aligned period)"
            );
            assert!(
                s.similarity_score_monotonic(best, 2) > 1.0,
                "score must be strongly positive rather than tying at 0.0"
            );
        }
    }

    #[test]
    fn multichannel_simd_search_matches_scalar_reference_at_192khz_8ch() {
        const SR: u32 = 192_000;
        const CH: usize = 8;

        let mut s = WsolaTimeStretcher::new(SR, CH);
        s.set_speed(2.0);
        let lo = s.search_radius;
        let hi = lo + 2 * s.search_radius;
        let target_offset = lo + 37;
        // Construct a unique-peak modulated chirp + harmonic signal so there is no exact
        // periodic tie across search_radius, then verify Stage 1 + Stage 2 match scalar exactly.
        let fill_aperiodic = |buf: &mut [f32], frames: usize, shift: usize| {
            let sr = f64::from(SR);
            #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
            for f in 0..frames {
                let t = ((f + shift) as f64) / sr;
                let carrier = (2.0 * std::f64::consts::PI * (310.0 * t + 6500.0 * t * t)).sin();
                let mod_env = 0.6 + 0.4 * (2.0 * std::f64::consts::PI * 37.0 * t).cos();
                for c in 0..CH {
                    let v = (carrier * mod_env * (0.4 + 0.04 * (c as f64))).sin() * 0.5;
                    buf[f * CH + c] = v as f32;
                }
            }
        };
        fill_aperiodic(&mut s.prev_tail, s.syn_hop, target_offset);
        fill_aperiodic(&mut s.in_buf, s.in_cap_frames, 0);

        let scalar_best = s.find_best_match_scalar(lo, hi);
        let fast_best = s.find_best_match(lo, hi);
        assert_eq!(scalar_best, target_offset);
        assert_eq!(
            fast_best, scalar_best,
            "192kHz 8ch fast_best={fast_best} diverged from scalar_best={scalar_best}"
        );
        // Check hop-0 segment rate tracking emits exact 1.0x for hop 0 then 2.0x for hop 1.
        s.reset();
        let mut total_in = vec![0.0f32; SR as usize * CH / 2];
        for (i, sample) in total_in.iter_mut().enumerate() {
            let f = i / CH;
            let c = i % CH;
            *sample = ((f as f32) * 0.013 + (c as f32) * 0.1).sin() * 0.4;
        }
        let mut out = vec![0.0f32; s.syn_hop * CH];
        let r0 = s.process(&total_in, &mut out);
        assert_eq!(r0.output_frames_written, s.syn_hop);
        assert!((s.last_src_advanced() - s.syn_hop as f64).abs() < 1e-6);

        let r1 = s.process(&total_in[r0.input_frames_consumed * CH..], &mut out);
        assert_eq!(r1.output_frames_written, s.syn_hop);
        assert!((s.last_src_advanced() - (s.syn_hop as f64) * 2.0).abs() < 1e-6);
    }
}
