//! Incremental multi-resolution waveform peak pyramid (min/max/RMS).

use crate::AudioPeaksError;
#[cfg(feature = "rayon")]
use rayon::prelude::*;

/// Base bucket size in audio frames (256 frames = 5.33 ms at 48 kHz).
pub const BASE_BUCKET_FRAMES: usize = 256;
const BASE_BUCKET_SHIFT: u32 = 8;

/// Number of mip levels (`256`, `1024`, `4096`, `16384`, `65536` frames per bucket).
const NUM_MIP_LEVELS: usize = 5;

/// Factor between adjacent mip levels.
const MIP_RATIO: usize = 4;

/// Minimum full L0 buckets in a single `push_interleaved_i16` call before using `rayon`.
/// Kept high enough (~21.8 s @ 48 kHz) that 10 s first-screen builds run serially with zero
/// thread-pool wake-up latency while full 24-minute episodes still parallelize across cores.
#[cfg(feature = "rayon")]
const PARALLEL_BUCKET_THRESHOLD: usize = 4096;

/// Number of L0 buckets per rayon work item to amortize task scheduling.
#[cfg(feature = "rayon")]
const PARALLEL_CHUNK_BUCKETS: usize = 256;

/// Number of audio frames in one random-access pyramid block (`65,536` frames = `256` L0 buckets,
/// `64` L1, `16` L2, `4` L3, `1` L4), matching `audio_cache::DEFAULT_BLOCK_FRAMES`.
pub const PYRAMID_BLOCK_FRAMES: usize = BASE_BUCKET_FRAMES * 256;

/// Compact 6-byte peak summary for a contiguous span of audio frames.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PeakBucket {
    pub min: i16,
    pub max: i16,
    pub rms: u16,
}

impl PeakBucket {
    /// Merges 4 child buckets into a parent mip bucket.
    #[inline]
    #[must_use]
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    fn merge_4(c: [Self; 4]) -> Self {
        let min_v = c[0].min.min(c[1].min).min(c[2].min).min(c[3].min);
        let max_v = c[0].max.max(c[1].max).max(c[2].max).max(c[3].max);
        let r0 = f32::from(c[0].rms);
        let r1 = f32::from(c[1].rms);
        let r2 = f32::from(c[2].rms);
        let r3 = f32::from(c[3].rms);
        let mean_sq = ((r0 * r0 + r1 * r1) + (r2 * r2 + r3 * r3)) * 0.25;
        Self {
            min: min_v,
            max: max_v,
            rms: mean_sq.sqrt() as u16,
        }
    }

    /// Merges 3 child buckets into a parent bucket.
    #[inline]
    #[must_use]
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    fn merge_3(a: Self, b: Self, c: Self) -> Self {
        let r0 = f32::from(a.rms);
        let r1 = f32::from(b.rms);
        let r2 = f32::from(c.rms);
        let mean_sq = (r0 * r0 + r1 * r1 + r2 * r2) * (1.0 / 3.0);
        Self {
            min: a.min.min(b.min).min(c.min),
            max: a.max.max(b.max).max(c.max),
            rms: mean_sq.sqrt() as u16,
        }
    }

    /// Merges 2 child buckets into a parent bucket.
    #[inline]
    #[must_use]
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    fn merge_2(a: Self, b: Self) -> Self {
        let r0 = f32::from(a.rms);
        let r1 = f32::from(b.rms);
        let mean_sq = f32::midpoint(r0 * r0, r1 * r1);
        Self {
            min: a.min.min(b.min),
            max: a.max.max(b.max),
            rms: mean_sq.sqrt() as u16,
        }
    }

    /// Merges up to `children.len()` child buckets into a parent mip bucket (uniform weights).
    #[inline]
    #[must_use]
    fn merge_slice(children: &[Self]) -> Self {
        match children.len() {
            0 => return Self::default(),
            1 => return children[0],
            2 => return Self::merge_2(children[0], children[1]),
            3 => return Self::merge_3(children[0], children[1], children[2]),
            4 => return Self::merge_4([children[0], children[1], children[2], children[3]]),
            _ => {}
        }
        let mut min_v = i16::MAX;
        let mut max_v = i16::MIN;
        let mut sum_sq = 0u64;
        for c in children {
            min_v = min_v.min(c.min);
            max_v = max_v.max(c.max);
            let r = u64::from(c.rms);
            sum_sq += r * r;
        }
        let n = children.len() as u64;
        Self {
            min: min_v,
            max: max_v,
            rms: integer_sqrt_u64(sum_sq / n),
        }
    }

    /// Merges child buckets where the final bucket covers `last_weight` frames and all preceding
    /// buckets cover `full_weight` frames, preventing unweighted RMS distortion on partial tails.
    #[inline]
    #[must_use]
    fn merge_slice_weighted(children: &[Self], full_weight: u64, last_weight: u64) -> Self {
        if children.is_empty() {
            return Self::default();
        }
        if children.len() == 1 || last_weight == full_weight || full_weight == 0 {
            return Self::merge_slice(children);
        }
        let mut min_v = i16::MAX;
        let mut max_v = i16::MIN;
        let mut weighted_sum_sq = 0u128;
        let mut total_weight = 0u128;
        let last_idx = children.len() - 1;
        for (idx, c) in children.iter().enumerate() {
            min_v = min_v.min(c.min);
            max_v = max_v.max(c.max);
            let w = u128::from(if idx == last_idx {
                last_weight.max(1)
            } else {
                full_weight
            });
            let r = u128::from(c.rms);
            weighted_sum_sq += r * r * w;
            total_weight += w;
        }
        let mean_sq = u64::try_from(weighted_sum_sq / total_weight.max(1)).unwrap_or(u64::MAX);
        Self {
            min: min_v,
            max: max_v,
            rms: integer_sqrt_u64(mean_sq),
        }
    }
}

/// Incremental multi-resolution waveform pyramid supporting any channel count and 8–192 kHz.
///
/// For a 24-minute 48 kHz stereo episode (69,120,000 frames), the full 5-level pyramid uses
/// ~2.16 MB of RAM (well under the 8 MB budget).
#[derive(Debug, Clone)]
pub struct WaveformPyramid {
    sample_rate: u32,
    channels: usize,
    total_frames: u64,
    /// Mip levels: level `k` covers `BASE_BUCKET_FRAMES * 4^k` frames per bucket.
    levels: [Vec<PeakBucket>; NUM_MIP_LEVELS],
    /// Partial mono-mixed frame accumulator (< 256 frames) carried across incremental chunks.
    partial_min: i16,
    partial_max: i16,
    partial_sum_sq: u64,
    partial_count: usize,
    /// Number of base buckets already folded into higher mip levels.
    folded_counts: [usize; NUM_MIP_LEVELS],
}

impl WaveformPyramid {
    /// Creates an empty incremental waveform pyramid.
    ///
    /// # Errors
    /// Returns [`AudioPeaksError`] if `sample_rate` is outside `8_000..=192_000` or `channels == 0`.
    pub fn new(sample_rate: u32, channels: u16) -> Result<Self, AudioPeaksError> {
        if !(8_000..=192_000).contains(&sample_rate) {
            return Err(AudioPeaksError::InvalidSampleRate(sample_rate));
        }
        if channels == 0 {
            return Err(AudioPeaksError::InvalidChannels(channels));
        }
        Ok(Self {
            sample_rate,
            channels: usize::from(channels),
            total_frames: 0,
            levels: std::array::from_fn(|_| Vec::new()),
            partial_min: i16::MAX,
            partial_max: i16::MIN,
            partial_sum_sq: 0,
            partial_count: 0,
            folded_counts: [0; NUM_MIP_LEVELS],
        })
    }

    /// Pre-allocates bucket vectors for an expected total frame count to avoid reallocations.
    pub fn reserve_frames(&mut self, expected_frames: u64) {
        let mut stride = BASE_BUCKET_FRAMES as u64;
        for lvl in &mut self.levels {
            let cap = usize::try_from(expected_frames.div_ceil(stride)).unwrap_or(0);
            if cap > lvl.capacity() {
                lvl.reserve(cap - lvl.len());
            }
            stride = stride.saturating_mul(MIP_RATIO as u64);
        }
    }

    /// Pre-sizes all mip levels with zeroed buckets for `expected_frames` so random-access
    /// [`Self::write_block_i16`] calls perform zero heap allocations.
    pub fn resize_for_frames(&mut self, expected_frames: u64) {
        let mut stride = BASE_BUCKET_FRAMES as u64;
        for lvl in &mut self.levels {
            let len = usize::try_from(expected_frames.div_ceil(stride)).unwrap_or(0);
            if len > lvl.len() {
                lvl.resize(len, PeakBucket::default());
            }
            stride = stride.saturating_mul(MIP_RATIO as u64);
        }
    }

    /// Sample rate in Hz.
    #[inline]
    #[must_use]
    pub const fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Total frames ingested so far.
    #[inline]
    #[must_use]
    pub const fn total_frames(&self) -> u64 {
        self.total_frames
    }

    /// Approximate heap memory used by the pyramid in bytes.
    #[must_use]
    pub fn heap_bytes(&self) -> usize {
        self.levels
            .iter()
            .map(|v| v.capacity() * std::mem::size_of::<PeakBucket>())
            .sum()
    }

    /// Pushes interleaved `i16` PCM samples incrementally (zero heap allocation in hot loop).
    pub fn push_interleaved_i16(&mut self, samples: &[i16]) {
        let ch = self.channels;
        let frame_count = samples.len() / ch;
        if frame_count == 0 {
            return;
        }
        self.total_frames = self.total_frames.saturating_add(frame_count as u64);
        let mut frame_idx = 0usize;

        // Finish any partial 256-frame bucket first.
        if self.partial_count > 0 {
            let need = BASE_BUCKET_FRAMES - self.partial_count;
            let take = need.min(frame_count);
            self.accumulate_partial_i16(&samples[..take * ch]);
            frame_idx += take;
            if self.partial_count == BASE_BUCKET_FRAMES {
                self.flush_partial_bucket();
            }
        }

        // Fast SIMD-friendly path for full 256-frame chunks.
        let rem_frames = frame_count - frame_idx;
        let full_buckets = rem_frames / BASE_BUCKET_FRAMES;
        if full_buckets > 0 {
            self.levels[0].reserve(full_buckets);
            let base_slice =
                &samples[frame_idx * ch..(frame_idx + full_buckets * BASE_BUCKET_FRAMES) * ch];

            #[cfg(feature = "rayon")]
            if full_buckets >= PARALLEL_BUCKET_THRESHOLD {
                let start_len = self.levels[0].len();
                self.levels[0].resize(start_len + full_buckets, PeakBucket::default());
                let dst = &mut self.levels[0][start_len..start_len + full_buckets];
                let samples_per_chunk = PARALLEL_CHUNK_BUCKETS * BASE_BUCKET_FRAMES * ch;
                dst.par_chunks_mut(PARALLEL_CHUNK_BUCKETS)
                    .zip(base_slice.par_chunks(samples_per_chunk))
                    .for_each(|(out_chunk, src_chunk)| fill_l0_buckets(out_chunk, src_chunk, ch));
                frame_idx += full_buckets * BASE_BUCKET_FRAMES;
                if frame_idx < frame_count {
                    self.accumulate_partial_i16(&samples[frame_idx * ch..frame_count * ch]);
                }
                self.fold_higher_levels();
                return;
            }

            match ch {
                1 => {
                    self.levels[0].extend(
                        base_slice
                            .as_chunks::<BASE_BUCKET_FRAMES>()
                            .0
                            .iter()
                            .map(reduce_mono_i16_256),
                    );
                }
                2 => {
                    self.levels[0].extend(
                        base_slice
                            .as_chunks::<{ BASE_BUCKET_FRAMES * 2 }>()
                            .0
                            .iter()
                            .map(reduce_stereo_i16_256),
                    );
                }
                6 => {
                    self.levels[0].extend(
                        base_slice
                            .as_chunks::<{ BASE_BUCKET_FRAMES * 6 }>()
                            .0
                            .iter()
                            .map(reduce_6ch_i16_256),
                    );
                }
                _ => {
                    self.levels[0].extend(
                        base_slice
                            .chunks_exact(BASE_BUCKET_FRAMES * ch)
                            .map(|chunk| reduce_generic_i16(chunk, ch)),
                    );
                }
            }
            frame_idx += full_buckets * BASE_BUCKET_FRAMES;
        }

        // Accumulate trailing < 256 frames into partial state.
        if frame_idx < frame_count {
            self.accumulate_partial_i16(&samples[frame_idx * ch..frame_count * ch]);
        }

        self.fold_higher_levels();
    }

    /// Writes a single block-aligned chunk of interleaved `i16` PCM at `block_index`
    /// (`block_index * PYRAMID_BLOCK_FRAMES`), updating all 5 mip levels in place.
    ///
    /// Because `PYRAMID_BLOCK_FRAMES` (`65,536`) equals `256 * 4^4`, each block maps to exact,
    /// non-overlapping bucket slices at every level (`256` L0, `64` L1, `16` L2, `4` L3, `1` L4).
    /// Zero heap allocations when pre-sized via [`Self::resize_for_frames`].
    pub fn write_block_i16(&mut self, block_index: usize, samples: &[i16]) {
        let ch = self.channels;
        let frame_count = (samples.len() / ch).min(PYRAMID_BLOCK_FRAMES);
        if frame_count == 0 {
            return;
        }
        let Some(base_start) = block_index.checked_mul(256) else {
            return;
        };
        let num_l0 = frame_count.div_ceil(BASE_BUCKET_FRAMES);
        let Some(base_end) = base_start.checked_add(num_l0) else {
            return;
        };
        let block_start_frame = (block_index as u64).saturating_mul(PYRAMID_BLOCK_FRAMES as u64);
        let block_end_frame = block_start_frame.saturating_add(frame_count as u64);
        if block_end_frame > self.total_frames {
            self.total_frames = block_end_frame;
        }

        if self.levels[0].len() < base_end {
            self.levels[0].resize(base_end, PeakBucket::default());
        }

        let full_buckets = frame_count / BASE_BUCKET_FRAMES;
        let full_slice = &samples[..full_buckets * BASE_BUCKET_FRAMES * ch];
        fill_l0_buckets(
            &mut self.levels[0][base_start..base_start + full_buckets],
            full_slice,
            ch,
        );

        let rem_start = full_buckets * BASE_BUCKET_FRAMES;
        let tail_frames = frame_count - rem_start;
        if rem_start < frame_count {
            let tail = &samples[rem_start * ch..frame_count * ch];
            self.levels[0][base_start + full_buckets] = reduce_partial_i16(tail, ch);
        }

        // Fold L0 -> L1 -> L2 -> L3 -> L4 strictly within this block's exact written slice.
        let mut child_start = base_start;
        let mut child_count = num_l0;
        let mut child_full_frames = BASE_BUCKET_FRAMES as u64;
        let mut child_last_frames = if tail_frames > 0 {
            tail_frames as u64
        } else {
            BASE_BUCKET_FRAMES as u64
        };

        for lvl in 1..NUM_MIP_LEVELS {
            let child_end = child_start.saturating_add(child_count);
            let parent_start = child_start / MIP_RATIO;
            let parent_count = child_count.div_ceil(MIP_RATIO);
            let parent_end = parent_start.saturating_add(parent_count);
            if self.levels[lvl].len() < parent_end {
                self.levels[lvl].resize(parent_end, PeakBucket::default());
            }
            let (prev_levels, cur_levels) = self.levels.split_at_mut(lvl);
            let prev = &prev_levels[lvl - 1];
            let cur = &mut cur_levels[0];
            if child_last_frames == child_full_frames && child_count.is_multiple_of(MIP_RATIO) {
                let groups = prev[child_start..child_end].as_chunks::<MIP_RATIO>().0;
                for (dst, &grp) in cur[parent_start..parent_end].iter_mut().zip(groups) {
                    *dst = PeakBucket::merge_4(grp);
                }
            } else {
                for p in 0..parent_count {
                    let c0 = (parent_start + p) * MIP_RATIO;
                    let c1 = (c0 + MIP_RATIO).min(child_end);
                    let is_tail_group = c1 == child_end && child_last_frames != child_full_frames;
                    let merged = if is_tail_group {
                        PeakBucket::merge_slice_weighted(
                            &prev[c0..c1],
                            child_full_frames,
                            child_last_frames,
                        )
                    } else {
                        PeakBucket::merge_slice(&prev[c0..c1])
                    };
                    cur[parent_start + p] = merged;
                }
            }
            // Keep folded_counts synchronized so a subsequent finish() does not append duplicates.
            self.folded_counts[lvl - 1] = self.levels[lvl - 1].len();

            let last_group_children = ((child_end - (parent_end - 1) * MIP_RATIO) as u64).max(1);
            let next_full_frames = child_full_frames * (MIP_RATIO as u64);
            child_last_frames += (last_group_children - 1) * child_full_frames;
            child_full_frames = next_full_frames;
            child_start = parent_start;
            child_count = parent_count;
        }
    }

    /// Pushes interleaved `f32` PCM samples (in `-1.0..=1.0`) incrementally.
    pub fn push_interleaved_f32(&mut self, samples: &[f32]) {
        let ch = self.channels;
        let frame_count = samples.len() / ch;
        if frame_count == 0 {
            return;
        }
        if ch > 1024 {
            // Large channel counts exceed the 1024-sample stack buffer: mix each frame directly.
            self.total_frames = self.total_frames.saturating_add(frame_count as u64);
            let inv_ch = 1.0 / (ch as f32);
            for frame in samples[..frame_count * ch].chunks_exact(ch) {
                let sum: f32 = frame.iter().copied().sum();
                #[allow(clippy::cast_possible_truncation)]
                let sample = ((sum * inv_ch).clamp(-1.0, 1.0) * 32_767.0).round() as i16;
                self.partial_min = self.partial_min.min(sample);
                self.partial_max = self.partial_max.max(sample);
                let s = i64::from(sample);
                self.partial_sum_sq += (s * s).cast_unsigned();
                self.partial_count += 1;
                if self.partial_count == BASE_BUCKET_FRAMES {
                    self.flush_partial_bucket();
                }
            }
            self.fold_higher_levels();
            return;
        }
        // Convert in small stack-allocated 1024-sample chunks to reuse the fast i16 path with zero heap alloc.
        let mut stack_buf = [0i16; 1024];
        let chunk_frames = 1024 / ch;
        let chunk_samples = chunk_frames * ch;
        for slice in samples[..frame_count * ch].chunks(chunk_samples) {
            let n = slice.len();
            for (dst, &src) in stack_buf[..n].iter_mut().zip(slice.iter()) {
                #[allow(clippy::cast_possible_truncation)]
                let scaled = (src.clamp(-1.0, 1.0) * 32_767.0).round() as i16;
                *dst = scaled;
            }
            self.push_interleaved_i16(&stack_buf[..n]);
        }
    }

    /// Flushes any trailing partial bucket (< 256 frames) and finalizes higher mip levels.
    pub fn finish(&mut self) {
        let mut tail_frames = BASE_BUCKET_FRAMES as u64;
        if self.partial_count > 0 {
            tail_frames = self.partial_count as u64;
            self.flush_partial_bucket();
        }
        self.fold_higher_levels();
        // Fold trailing partial groups (< 4) at each higher mip level with exact frame weights.
        let mut child_full_frames = BASE_BUCKET_FRAMES as u64;
        let mut child_last_frames = tail_frames;
        for lvl in 1..NUM_MIP_LEVELS {
            let src_len = self.levels[lvl - 1].len();
            let done = self.folded_counts[lvl - 1];
            if done < src_len {
                let merged = PeakBucket::merge_slice_weighted(
                    &self.levels[lvl - 1][done..src_len],
                    child_full_frames,
                    child_last_frames,
                );
                self.levels[lvl].push(merged);
                self.folded_counts[lvl - 1] = src_len;
                let tail_len = (src_len - done) as u64;
                child_last_frames += (tail_len - 1) * child_full_frames;
            } else {
                child_last_frames = child_full_frames * (MIP_RATIO as u64);
            }
            child_full_frames *= MIP_RATIO as u64;
        }
    }

    /// Queries `[start_frame, end_frame)` into `num_columns` display columns, writing directly
    /// into caller-supplied `out` (zero allocation when `out` is reused).
    #[allow(clippy::too_many_lines)]
    pub fn query_columns(
        &self,
        start_frame: u64,
        end_frame: u64,
        num_columns: usize,
        out: &mut Vec<PeakBucket>,
    ) {
        let has_partial = self.partial_count > 0;
        if num_columns == 0
            || end_frame <= start_frame
            || (self.levels[0].is_empty() && !has_partial)
        {
            out.clear();
            out.resize(num_columns, PeakBucket::default());
            return;
        }

        let span = end_frame - start_frame;
        let frames_per_col = (span / (num_columns as u64)).max(1);
        let needed_end = end_frame.min(self.total_frames);

        // Pick the coarsest mip level whose bucket size <= frames_per_col AND whose stored buckets
        // cover the queried portion of `total_frames` (so unfinished pyramids do not drop trailing
        // frames that have not yet been folded into higher mip levels).
        let mut level_idx = 0usize;
        let mut bucket_shift = BASE_BUCKET_SHIFT;
        for (lvl, level_buckets) in self.levels.iter().enumerate().skip(1) {
            let next_shift = bucket_shift + 2;
            let next_stride = 1u64 << next_shift;
            let level_covers = (level_buckets.len() as u64)
                .checked_mul(next_stride)
                .is_some_and(|cov| cov >= needed_end);
            if next_stride <= frames_per_col && !level_buckets.is_empty() && level_covers {
                level_idx = lvl;
                bucket_shift = next_shift;
            } else {
                break;
            }
        }

        let buckets = &self.levels[level_idx];
        let include_partial = level_idx == 0 && has_partial;
        let partial_bucket = if include_partial {
            PeakBucket {
                min: self.partial_min,
                max: self.partial_max,
                rms: integer_sqrt_u64(self.partial_sum_sq / (self.partial_count as u64)),
            }
        } else {
            PeakBucket::default()
        };
        let stored_len = buckets.len();
        let max_b = stored_len + usize::from(include_partial);
        let full_bucket_frames = 1u64 << bucket_shift;
        let last_stored_frames = if !include_partial
            && stored_len > 0
            && (stored_len as u64)
                .checked_mul(full_bucket_frames)
                .is_some_and(|cov| cov > self.total_frames)
        {
            let prev_frames = ((stored_len - 1) as u64).saturating_mul(full_bucket_frames);
            self.total_frames.saturating_sub(prev_frames).max(1)
        } else {
            full_bucket_frames
        };

        let cols_u64 = num_columns as u64;
        let step = span / cols_u64;
        let rem = span % cols_u64;
        let mut c0 = start_frame;
        let mut acc = 0u64;

        let max_stored_frame = (stored_len as u64).checked_shl(bucket_shift);
        if !include_partial && max_stored_frame.is_some_and(|m| end_frame <= m) {
            out.resize(num_columns, PeakBucket::default());
            let dst_slice = &mut out[..num_columns];
            let has_partial_tail = last_stored_frames != full_bucket_frames;
            if step >= 1 && !has_partial_tail {
                if rem == 0 {
                    for dst in dst_slice {
                        let c1 = c0 + step;
                        #[allow(clippy::cast_possible_truncation)]
                        let b0 = (c0 >> bucket_shift) as usize;
                        #[allow(clippy::cast_possible_truncation)]
                        let b1 = ((c1 - 1) >> bucket_shift) as usize + 1;
                        *dst = if b1 <= b0 + 1 {
                            buckets[b0]
                        } else if b1 == b0 + 2 {
                            PeakBucket::merge_2(buckets[b0], buckets[b0 + 1])
                        } else if b1 == b0 + 3 {
                            PeakBucket::merge_3(buckets[b0], buckets[b0 + 1], buckets[b0 + 2])
                        } else {
                            PeakBucket::merge_slice(&buckets[b0..b1])
                        };
                        c0 = c1;
                    }
                } else {
                    for dst in dst_slice {
                        let mut c1 = c0 + step;
                        acc += rem;
                        if acc >= cols_u64 {
                            c1 += 1;
                            acc -= cols_u64;
                        }
                        #[allow(clippy::cast_possible_truncation)]
                        let b0 = (c0 >> bucket_shift) as usize;
                        #[allow(clippy::cast_possible_truncation)]
                        let b1 = ((c1 - 1) >> bucket_shift) as usize + 1;
                        *dst = if b1 <= b0 + 1 {
                            buckets[b0]
                        } else if b1 == b0 + 2 {
                            PeakBucket::merge_2(buckets[b0], buckets[b0 + 1])
                        } else if b1 == b0 + 3 {
                            PeakBucket::merge_3(buckets[b0], buckets[b0 + 1], buckets[b0 + 2])
                        } else {
                            PeakBucket::merge_slice(&buckets[b0..b1])
                        };
                        c0 = c1;
                    }
                }
            } else if step >= 1 {
                for dst in dst_slice {
                    let mut c1 = c0 + step;
                    acc += rem;
                    if acc >= cols_u64 {
                        c1 += 1;
                        acc -= cols_u64;
                    }
                    #[allow(clippy::cast_possible_truncation)]
                    let b0 = (c0 >> bucket_shift) as usize;
                    #[allow(clippy::cast_possible_truncation)]
                    let b1 = ((c1 - 1) >> bucket_shift) as usize + 1;
                    *dst = if b1 <= b0 + 1 {
                        buckets[b0]
                    } else if b1 == stored_len {
                        PeakBucket::merge_slice_weighted(
                            &buckets[b0..b1],
                            full_bucket_frames,
                            last_stored_frames,
                        )
                    } else if b1 == b0 + 2 {
                        PeakBucket::merge_2(buckets[b0], buckets[b0 + 1])
                    } else if b1 == b0 + 3 {
                        PeakBucket::merge_3(buckets[b0], buckets[b0 + 1], buckets[b0 + 2])
                    } else {
                        PeakBucket::merge_slice(&buckets[b0..b1])
                    };
                    c0 = c1;
                }
            } else {
                for dst in dst_slice {
                    let mut c1 = c0;
                    acc += rem;
                    if acc >= cols_u64 {
                        c1 += 1;
                        acc -= cols_u64;
                    }
                    #[allow(clippy::cast_possible_truncation)]
                    let b0 = (c0 >> bucket_shift) as usize;
                    #[allow(clippy::cast_possible_truncation)]
                    let b1 = ((c1.max(c0 + 1) - 1) >> bucket_shift) as usize + 1;
                    *dst = if b1 <= b0 + 1 {
                        buckets[b0]
                    } else if b1 == stored_len && has_partial_tail {
                        PeakBucket::merge_slice_weighted(
                            &buckets[b0..b1],
                            full_bucket_frames,
                            last_stored_frames,
                        )
                    } else if b1 == b0 + 2 {
                        PeakBucket::merge_2(buckets[b0], buckets[b0 + 1])
                    } else {
                        PeakBucket::merge_slice(&buckets[b0..b1])
                    };
                    c0 = c1;
                }
            }
            return;
        }

        out.clear();
        out.reserve(num_columns);
        let mask = (1u64 << bucket_shift) - 1;
        for _ in 0..num_columns {
            let mut c1 = c0.saturating_add(step);
            acc += rem;
            if acc >= cols_u64 {
                c1 = c1.saturating_add(1);
                acc -= cols_u64;
            }
            let b0 = usize::try_from(c0 >> bucket_shift).unwrap_or(max_b);
            let b1_raw = (c1 >> bucket_shift) + u64::from((c1 & mask) != 0);
            let b1 = usize::try_from(b1_raw)
                .unwrap_or(max_b)
                .max(b0.saturating_add(1))
                .min(max_b);

            if b0 >= max_b {
                out.push(PeakBucket::default());
            } else if b1 == b0 + 1 {
                if b0 < stored_len {
                    out.push(buckets[b0]);
                } else {
                    out.push(partial_bucket);
                }
            } else if b1 <= stored_len {
                if b1 == stored_len && last_stored_frames != full_bucket_frames {
                    out.push(PeakBucket::merge_slice_weighted(
                        &buckets[b0..b1],
                        full_bucket_frames,
                        last_stored_frames,
                    ));
                } else if b1 == b0 + 2 {
                    out.push(PeakBucket::merge_2(buckets[b0], buckets[b0 + 1]));
                } else {
                    out.push(PeakBucket::merge_slice(&buckets[b0..b1]));
                }
            } else {
                let base = &buckets[b0..stored_len];
                let full_w = full_bucket_frames;
                let partial_w = self.partial_count as u64;
                let mut min_v = partial_bucket.min;
                let mut max_v = partial_bucket.max;
                let mut w_sum = u128::from(partial_bucket.rms)
                    * u128::from(partial_bucket.rms)
                    * u128::from(partial_w);
                let mut w_tot = u128::from(partial_w);
                for c in base {
                    min_v = min_v.min(c.min);
                    max_v = max_v.max(c.max);
                    let r = u128::from(c.rms);
                    w_sum += r * r * u128::from(full_w);
                    w_tot += u128::from(full_w);
                }
                let mean_sq = u64::try_from(w_sum / w_tot.max(1)).unwrap_or(u64::MAX);
                out.push(PeakBucket {
                    min: min_v,
                    max: max_v,
                    rms: integer_sqrt_u64(mean_sq),
                });
            }
            c0 = c1;
        }
    }

    fn accumulate_partial_i16(&mut self, slice: &[i16]) {
        let ch = self.channels;
        for frame in slice.chunks_exact(ch) {
            let sample = mix_frame_i16(frame);
            self.partial_min = self.partial_min.min(sample);
            self.partial_max = self.partial_max.max(sample);
            let s = i64::from(sample);
            self.partial_sum_sq += (s * s).cast_unsigned();
            self.partial_count += 1;
        }
    }

    fn flush_partial_bucket(&mut self) {
        let n = self.partial_count.max(1) as u64;
        let rms = integer_sqrt_u64(self.partial_sum_sq / n);
        self.levels[0].push(PeakBucket {
            min: self.partial_min,
            max: self.partial_max,
            rms,
        });
        self.partial_min = i16::MAX;
        self.partial_max = i16::MIN;
        self.partial_sum_sq = 0;
        self.partial_count = 0;
    }

    fn fold_higher_levels(&mut self) {
        for lvl in 1..NUM_MIP_LEVELS {
            let done = self.folded_counts[lvl - 1];
            let (prev_levels, cur_levels) = self.levels.split_at_mut(lvl);
            let src = &prev_levels[lvl - 1];
            let pending = src.len().saturating_sub(done) / MIP_RATIO;
            if pending > 0 {
                let groups = src[done..done + pending * MIP_RATIO]
                    .as_chunks::<MIP_RATIO>()
                    .0;
                cur_levels[0].extend(groups.iter().map(|&g| PeakBucket::merge_4(g)));
                self.folded_counts[lvl - 1] = done + pending * MIP_RATIO;
            }
        }
    }
}

#[inline]
fn fill_l0_buckets(dst: &mut [PeakBucket], full_slice: &[i16], ch: usize) {
    match ch {
        1 => {
            for (out, chunk) in dst
                .iter_mut()
                .zip(full_slice.as_chunks::<BASE_BUCKET_FRAMES>().0)
            {
                *out = reduce_mono_i16_256(chunk);
            }
        }
        2 => {
            for (out, chunk) in dst
                .iter_mut()
                .zip(full_slice.as_chunks::<{ BASE_BUCKET_FRAMES * 2 }>().0)
            {
                *out = reduce_stereo_i16_256(chunk);
            }
        }
        6 => {
            for (out, chunk) in dst
                .iter_mut()
                .zip(full_slice.as_chunks::<{ BASE_BUCKET_FRAMES * 6 }>().0)
            {
                *out = reduce_6ch_i16_256(chunk);
            }
        }
        _ => {
            for (out, chunk) in dst
                .iter_mut()
                .zip(full_slice.chunks_exact(BASE_BUCKET_FRAMES * ch))
            {
                *out = reduce_generic_i16(chunk, ch);
            }
        }
    }
}

#[inline]
fn mix_frame_i16(frame: &[i16]) -> i16 {
    if frame.len() == 1 {
        frame[0]
    } else if frame.len() == 2 {
        (frame[0] & frame[1]) + ((frame[0] ^ frame[1]) >> 1)
    } else {
        let sum: i32 = frame.iter().map(|&s| i32::from(s)).sum();
        let len = i32::try_from(frame.len()).unwrap_or(1);
        #[allow(clippy::cast_possible_truncation)]
        {
            (sum / len) as i16
        }
    }
}

/// Exact auto-vectorizable 256-frame mono reduction (bit-identical to `reduce_generic_i16`).
#[inline]
fn reduce_mono_i16_256(chunk: &[i16; BASE_BUCKET_FRAMES]) -> PeakBucket {
    let mut min_v = [i16::MAX; 8];
    let mut max_v = [i16::MIN; 8];
    let mut sum_sq = [0u64; 4];
    for g in chunk.as_chunks::<8>().0 {
        for k in 0..8 {
            min_v[k] = min_v[k].min(g[k]);
            max_v[k] = max_v[k].max(g[k]);
        }
        let s0 = i32::from(g[0]);
        let s1 = i32::from(g[1]);
        let s2 = i32::from(g[2]);
        let s3 = i32::from(g[3]);
        let s4 = i32::from(g[4]);
        let s5 = i32::from(g[5]);
        let s6 = i32::from(g[6]);
        let s7 = i32::from(g[7]);
        // Max of two i16 squares is 2 * 32768^2 = 2^31 <= u32::MAX (exact, no overflow).
        let q0 = (s0 * s0).cast_unsigned() + (s4 * s4).cast_unsigned();
        let q1 = (s1 * s1).cast_unsigned() + (s5 * s5).cast_unsigned();
        let q2 = (s2 * s2).cast_unsigned() + (s6 * s6).cast_unsigned();
        let q3 = (s3 * s3).cast_unsigned() + (s7 * s7).cast_unsigned();
        sum_sq[0] += u64::from(q0);
        sum_sq[1] += u64::from(q1);
        sum_sq[2] += u64::from(q2);
        sum_sq[3] += u64::from(q3);
    }
    let min_all = min_v[0]
        .min(min_v[1])
        .min(min_v[2].min(min_v[3]))
        .min(min_v[4].min(min_v[5]).min(min_v[6].min(min_v[7])));
    let max_all = max_v[0]
        .max(max_v[1])
        .max(max_v[2].max(max_v[3]))
        .max(max_v[4].max(max_v[5]).max(max_v[6].max(max_v[7])));
    let total_sq = (sum_sq[0] + sum_sq[1]) + (sum_sq[2] + sum_sq[3]);
    PeakBucket {
        min: min_all,
        max: max_all,
        rms: integer_sqrt_u64(total_sq >> 8),
    }
}

/// Exact auto-vectorizable 256-frame stereo reduction (512 interleaved `i16` samples,
/// bit-identical to `reduce_generic_i16` using branchless `i16` floor-average).
#[inline]
fn reduce_stereo_i16_256(chunk: &[i16; BASE_BUCKET_FRAMES * 2]) -> PeakBucket {
    let mut min_v = [i16::MAX; 8];
    let mut max_v = [i16::MIN; 8];
    let mut sum_sq = [0u64; 4];
    for g in chunk.as_chunks::<16>().0 {
        // Deinterleave L/R into 8-wide arrays so LLVM vectorizes (l & r) + ((l ^ r) >> 1),
        // min, max, and squaring into SSE2/AVX2 instructions with zero i32 widening for average.
        let l = [g[0], g[2], g[4], g[6], g[8], g[10], g[12], g[14]];
        let r = [g[1], g[3], g[5], g[7], g[9], g[11], g[13], g[15]];
        let mut m = [0i16; 8];
        for k in 0..8 {
            let mk = (l[k] & r[k]) + ((l[k] ^ r[k]) >> 1);
            m[k] = mk;
            min_v[k] = min_v[k].min(mk);
            max_v[k] = max_v[k].max(mk);
        }
        let s0 = i32::from(m[0]);
        let s1 = i32::from(m[1]);
        let s2 = i32::from(m[2]);
        let s3 = i32::from(m[3]);
        let s4 = i32::from(m[4]);
        let s5 = i32::from(m[5]);
        let s6 = i32::from(m[6]);
        let s7 = i32::from(m[7]);
        let q0 = (s0 * s0).cast_unsigned() + (s4 * s4).cast_unsigned();
        let q1 = (s1 * s1).cast_unsigned() + (s5 * s5).cast_unsigned();
        let q2 = (s2 * s2).cast_unsigned() + (s6 * s6).cast_unsigned();
        let q3 = (s3 * s3).cast_unsigned() + (s7 * s7).cast_unsigned();
        sum_sq[0] += u64::from(q0);
        sum_sq[1] += u64::from(q1);
        sum_sq[2] += u64::from(q2);
        sum_sq[3] += u64::from(q3);
    }
    let min_all = min_v[0]
        .min(min_v[1])
        .min(min_v[2].min(min_v[3]))
        .min(min_v[4].min(min_v[5]).min(min_v[6].min(min_v[7])));
    let max_all = max_v[0]
        .max(max_v[1])
        .max(max_v[2].max(max_v[3]))
        .max(max_v[4].max(max_v[5]).max(max_v[6].max(max_v[7])));
    let total_sq = (sum_sq[0] + sum_sq[1]) + (sum_sq[2] + sum_sq[3]);
    PeakBucket {
        min: min_all,
        max: max_all,
        rms: integer_sqrt_u64(total_sq >> 8),
    }
}

/// Exact auto-vectorizable 256-frame 5.1 surround reduction (1,536 interleaved `i16` samples,
/// bit-identical to `reduce_generic_i16`).
#[inline]
fn reduce_6ch_i16_256(chunk: &[i16; BASE_BUCKET_FRAMES * 6]) -> PeakBucket {
    let mut min_v = [i16::MAX; 4];
    let mut max_v = [i16::MIN; 4];
    let mut sum_sq = [0u64; 4];
    for g in chunk.as_chunks::<24>().0 {
        for k in 0..4 {
            let base = k * 6;
            #[allow(clippy::cast_possible_truncation)]
            let mk = ((i32::from(g[base])
                + i32::from(g[base + 1])
                + i32::from(g[base + 2])
                + i32::from(g[base + 3])
                + i32::from(g[base + 4])
                + i32::from(g[base + 5]))
                / 6) as i16;
            min_v[k] = min_v[k].min(mk);
            max_v[k] = max_v[k].max(mk);
            let s = i32::from(mk);
            sum_sq[k] += u64::from((s * s).cast_unsigned());
        }
    }
    let total_sq = (sum_sq[0] + sum_sq[1]) + (sum_sq[2] + sum_sq[3]);
    PeakBucket {
        min: min_v[0].min(min_v[1]).min(min_v[2].min(min_v[3])),
        max: max_v[0].max(max_v[1]).max(max_v[2].max(max_v[3])),
        rms: integer_sqrt_u64(total_sq >> 8),
    }
}

#[inline]
fn reduce_generic_i16(chunk: &[i16], channels: usize) -> PeakBucket {
    let mut min_v = i16::MAX;
    let mut max_v = i16::MIN;
    let mut sum_sq = 0u64;
    for frame in chunk.chunks_exact(channels) {
        let m = mix_frame_i16(frame);
        min_v = min_v.min(m);
        max_v = max_v.max(m);
        let v = i64::from(m);
        sum_sq += (v * v).cast_unsigned();
    }
    PeakBucket {
        min: min_v,
        max: max_v,
        rms: integer_sqrt_u64(sum_sq >> 8),
    }
}

#[inline]
fn reduce_partial_i16(slice: &[i16], channels: usize) -> PeakBucket {
    let mut min_v = i16::MAX;
    let mut max_v = i16::MIN;
    let mut sum_sq = 0u64;
    let mut count = 0u64;
    for frame in slice.chunks_exact(channels) {
        let m = mix_frame_i16(frame);
        min_v = min_v.min(m);
        max_v = max_v.max(m);
        let v = i64::from(m);
        sum_sq += (v * v).cast_unsigned();
        count += 1;
    }
    if count == 0 {
        return PeakBucket::default();
    }
    PeakBucket {
        min: min_v,
        max: max_v,
        rms: integer_sqrt_u64(sum_sq / count),
    }
}

/// Branchless hardware square root; `f64` represents all `u16::MAX^2` (`<= 4.29e9 < 2^53`) exactly.
#[inline]
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn integer_sqrt_u64(v: u64) -> u16 {
    (v as f64).sqrt().min(f64::from(u16::MAX)) as u16
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_block_i16_out_of_order_matches_sequential_push() {
        let total = PYRAMID_BLOCK_FRAMES * 2 + 1_000;
        let mut pcm = Vec::with_capacity(total * 2);
        for i in 0..total {
            #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
            let s = (((i.wrapping_mul(2_654_435_761)) >> 17) as i16) / 2;
            pcm.push(s);
            pcm.push(s / 2 + 100);
        }

        let mut seq = WaveformPyramid::new(48_000, 2).expect("seq");
        seq.push_interleaved_i16(&pcm);
        seq.finish();

        let mut sparse = WaveformPyramid::new(48_000, 2).expect("sparse");
        sparse.resize_for_frames(total as u64);
        // Write blocks out of order: block 2, then 0, then 1.
        sparse.write_block_i16(2, &pcm[PYRAMID_BLOCK_FRAMES * 2 * 2..]);
        sparse.write_block_i16(0, &pcm[..PYRAMID_BLOCK_FRAMES * 2]);
        sparse.write_block_i16(
            1,
            &pcm[PYRAMID_BLOCK_FRAMES * 2..PYRAMID_BLOCK_FRAMES * 2 * 2],
        );
        // Calling finish() after write_block_i16 must not corrupt higher mip levels.
        sparse.finish();

        assert_eq!(sparse.total_frames(), seq.total_frames());
        let mut cols_seq = Vec::new();
        let mut cols_sparse = Vec::new();
        for (start, end, px) in [
            (0, total as u64, 512),
            (
                PYRAMID_BLOCK_FRAMES as u64,
                (PYRAMID_BLOCK_FRAMES * 2) as u64,
                256,
            ),
            (0, 10_000, 128),
        ] {
            seq.query_columns(start, end, px, &mut cols_seq);
            sparse.query_columns(start, end, px, &mut cols_sparse);
            assert_eq!(cols_sparse, cols_seq);
        }
    }

    #[test]
    fn push_f32_large_channel_count_and_unflushed_partial_and_u64_query_do_not_panic() {
        let ch = 1500u16;
        let mut pyr = WaveformPyramid::new(48_000, ch).expect("pyr");
        let frames = vec![0.5f32; usize::from(ch) * 300];
        pyr.push_interleaved_f32(&frames);
        assert_eq!(pyr.total_frames(), 300);

        // Unflushed partial bucket (< 256 frames) is visible in query_columns.
        let mut small = WaveformPyramid::new(48_000, 1).expect("small");
        small.push_interleaved_i16(&[12_000i16; 100]);
        let mut cols = Vec::new();
        small.query_columns(0, 100, 16, &mut cols);
        assert_eq!(cols.len(), 16);
        assert_eq!(cols[0].max, 12_000);
        assert_eq!(cols[0].rms, 12_000);

        // Large span * num_columns must not overflow u64.
        small.query_columns(0, u64::MAX / 2, 1024, &mut cols);
        assert_eq!(cols.len(), 1024);
    }

    #[test]
    fn weighted_rms_on_partial_tail_matches_exact_energy() {
        // 256 frames at 10000 + 1 frame at 0 -> RMS should be sqrt(256/257) * 10000 ~= 9980
        // (and at L1: 4 buckets of 256 at 10000 + 1 bucket of 1 frame at 0 -> weighted RMS ~= 9995, not 8944).
        let mut pyr = WaveformPyramid::new(48_000, 1).expect("pyr");
        let mut pcm = vec![10_000i16; 256 * 4];
        pcm.push(0);
        pyr.push_interleaved_i16(&pcm);
        pyr.finish();

        let mut cols = Vec::new();
        pyr.query_columns(0, pcm.len() as u64, 1, &mut cols);
        assert!(
            cols[0].rms >= 9_980,
            "expected weighted RMS near 9995, got {}",
            cols[0].rms
        );
    }

    #[test]
    fn query_columns_zoomed_in_at_origin_does_not_underflow_and_matches_slow_path() {
        let mut pyr = WaveformPyramid::new(48_000, 1).expect("pyr");
        let pcm: Vec<i16> = (0..2_048)
            .map(|i| if i < 256 { 8_000 } else { -4_000 })
            .collect();
        pyr.push_interleaved_i16(&pcm);
        pyr.finish();

        // span (100) < num_columns (2000) starting at frame 0 used to underflow `c1 - 1` on the fast path.
        let mut fast_cols = Vec::new();
        pyr.query_columns(0, 100, 2_000, &mut fast_cols);
        assert_eq!(fast_cols.len(), 2_000);
        assert!(fast_cols.iter().all(|b| b.max == 8_000 && b.rms == 8_000));

        // Compare fast path against slow path (triggered by pushing 1 extra unflushed partial frame
        // beyond the queried window, which does not change buckets in [0, 1024)).
        let mut slow_pyr = pyr.clone();
        slow_pyr.push_interleaved_i16(&[0i16; 1]);
        let mut slow_cols = Vec::new();
        for (start, end, px) in [(0, 100, 500), (0, 512, 1_000), (128, 1_024, 300)] {
            pyr.query_columns(start, end, px, &mut fast_cols);
            slow_pyr.query_columns(start, end, px, &mut slow_cols);
            assert_eq!(
                fast_cols, slow_cols,
                "fast vs slow mismatch for {start}..{end} px={px}"
            );
        }
    }

    #[test]
    fn specialized_reducers_match_generic_path_bit_identically_including_extremes() {
        let mut seed = 0x1234_5678u32;
        let mut next_i16 = || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
            {
                (seed >> 16) as i16
            }
        };

        // Mono: random, all i16::MIN, all i16::MAX, alternating extremes.
        let mono_cases: [[i16; BASE_BUCKET_FRAMES]; 4] = [
            std::array::from_fn(|_| next_i16()),
            [i16::MIN; BASE_BUCKET_FRAMES],
            [i16::MAX; BASE_BUCKET_FRAMES],
            std::array::from_fn(|i| if i % 2 == 0 { i16::MIN } else { i16::MAX }),
        ];
        for case in &mono_cases {
            assert_eq!(reduce_mono_i16_256(case), reduce_generic_i16(case, 1));
        }

        // Stereo: random, all i16::MIN, mixed i16::MIN/i16::MAX, -1/0 rounding edge.
        let stereo_cases: [[i16; BASE_BUCKET_FRAMES * 2]; 4] = [
            std::array::from_fn(|_| next_i16()),
            [i16::MIN; BASE_BUCKET_FRAMES * 2],
            std::array::from_fn(|i| if i % 2 == 0 { i16::MIN } else { i16::MAX }),
            std::array::from_fn(|i| if i % 2 == 0 { -1 } else { 0 }),
        ];
        for case in &stereo_cases {
            assert_eq!(reduce_stereo_i16_256(case), reduce_generic_i16(case, 2));
        }

        // 5.1 (6-channel): random, all i16::MIN, all i16::MAX, mixed signs.
        let ch6_cases: [[i16; BASE_BUCKET_FRAMES * 6]; 4] = [
            std::array::from_fn(|_| next_i16()),
            [i16::MIN; BASE_BUCKET_FRAMES * 6],
            [i16::MAX; BASE_BUCKET_FRAMES * 6],
            std::array::from_fn(|i| if i % 3 == 0 { i16::MIN } else { i16::MAX }),
        ];
        for case in &ch6_cases {
            assert_eq!(reduce_6ch_i16_256(case), reduce_generic_i16(case, 6));
        }

        // Also verify parallel rayon push matches chunked serial push for 1, 2, 6, 8 channels.
        for ch in [1u16, 2, 6, 8] {
            let ch_us = usize::from(ch);
            let frames = BASE_BUCKET_FRAMES * 4_200 + 73;
            let pcm: Vec<i16> = (0..frames * ch_us).map(|_| next_i16()).collect();
            let mut par_pyr = WaveformPyramid::new(48_000, ch).expect("par");
            par_pyr.push_interleaved_i16(&pcm);
            par_pyr.finish();

            let mut ser_pyr = WaveformPyramid::new(48_000, ch).expect("ser");
            for chunk in pcm.chunks(BASE_BUCKET_FRAMES * 128 * ch_us) {
                ser_pyr.push_interleaved_i16(chunk);
            }
            ser_pyr.finish();

            assert_eq!(
                par_pyr.levels, ser_pyr.levels,
                "par vs ser mismatch ch={ch}"
            );
        }
    }

    #[test]
    fn unfinished_pyramid_query_includes_unfolded_tail_and_write_block_guards_overflow() {
        // 5 L0 buckets (1280 frames): L1 has only 1 bucket (0..1024) before finish().
        // Put silence in 0..1024 and a loud spike in 1024..1280.
        let mut pyr = WaveformPyramid::new(48_000, 1).expect("pyr");
        let mut pcm = vec![0i16; 1024];
        pcm.extend_from_slice(&[20_000i16; 256]);
        pyr.push_interleaved_i16(&pcm);

        // Query full 0..1280 into 1 column BEFORE finish(): must still see the 20_000 spike!
        let mut cols = Vec::new();
        pyr.query_columns(0, 1280, 1, &mut cols);
        assert_eq!(cols.len(), 1);
        assert_eq!(
            cols[0].max, 20_000,
            "unfinished pyramid dropped unfolded L0 tail"
        );

        // Huge block_index must not overflow or panic.
        pyr.write_block_i16(usize::MAX, &[100i16; 256]);
        assert_eq!(pyr.total_frames(), 1280);
    }
}
