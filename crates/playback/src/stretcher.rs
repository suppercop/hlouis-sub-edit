//! Real-time audio time-stretching trait and pure-Rust WSOLA reference implementation.
//!
//! # Reference Stretcher Choice: Pitch-Preserving WSOLA
//!
//! [`WsolaTimeStretcher`] implements **Waveform Similarity Overlap-Add (WSOLA)** rather than
//! simple linear/cubic resampling:
//! - **Subtitle-timing clarity:** Speech and dialogue remain intelligible at `0.5x`, `0.75x`,
//!   `1.25x`, `1.5x`, and `2.0x` because voice pitch is preserved (no chipmunk/slow-mo shift).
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

/// Real-time audio time-stretching interface for variable-speed playback (`0.5x` .. `2.0x`),
/// designed for `audio-out` (e.g. WASAPI callback pipeline) to implement or wrap.
///
/// Buffers are interleaved `f32` samples with [`Self::channels`] samples per frame.
/// Implementations must be allocation-free inside [`Self::process`] after construction.
pub trait AudioTimeStretcher: Send {
    /// Sets the target playback speed multiplier (e.g. `0.5`, `0.75`, `1.0`, `1.25`, `1.5`, `2.0`).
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
}

impl WsolaTimeStretcher {
    /// Creates a new WSOLA stretcher pre-allocated for `sample_rate` Hz and `channels`.
    ///
    /// All internal buffers are allocated up front; subsequent calls to
    /// [`AudioTimeStretcher::process`] perform zero heap allocations.
    #[must_use]
    pub fn new(sample_rate: u32, channels: usize) -> Self {
        let sr = sample_rate.max(8_000);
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

        let in_cap_frames = 4 * win_frames + 2 * search_radius;
        let out_cap_frames = 4 * win_frames;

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
        }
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

    /// Evaluates similarity score between `prev_tail` and `in_buf[cand..cand + syn_hop]`.
    #[inline]
    fn similarity_score(&self, cand: usize, sample_stride: usize) -> f32 {
        let ch = self.channels;
        let base = cand * ch;
        let mut dot = 0.0f32;
        let mut energy = 1e-12f32;
        let mut i = 0;
        while i < self.syn_hop {
            let off = i * ch;
            let a = self.prev_tail[off];
            let b = self.in_buf[base + off];
            dot += a * b;
            energy += b * b;
            i += sample_stride;
        }
        dot / energy.sqrt()
    }

    fn find_best_match(&self, lo: usize, hi: usize) -> usize {
        if lo >= hi {
            return lo;
        }
        // Stage 1: coarse search (stride 4 frames, sample stride 4).
        let mut best_cand = lo;
        let mut best_score = f32::NEG_INFINITY;
        let mut c = lo;
        while c <= hi {
            let s = self.similarity_score(c, 4);
            if s > best_score {
                best_score = s;
                best_cand = c;
            }
            c += 4;
        }
        // Stage 2: fine refinement around best coarse candidate (stride 1, sample stride 2).
        let refine_lo = best_cand.saturating_sub(3).max(lo);
        let refine_hi = (best_cand + 3).min(hi);
        let mut fine_best = best_cand;
        let mut fine_score = f32::NEG_INFINITY;
        for cand in refine_lo..=refine_hi {
            let s = self.similarity_score(cand, 2);
            if s > fine_score {
                fine_score = s;
                fine_best = cand;
            }
        }
        fine_best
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

        for (i, &w_in) in self.fade_in.iter().enumerate() {
            let w_out = 1.0 - w_in;
            let row = i * ch;
            for c in 0..ch {
                self.out_buf[out_base + row + c] =
                    self.prev_tail[row + c] * w_out + self.in_buf[in_base + row + c] * w_in;
            }
        }

        let tail_start = (best + self.syn_hop) * ch;
        let tail_end = (best + self.win_frames) * ch;
        self.prev_tail[..self.syn_hop * ch].copy_from_slice(&self.in_buf[tail_start..tail_end]);
        self.out_write += self.syn_hop;
        self.ana_pos += ana_hop;

        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let discard = (self.ana_pos.floor().max(0.0) as usize).saturating_sub(self.search_radius);
        if discard > 0 && discard <= self.in_frames {
            let rem = self.in_frames - discard;
            self.in_buf
                .copy_within(discard * ch..self.in_frames * ch, 0);
            self.in_frames = rem;
            self.ana_pos -= discard as f64;
        }

        true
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
        self.prev_tail.fill(0.0);
    }

    fn process(&mut self, input: &[f32], output: &mut [f32]) -> StretchOutcome {
        let ch = self.channels;
        let total_in_frames = input.len() / ch;
        let total_out_frames = output.len() / ch;
        if total_out_frames == 0 {
            return StretchOutcome::default();
        }

        // Exact bit-identical 1.0x pass-through when no WSOLA history is buffered.
        if self.speed.to_bits() == DEFAULT_PLAYBACK_SPEED.to_bits()
            && self.out_available() == 0
            && self.in_frames == 0
            && !self.has_prev
        {
            let n = total_in_frames.min(total_out_frames);
            output[..n * ch].copy_from_slice(&input[..n * ch]);
            return StretchOutcome {
                input_frames_consumed: n,
                output_frames_written: n,
            };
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
                if out_written == total_out_frames {
                    break;
                }
            }

            // 2. Feed input frames into internal staging buffer.
            let in_rem = total_in_frames - in_consumed;
            let in_space = self.in_cap_frames - self.in_frames;
            let feed = in_rem.min(in_space);
            if feed > 0 {
                let src_start = in_consumed * ch;
                let dst_start = self.in_frames * ch;
                self.in_buf[dst_start..dst_start + feed * ch]
                    .copy_from_slice(&input[src_start..src_start + feed * ch]);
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
