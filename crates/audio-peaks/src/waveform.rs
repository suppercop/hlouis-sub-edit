//! Incremental multi-resolution waveform peak pyramid (min/max/RMS).

#![forbid(unsafe_code)]

use crate::AudioPeaksError;
#[cfg(feature = "rayon")]
use rayon::prelude::*;
use std::sync::Arc;

const PAGE_SHIFT: usize = 8;
const PAGE_BUCKETS: usize = 1 << PAGE_SHIFT; // 256 buckets = 1,536 bytes per page
const PAGE_MASK: usize = PAGE_BUCKETS - 1;

type PeakPage = [PeakBucket; PAGE_BUCKETS];

/// Copy-on-write fixed-page mip storage (`256` [`PeakBucket`]s per `Arc` page).
///
/// Cloning a `WaveformPyramid` (e.g. UI snapshots every 48 ms) copies only page pointers and
/// bumps atomic refcounts in microseconds; sparse EOF writes only allocate `Some(Arc)` for dirty
/// pages while leaving untouched gaps as `None`.
#[derive(Debug, Clone, Default)]
struct PagedLevel {
    pages: Vec<Option<Arc<PeakPage>>>,
    len: usize,
}

impl PartialEq for PagedLevel {
    fn eq(&self, other: &Self) -> bool {
        if self.len != other.len {
            return false;
        }
        let num_pages = self.len.div_ceil(PAGE_BUCKETS);
        for p in 0..num_pages {
            let valid = (self.len - p * PAGE_BUCKETS).min(PAGE_BUCKETS);
            let a = self.pages.get(p).and_then(Option::as_ref);
            let b = other.pages.get(p).and_then(Option::as_ref);
            match (a, b) {
                (Some(pa), Some(pb)) => {
                    if pa[..valid] != pb[..valid] {
                        return false;
                    }
                }
                (Some(pa), None) => {
                    if pa[..valid].iter().any(|x| *x != PeakBucket::default()) {
                        return false;
                    }
                }
                (None, Some(pb)) => {
                    if pb[..valid].iter().any(|x| *x != PeakBucket::default()) {
                        return false;
                    }
                }
                (None, None) => {}
            }
        }
        true
    }
}

impl PagedLevel {
    #[inline]
    const fn len(&self) -> usize {
        self.len
    }

    #[inline]
    const fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[cfg(test)]
    fn get(&self, idx: usize) -> PeakBucket {
        if idx >= self.len {
            return PeakBucket::default();
        }
        match self.pages.get(idx >> PAGE_SHIFT) {
            Some(Some(page)) => page[idx & PAGE_MASK],
            _ => PeakBucket::default(),
        }
    }

    fn heap_bytes(&self) -> usize {
        let ptr_bytes = self.pages.capacity() * std::mem::size_of::<Option<Arc<PeakPage>>>();
        let page_bytes =
            self.pages.iter().filter(|p| p.is_some()).count() * std::mem::size_of::<PeakPage>();
        ptr_bytes + page_bytes
    }

    fn preallocate_pages_for(&mut self, cap_buckets: usize) {
        let needed_pages = cap_buckets.div_ceil(PAGE_BUCKETS);
        if self.pages.len() < needed_pages {
            self.pages.reserve(needed_pages - self.pages.len());
            for slot in &mut self.pages {
                if slot.is_none() {
                    *slot = Some(Arc::new([PeakBucket::default(); PAGE_BUCKETS]));
                }
            }
            while self.pages.len() < needed_pages {
                self.pages
                    .push(Some(Arc::new([PeakBucket::default(); PAGE_BUCKETS])));
            }
        } else {
            for slot in &mut self.pages[..needed_pages] {
                if slot.is_none() {
                    *slot = Some(Arc::new([PeakBucket::default(); PAGE_BUCKETS]));
                }
            }
        }
    }

    fn resize_dense(&mut self, new_len: usize) {
        self.preallocate_pages_for(new_len);
        if new_len > self.len {
            self.len = new_len;
        }
    }

    #[inline]
    fn ensure_sparse_len(&mut self, min_len: usize) {
        let needed_pages = min_len.div_ceil(PAGE_BUCKETS);
        if self.pages.len() < needed_pages {
            self.pages.resize(needed_pages, None);
        }
        if min_len > self.len {
            self.len = min_len;
        }
    }

    #[inline]
    fn ensure_page_mut(&mut self, page_idx: usize) -> &mut PeakPage {
        if self.pages.len() <= page_idx {
            self.pages.resize(page_idx + 1, None);
        }
        let slot = &mut self.pages[page_idx];
        let arc = slot.get_or_insert_with(|| Arc::new([PeakBucket::default(); PAGE_BUCKETS]));
        Arc::make_mut(arc)
    }

    #[inline]
    fn set(&mut self, idx: usize, val: PeakBucket) {
        if idx >= self.len {
            self.len = idx + 1;
        }
        let page_idx = idx >> PAGE_SHIFT;
        let page = self.ensure_page_mut(page_idx);
        page[idx & PAGE_MASK] = val;
    }

    fn write_with_pages(
        &mut self,
        start: usize,
        count: usize,
        mut fill: impl FnMut(usize, &mut [PeakBucket]),
    ) {
        if count == 0 {
            return;
        }
        self.ensure_sparse_len(start + count);
        let mut written = 0usize;
        while written < count {
            let cur = start + written;
            let page_idx = cur >> PAGE_SHIFT;
            let in_page = cur & PAGE_MASK;
            let take = (count - written).min(PAGE_BUCKETS - in_page);
            let slot = &mut self.pages[page_idx];
            if let Some(arc) = slot.as_mut() {
                let page = Arc::make_mut(arc);
                fill(written, &mut page[in_page..in_page + take]);
            } else {
                let mut buf = [PeakBucket::default(); PAGE_BUCKETS];
                fill(written, &mut buf[in_page..in_page + take]);
                *slot = Some(Arc::new(buf));
            }
            written += take;
        }
    }

    fn fold_aligned_4_range(&mut self, src: &Self, parent_start: usize, parent_count: usize) {
        const PARENTS_PER_CHILD_PAGE: usize = PAGE_BUCKETS / 4; // 64
        if parent_count == 0 {
            return;
        }
        self.write_with_pages(parent_start, parent_count, |p_off, dst| {
            let base_parent = parent_start + p_off;
            let mut done = 0usize;
            while done < dst.len() {
                let cur_parent = base_parent + done;
                let child_idx = cur_parent * 4;
                let child_page_idx = child_idx >> PAGE_SHIFT;
                let child_in_page = child_idx & PAGE_MASK;
                let max_parents_in_child_page = PARENTS_PER_CHILD_PAGE - (child_in_page >> 2);
                let take_parents = (dst.len() - done).min(max_parents_in_child_page);
                let take_children = take_parents * 4;
                if let Some(Some(child_page)) = src.pages.get(child_page_idx) {
                    let src_slice = &child_page[child_in_page..child_in_page + take_children];
                    let (chunks, _) = src_slice.as_chunks::<4>();
                    for (slot, &c) in dst[done..done + take_parents].iter_mut().zip(chunks) {
                        *slot = PeakBucket::merge_4(c);
                    }
                } else {
                    dst[done..done + take_parents].fill(PeakBucket::default());
                }
                done += take_parents;
            }
        });
    }

    fn merge_range_weighted(
        &self,
        start: usize,
        end: usize,
        full_weight: u64,
        last_weight: u64,
    ) -> PeakBucket {
        if end <= start {
            return PeakBucket::default();
        }
        let count = end - start;
        let first_page = start >> PAGE_SHIFT;
        let last_page = (end - 1) >> PAGE_SHIFT;
        if first_page == last_page {
            let lo = start & PAGE_MASK;
            let hi = ((end - 1) & PAGE_MASK) + 1;
            if let Some(Some(page)) = self.pages.get(first_page) {
                return PeakBucket::merge_slice_weighted(&page[lo..hi], full_weight, last_weight);
            }
            return PeakBucket::default();
        }

        let mut min_v = i16::MAX;
        let mut max_v = i16::MIN;
        let mut weighted_sum = 0u128;
        let mut total_w = 0u128;
        let last_idx = end - 1;
        let mut pos = start;
        while pos < end {
            let p = pos >> PAGE_SHIFT;
            let lo = pos & PAGE_MASK;
            let hi = (end - (p << PAGE_SHIFT)).min(PAGE_BUCKETS);
            let base = p << PAGE_SHIFT;
            if let Some(Some(page)) = self.pages.get(p) {
                for (off, c) in page[lo..hi].iter().enumerate() {
                    let idx = base + lo + off;
                    let w = u128::from(if idx == last_idx {
                        last_weight
                    } else {
                        full_weight
                    });
                    min_v = min_v.min(c.min);
                    max_v = max_v.max(c.max);
                    let r = u128::from(c.rms);
                    weighted_sum += r * r * w;
                    total_w += w;
                }
            } else {
                for off in lo..hi {
                    let idx = base + off;
                    let w = u128::from(if idx == last_idx {
                        last_weight
                    } else {
                        full_weight
                    });
                    min_v = min_v.min(0);
                    max_v = max_v.max(0);
                    total_w += w;
                }
            }
            pos = (p + 1) << PAGE_SHIFT;
        }
        if count == 0 || total_w == 0 {
            return PeakBucket::default();
        }
        let mean_sq = u64::try_from(weighted_sum / total_w).unwrap_or(u64::MAX);
        PeakBucket {
            min: min_v,
            max: max_v,
            rms: integer_sqrt_u64(mean_sq),
        }
    }
}

struct PageCursor<'a> {
    level: &'a PagedLevel,
    cur_idx: usize,
    cur_page: Option<&'a PeakPage>,
}

impl<'a> PageCursor<'a> {
    #[inline]
    fn new(level: &'a PagedLevel, first_idx: usize) -> Self {
        let first_page = first_idx >> PAGE_SHIFT;
        Self {
            level,
            cur_idx: first_page,
            cur_page: level.pages.get(first_page).and_then(Option::as_deref),
        }
    }

    #[inline]
    fn page_for(&mut self, page_idx: usize) -> Option<&'a PeakPage> {
        if page_idx != self.cur_idx {
            self.cur_idx = page_idx;
            self.cur_page = self.level.pages.get(page_idx).and_then(Option::as_deref);
        }
        self.cur_page
    }

    #[inline]
    fn get_bucket(&mut self, idx: usize) -> PeakBucket {
        match self.page_for(idx >> PAGE_SHIFT) {
            Some(p) => p[idx & PAGE_MASK],
            None => PeakBucket::default(),
        }
    }

    #[inline]
    fn merge_bucket_range(&mut self, start: usize, end: usize) -> PeakBucket {
        if end <= start {
            return PeakBucket::default();
        }
        let count = end - start;
        if count == 1 {
            return self.get_bucket(start);
        }
        let first_page = start >> PAGE_SHIFT;
        let last_page = (end - 1) >> PAGE_SHIFT;
        if first_page == last_page {
            let lo = start & PAGE_MASK;
            let hi = ((end - 1) & PAGE_MASK) + 1;
            return match self.page_for(first_page) {
                Some(p) => PeakBucket::merge_slice(&p[lo..hi]),
                None => PeakBucket::default(),
            };
        }
        let mut min_v = i16::MAX;
        let mut max_v = i16::MIN;
        let mut sum_sq = 0u64;
        let mut pos = start;
        while pos < end {
            let p = pos >> PAGE_SHIFT;
            let lo = pos & PAGE_MASK;
            let hi = (end - (p << PAGE_SHIFT)).min(PAGE_BUCKETS);
            if let Some(page) = self.page_for(p) {
                for c in &page[lo..hi] {
                    min_v = min_v.min(c.min);
                    max_v = max_v.max(c.max);
                    let r = u64::from(c.rms);
                    sum_sq += r * r;
                }
            } else {
                min_v = min_v.min(0);
                max_v = max_v.max(0);
            }
            pos = (p + 1) << PAGE_SHIFT;
        }
        PeakBucket {
            min: min_v,
            max: max_v,
            rms: integer_sqrt_u64(sum_sq / (count as u64)),
        }
    }

    #[inline]
    fn merge_bucket_range_weighted(
        &mut self,
        start: usize,
        end: usize,
        full_weight: u64,
        last_weight: u64,
    ) -> PeakBucket {
        self.level
            .merge_range_weighted(start, end, full_weight, last_weight)
    }
}

#[inline]
fn merge_page_buckets(page: &PeakPage, b0_local: usize, b1_local: usize) -> PeakBucket {
    if b1_local <= b0_local + 1 {
        page[b0_local]
    } else if b1_local == b0_local + 2 {
        PeakBucket::merge_2(page[b0_local], page[b0_local + 1])
    } else if b1_local == b0_local + 3 {
        PeakBucket::merge_3(page[b0_local], page[b0_local + 1], page[b0_local + 2])
    } else {
        PeakBucket::merge_slice(&page[b0_local..b1_local])
    }
}

const PAGE_SHIFT_U32: u32 = 8;

fn fill_query_columns_rem_zero(
    cursor: &mut PageCursor<'_>,
    dst_slice: &mut [PeakBucket],
    mut c0: u64,
    step: u64,
    bucket_shift: u32,
) {
    let num_columns = dst_slice.len();
    let page_frame_shift = bucket_shift + PAGE_SHIFT_U32;
    let mut i = 0usize;
    while i < num_columns {
        let p_idx = usize::try_from(c0 >> page_frame_shift).unwrap_or(usize::MAX);
        let page_end_frame = ((p_idx as u64) + 1) << page_frame_shift;
        let safe_cols = usize::try_from((page_end_frame - c0) / step).unwrap_or(usize::MAX);
        let chunk_end = i.saturating_add(safe_cols).min(num_columns);
        if let Some(page) = cursor.page_for(p_idx) {
            if step < (1u64 << bucket_shift) {
                let chunk = &mut dst_slice[i..chunk_end];
                let n = chunk.len();
                let mut k = 0usize;
                while k < n {
                    let cur_b_end = ((c0 >> bucket_shift) + 1) << bucket_shift;
                    let same = usize::try_from((cur_b_end - c0) / step)
                        .unwrap_or(n)
                        .min(n - k);
                    #[allow(clippy::cast_possible_truncation)]
                    let b0_local = ((c0 >> bucket_shift) as usize) & PAGE_MASK;
                    if same > 0 {
                        chunk[k..k + same].fill(page[b0_local]);
                        c0 += (same as u64) * step;
                        k += same;
                    }
                    if k < n {
                        let c1 = c0 + step;
                        #[allow(clippy::cast_possible_truncation)]
                        let b0 = ((c0 >> bucket_shift) as usize) & PAGE_MASK;
                        #[allow(clippy::cast_possible_truncation)]
                        let b1 = ((((c1 - 1) >> bucket_shift) as usize) & PAGE_MASK) + 1;
                        chunk[k] = merge_page_buckets(page, b0, b1);
                        c0 = c1;
                        k += 1;
                    }
                }
            } else {
                for dst in &mut dst_slice[i..chunk_end] {
                    let c1 = c0 + step;
                    #[allow(clippy::cast_possible_truncation)]
                    let b0_local = ((c0 >> bucket_shift) as usize) & PAGE_MASK;
                    #[allow(clippy::cast_possible_truncation)]
                    let b1_local = ((((c1 - 1) >> bucket_shift) as usize) & PAGE_MASK) + 1;
                    *dst = merge_page_buckets(page, b0_local, b1_local);
                    c0 = c1;
                }
            }
        } else {
            dst_slice[i..chunk_end].fill(PeakBucket::default());
            c0 += ((chunk_end - i) as u64) * step;
        }
        i = chunk_end;
        if i < num_columns {
            let c1 = c0 + step;
            #[allow(clippy::cast_possible_truncation)]
            let b0 = (c0 >> bucket_shift) as usize;
            #[allow(clippy::cast_possible_truncation)]
            let b1 = ((c1 - 1) >> bucket_shift) as usize + 1;
            dst_slice[i] = cursor.merge_bucket_range(b0, b1);
            c0 = c1;
            i += 1;
        }
    }
}

fn fill_query_columns_rem_nonzero(
    cursor: &mut PageCursor<'_>,
    dst_slice: &mut [PeakBucket],
    mut c0: u64,
    step: u64,
    rem: u64,
    cols_u64: u64,
    bucket_shift: u32,
) {
    let num_columns = dst_slice.len();
    let page_frame_shift = bucket_shift + PAGE_SHIFT_U32;
    let mut acc = 0u64;
    let mut i = 0usize;
    while i < num_columns {
        let p_idx = usize::try_from(c0 >> page_frame_shift).unwrap_or(usize::MAX);
        let page_end_frame = ((p_idx as u64) + 1) << page_frame_shift;
        if let Some(page) = cursor.page_for(p_idx) {
            while i < num_columns {
                let (c1, next_acc) = if acc + rem >= cols_u64 {
                    (c0 + step + 1, acc + rem - cols_u64)
                } else {
                    (c0 + step, acc + rem)
                };
                if c1 > page_end_frame {
                    break;
                }
                #[allow(clippy::cast_possible_truncation)]
                let b0_local = ((c0 >> bucket_shift) as usize) & PAGE_MASK;
                #[allow(clippy::cast_possible_truncation)]
                let b1_local = ((((c1 - 1) >> bucket_shift) as usize) & PAGE_MASK) + 1;
                dst_slice[i] = merge_page_buckets(page, b0_local, b1_local);
                c0 = c1;
                acc = next_acc;
                i += 1;
            }
        } else {
            while i < num_columns {
                let (c1, next_acc) = if acc + rem >= cols_u64 {
                    (c0 + step + 1, acc + rem - cols_u64)
                } else {
                    (c0 + step, acc + rem)
                };
                if c1 > page_end_frame {
                    break;
                }
                dst_slice[i] = PeakBucket::default();
                c0 = c1;
                acc = next_acc;
                i += 1;
            }
        }
        if i < num_columns {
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
            dst_slice[i] = cursor.merge_bucket_range(b0, b1);
            c0 = c1;
            i += 1;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn fill_query_columns_fast(
    buckets: &PagedLevel,
    dst_slice: &mut [PeakBucket],
    mut c0: u64,
    step: u64,
    rem: u64,
    cols_u64: u64,
    bucket_shift: u32,
    stored_len: usize,
    full_bucket_frames: u64,
    last_stored_frames: u64,
    has_partial_tail: bool,
) {
    let mut cursor = PageCursor::new(
        buckets,
        usize::try_from(c0 >> bucket_shift).unwrap_or(stored_len),
    );
    if step >= 1 && rem == 0 {
        if !has_partial_tail {
            fill_query_columns_rem_zero(&mut cursor, dst_slice, c0, step, bucket_shift);
            return;
        }
        let full_frame_limit = ((stored_len.saturating_sub(1)) as u64) << bucket_shift;
        let full_cols = if c0 >= full_frame_limit {
            0
        } else {
            usize::try_from((full_frame_limit - c0) / step)
                .unwrap_or(dst_slice.len())
                .min(dst_slice.len())
        };
        if full_cols > 0 {
            fill_query_columns_rem_zero(
                &mut cursor,
                &mut dst_slice[..full_cols],
                c0,
                step,
                bucket_shift,
            );
            c0 += (full_cols as u64) * step;
        }
        for dst in &mut dst_slice[full_cols..] {
            let c1 = c0 + step;
            #[allow(clippy::cast_possible_truncation)]
            let b0 = (c0 >> bucket_shift) as usize;
            #[allow(clippy::cast_possible_truncation)]
            let b1 = ((c1 - 1) >> bucket_shift) as usize + 1;
            *dst = if b1 <= b0 + 1 {
                cursor.get_bucket(b0)
            } else if b1 == stored_len {
                cursor.merge_bucket_range_weighted(b0, b1, full_bucket_frames, last_stored_frames)
            } else {
                cursor.merge_bucket_range(b0, b1)
            };
            c0 = c1;
        }
        return;
    }

    if step >= 1 && !has_partial_tail {
        fill_query_columns_rem_nonzero(
            &mut cursor,
            dst_slice,
            c0,
            step,
            rem,
            cols_u64,
            bucket_shift,
        );
        return;
    }

    let mut acc = 0u64;
    if step >= 1 {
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
                cursor.get_bucket(b0)
            } else if b1 == stored_len {
                cursor.merge_bucket_range_weighted(b0, b1, full_bucket_frames, last_stored_frames)
            } else {
                cursor.merge_bucket_range(b0, b1)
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
                cursor.get_bucket(b0)
            } else if b1 == stored_len && has_partial_tail {
                cursor.merge_bucket_range_weighted(b0, b1, full_bucket_frames, last_stored_frames)
            } else {
                cursor.merge_bucket_range(b0, b1)
            };
            c0 = c1;
        }
    }
}

/// Base bucket size in audio frames (256 frames = 5.33 ms at 48 kHz).
pub const BASE_BUCKET_FRAMES: usize = 256;
const BASE_BUCKET_SHIFT: u32 = 8;

/// Number of mip levels (`256`, `1024`, `4096`, `16384`, `65536` frames per bucket).
const NUM_MIP_LEVELS: usize = 5;

/// Factor between adjacent mip levels.
const MIP_RATIO: usize = 4;

/// Minimum full L0 buckets in a single `push_interleaved_i16` call before using `rayon`.
#[cfg(feature = "rayon")]
const PARALLEL_BUCKET_THRESHOLD: usize = 1024;

/// Number of audio frames in one random-access pyramid block (`65,536` frames = `256` L0 buckets,
/// `64` L1, `16` L2, `4` L3, `1` L4), matching `audio_cache::DEFAULT_BLOCK_FRAMES`.
pub const PYRAMID_BLOCK_FRAMES: usize = BASE_BUCKET_FRAMES * 256;

/// Quarter-block frame count (`16,384` frames = `64` L0, `16` L1, `4` L2, `1` L3 buckets) aligned on
/// L0..L3 boundaries for fast initial waveform paint and low-latency priority audio seeking.
pub const QUARTER_BLOCK_FRAMES: usize = BASE_BUCKET_FRAMES * 64;

/// Standard SMPTE / `FFmpeg` multichannel audio layouts for ITU-R BS.775 mono downmixing
/// (matching Aegisub 3.5.1 `DownmixingAudioProvider` / `libswresample` defaults).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelLayout {
    /// 1.0: `FC`
    Mono,
    /// 2.0: `FL, FR`
    Stereo,
    /// 2.1: `FL, FR, LFE`
    Surround21,
    /// 3.0: `FL, FR, FC`
    Surround30,
    /// 4.0: `FL, FR, BL, BR`
    Quad,
    /// 5.0: `FL, FR, FC, BL, BR`
    Surround50,
    /// 5.1: `FL, FR, FC, LFE, BL/SL, BR/SR`
    Surround51,
    /// 7.1: `FL, FR, FC, LFE, BL, BR, SL, SR`
    Surround71,
    /// Arbitrary channel count (uses equal channel weighting).
    Generic(u16),
}

impl ChannelLayout {
    /// Selects the standard SMPTE / `FFmpeg` channel layout for a given channel count.
    ///
    /// # Errors
    /// Returns [`AudioPeaksError::InvalidChannels`] when `channels == 0`.
    pub const fn default_for_channels(channels: u16) -> Result<Self, AudioPeaksError> {
        match channels {
            0 => Err(AudioPeaksError::InvalidChannels(0)),
            1 => Ok(Self::Mono),
            2 => Ok(Self::Stereo),
            3 => Ok(Self::Surround30),
            4 => Ok(Self::Quad),
            5 => Ok(Self::Surround50),
            6 => Ok(Self::Surround51),
            8 => Ok(Self::Surround71),
            n => Ok(Self::Generic(n)),
        }
    }

    /// Number of channels in this layout.
    #[inline]
    #[must_use]
    pub const fn channels(self) -> u16 {
        match self {
            Self::Mono => 1,
            Self::Stereo => 2,
            Self::Surround21 | Self::Surround30 => 3,
            Self::Quad => 4,
            Self::Surround50 => 5,
            Self::Surround51 => 6,
            Self::Surround71 => 8,
            Self::Generic(n) => n,
        }
    }

    /// Fixed-point Q15 (`sum == 32768`) ITU-R BS.775 / `FFmpeg` `swr` mono downmix weights.
    ///
    /// Center dialogue is weighted by `sqrt(2)` relative to L/R, surrounds by `1/sqrt(2)`,
    /// and LFE is excluded (`0`) per `FFmpeg` `swr` default so subwoofer rumble does not mask
    /// speech transients. Returns `None` for [`Self::Generic`].
    #[inline]
    #[must_use]
    pub const fn itu_mono_weights_q15(self) -> Option<&'static [i32]> {
        const W_MONO: [i32; 1] = [32_768];
        const W_STEREO: [i32; 2] = [16_384, 16_384];
        const W_21: [i32; 3] = [16_384, 16_384, 0];
        const W_30: [i32; 3] = [9_598, 9_598, 13_572];
        const W_QUAD: [i32; 4] = [9_598, 9_598, 6_786, 6_786];
        const W_50: [i32; 5] = [6_786, 6_786, 9_598, 4_799, 4_799];
        const W_51: [i32; 6] = [6_786, 6_786, 9_598, 0, 4_799, 4_799];
        const W_71: [i32; 8] = [5_249, 5_249, 7_424, 0, 3_712, 3_712, 3_711, 3_711];

        match self {
            Self::Mono => Some(&W_MONO),
            Self::Stereo => Some(&W_STEREO),
            Self::Surround21 => Some(&W_21),
            Self::Surround30 => Some(&W_30),
            Self::Quad => Some(&W_QUAD),
            Self::Surround50 => Some(&W_50),
            Self::Surround51 => Some(&W_51),
            Self::Surround71 => Some(&W_71),
            Self::Generic(_) => None,
        }
    }
}

/// Strategy used by [`WaveformPyramid`] to collapse multichannel frames to a mono peak stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DownmixMode {
    /// Equal-weight integer average across all channels.
    #[default]
    Equal,
    /// Layout-aware ITU-R BS.775 / `FFmpeg` `swr` mono downmix (Aegisub 3.5.1 reference).
    ItuRBs775(ChannelLayout),
    /// Extract a single channel (`0..channels`) without mixing other channels.
    SingleChannel(u16),
}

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
    downmix: DownmixMode,
    total_frames: u64,
    /// Mip levels: level `k` covers `BASE_BUCKET_FRAMES * 4^k` frames per bucket (COW 256-bucket pages).
    levels: [PagedLevel; NUM_MIP_LEVELS],
    /// Partial mono-mixed frame accumulator (< 256 frames) carried across incremental chunks.
    partial_min: i16,
    partial_max: i16,
    partial_sum_sq: u64,
    partial_count: usize,
    /// Number of base buckets already folded into higher mip levels.
    folded_counts: [usize; NUM_MIP_LEVELS],
    /// Monotonic revision counter incremented whenever any bucket/page data mutates.
    revision: u64,
}

impl WaveformPyramid {
    /// Creates an empty incremental waveform pyramid using equal-weight channel averaging.
    ///
    /// # Errors
    /// Returns [`AudioPeaksError`] if `sample_rate` is outside `8_000..=384_000` or `channels == 0`.
    pub fn new(sample_rate: u32, channels: u16) -> Result<Self, AudioPeaksError> {
        Self::with_downmix(sample_rate, channels, DownmixMode::Equal)
    }

    /// Creates an empty incremental waveform pyramid with an explicit [`DownmixMode`]
    /// (e.g. [`DownmixMode::ItuRBs775`] for Aegisub 3.5.1 / `FFmpeg` 5.1/7.1 downmix, or
    /// [`DownmixMode::SingleChannel`] to inspect a single channel such as Center dialogue).
    ///
    /// # Errors
    /// Returns [`AudioPeaksError`] if `sample_rate` is outside `8_000..=384_000`, `channels == 0`,
    /// a `SingleChannel` index is out of range, or a `ChannelLayout` does not match `channels`.
    pub fn with_downmix(
        sample_rate: u32,
        channels: u16,
        downmix: DownmixMode,
    ) -> Result<Self, AudioPeaksError> {
        if !(crate::MIN_SAMPLE_RATE..=crate::MAX_SAMPLE_RATE).contains(&sample_rate) {
            return Err(AudioPeaksError::InvalidSampleRate(sample_rate));
        }
        if channels == 0 {
            return Err(AudioPeaksError::InvalidChannels(channels));
        }
        match downmix {
            DownmixMode::Equal => {}
            DownmixMode::ItuRBs775(layout) => {
                if layout.channels() != channels {
                    return Err(AudioPeaksError::LayoutChannelMismatch {
                        layout_channels: layout.channels(),
                        channels,
                    });
                }
            }
            DownmixMode::SingleChannel(ch_idx) => {
                if ch_idx >= channels {
                    return Err(AudioPeaksError::InvalidChannelIndex {
                        channel: ch_idx,
                        channels,
                    });
                }
            }
        }
        Ok(Self {
            sample_rate,
            channels: usize::from(channels),
            downmix,
            total_frames: 0,
            levels: std::array::from_fn(|_| PagedLevel::default()),
            partial_min: i16::MAX,
            partial_max: i16::MIN,
            partial_sum_sq: 0,
            partial_count: 0,
            folded_counts: [0; NUM_MIP_LEVELS],
            revision: 0,
        })
    }

    /// Pre-allocates COW bucket pages for an expected total frame count to avoid reallocations.
    pub fn reserve_frames(&mut self, expected_frames: u64) {
        let mut stride = BASE_BUCKET_FRAMES as u64;
        for lvl in &mut self.levels {
            let cap = usize::try_from(expected_frames.div_ceil(stride)).unwrap_or(0);
            lvl.preallocate_pages_for(cap);
            stride = stride.saturating_mul(MIP_RATIO as u64);
        }
    }

    /// Pre-sizes all mip levels with zeroed COW pages for `expected_frames` so random-access
    /// [`Self::write_block_i16`] calls perform zero heap allocations.
    pub fn resize_for_frames(&mut self, expected_frames: u64) {
        let mut stride = BASE_BUCKET_FRAMES as u64;
        for lvl in &mut self.levels {
            let len = usize::try_from(expected_frames.div_ceil(stride)).unwrap_or(0);
            lvl.resize_dense(len);
            stride = stride.saturating_mul(MIP_RATIO as u64);
        }
    }

    /// Sample rate in Hz.
    #[inline]
    #[must_use]
    pub const fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Number of input channels configured for this pyramid.
    #[inline]
    #[must_use]
    #[allow(clippy::cast_possible_truncation)]
    pub const fn channels(&self) -> u16 {
        self.channels as u16
    }

    /// Active downmix strategy.
    #[inline]
    #[must_use]
    pub const fn downmix_mode(&self) -> DownmixMode {
        self.downmix
    }

    /// Total frames ingested so far.
    #[inline]
    #[must_use]
    pub const fn total_frames(&self) -> u64 {
        self.total_frames
    }

    /// Monotonic page-mutation revision counter (incremented whenever bucket data changes).
    #[inline]
    #[must_use]
    pub const fn revision(&self) -> u64 {
        self.revision
    }

    /// Approximate heap memory used by the pyramid in bytes.
    #[must_use]
    pub fn heap_bytes(&self) -> usize {
        self.levels.iter().map(PagedLevel::heap_bytes).sum()
    }

    /// Pushes interleaved `i16` PCM samples incrementally (zero heap allocation in hot loop).
    pub fn push_interleaved_i16(&mut self, samples: &[i16]) {
        let ch = self.channels;
        let downmix = self.downmix;
        let frame_count = samples.len() / ch;
        if frame_count == 0 {
            return;
        }
        let mut l0_write_idx =
            usize::try_from(self.total_frames / (BASE_BUCKET_FRAMES as u64)).unwrap_or(usize::MAX);
        self.revision = self.revision.wrapping_add(1);
        self.total_frames = self.total_frames.saturating_add(frame_count as u64);
        let mut frame_idx = 0usize;

        // Finish any partial 256-frame bucket first.
        if self.partial_count > 0 {
            let need = BASE_BUCKET_FRAMES - self.partial_count;
            let take = need.min(frame_count);
            self.accumulate_partial_i16(&samples[..take * ch]);
            frame_idx += take;
            if self.partial_count == BASE_BUCKET_FRAMES {
                self.flush_partial_bucket_at(l0_write_idx);
                l0_write_idx += 1;
            }
        }

        // Fast SIMD-friendly path for full 256-frame chunks.
        let rem_frames = frame_count - frame_idx;
        let full_buckets = rem_frames / BASE_BUCKET_FRAMES;
        if full_buckets > 0 {
            let base_slice =
                &samples[frame_idx * ch..(frame_idx + full_buckets * BASE_BUCKET_FRAMES) * ch];
            let start_len = l0_write_idx;
            self.levels[0].ensure_sparse_len(start_len + full_buckets);

            #[cfg(feature = "rayon")]
            if full_buckets >= PARALLEL_BUCKET_THRESHOLD {
                // Align to page boundary so parallel workers mutate completely disjoint `Arc` pages.
                let mut written = 0usize;
                let misalign = start_len & PAGE_MASK;
                if misalign != 0 {
                    let lead = (PAGE_BUCKETS - misalign).min(full_buckets);
                    let lead_src = &base_slice[..lead * BASE_BUCKET_FRAMES * ch];
                    self.levels[0].write_with_pages(start_len, lead, |off, dst| {
                        let s = &lead_src[off * BASE_BUCKET_FRAMES * ch
                            ..(off + dst.len()) * BASE_BUCKET_FRAMES * ch];
                        fill_l0_buckets(dst, s, ch, downmix);
                    });
                    written = lead;
                }
                let aligned_rem = full_buckets - written;
                if aligned_rem > 0 {
                    let aligned_start = start_len + written;
                    let first_page = aligned_start >> PAGE_SHIFT;
                    let end_idx = start_len + full_buckets;
                    let last_page = (end_idx - 1) >> PAGE_SHIFT;
                    let par_src = &base_slice[written * BASE_BUCKET_FRAMES * ch..];
                    let samples_per_page = PAGE_BUCKETS * BASE_BUCKET_FRAMES * ch;
                    self.levels[0].pages[first_page..=last_page]
                        .par_iter_mut()
                        .zip(par_src.par_chunks(samples_per_page))
                        .for_each(|(slot, src_chunk)| {
                            let n_buckets = src_chunk.len() / (BASE_BUCKET_FRAMES * ch);
                            if let Some(arc) = slot.as_mut() {
                                let page = Arc::make_mut(arc);
                                fill_l0_buckets(&mut page[..n_buckets], src_chunk, ch, downmix);
                            } else {
                                let mut buf = [PeakBucket::default(); PAGE_BUCKETS];
                                fill_l0_buckets(&mut buf[..n_buckets], src_chunk, ch, downmix);
                                *slot = Some(Arc::new(buf));
                            }
                        });
                }
                frame_idx += full_buckets * BASE_BUCKET_FRAMES;
                if frame_idx < frame_count {
                    self.accumulate_partial_i16(&samples[frame_idx * ch..frame_count * ch]);
                }
                self.fold_higher_levels();
                return;
            }

            self.levels[0].write_with_pages(start_len, full_buckets, |off, dst| {
                let s = &base_slice
                    [off * BASE_BUCKET_FRAMES * ch..(off + dst.len()) * BASE_BUCKET_FRAMES * ch];
                fill_l0_buckets(dst, s, ch, downmix);
            });
            frame_idx += full_buckets * BASE_BUCKET_FRAMES;
        }

        // Accumulate trailing < 256 frames into partial state.
        if frame_idx < frame_count {
            self.accumulate_partial_i16(&samples[frame_idx * ch..frame_count * ch]);
        }

        self.fold_higher_levels();
    }

    /// Writes a block-aligned chunk of interleaved `i16` PCM at `block_index`
    /// (`block_index * PYRAMID_BLOCK_FRAMES`), updating all 5 mip levels in place.
    ///
    /// Zero heap allocations when pre-sized via [`Self::resize_for_frames`].
    pub fn write_block_i16(&mut self, block_index: usize, samples: &[i16]) {
        self.write_aligned_buckets_i16(block_index, PYRAMID_BLOCK_FRAMES, 256, samples);
    }

    /// Writes a quarter-block-aligned chunk (`QUARTER_BLOCK_FRAMES = 16,384` frames = `64` L0
    /// buckets) at `quarter_index`, updating all 5 mip levels cleanly including shared L4 parents.
    pub fn write_quarter_block_i16(&mut self, quarter_index: usize, samples: &[i16]) {
        self.write_aligned_buckets_i16(quarter_index, QUARTER_BLOCK_FRAMES, 64, samples);
    }

    fn write_aligned_buckets_i16(
        &mut self,
        block_index: usize,
        block_frames: usize,
        buckets_per_block: usize,
        samples: &[i16],
    ) {
        let ch = self.channels;
        let downmix = self.downmix;
        let frame_count = (samples.len() / ch).min(block_frames);
        if frame_count == 0 {
            return;
        }
        let Some(base_start) = block_index.checked_mul(buckets_per_block) else {
            return;
        };
        let num_l0 = frame_count.div_ceil(BASE_BUCKET_FRAMES);
        let Some(base_end) = base_start.checked_add(num_l0) else {
            return;
        };
        self.revision = self.revision.wrapping_add(1);
        let block_start_frame = (block_index as u64).saturating_mul(block_frames as u64);
        let block_end_frame = block_start_frame.saturating_add(frame_count as u64);
        if block_end_frame > self.total_frames {
            self.total_frames = block_end_frame;
        }

        let full_buckets = frame_count / BASE_BUCKET_FRAMES;
        let full_slice = &samples[..full_buckets * BASE_BUCKET_FRAMES * ch];
        self.levels[0].ensure_sparse_len(base_end);
        self.levels[0].write_with_pages(base_start, full_buckets, |off, dst| {
            let s = &full_slice
                [off * BASE_BUCKET_FRAMES * ch..(off + dst.len()) * BASE_BUCKET_FRAMES * ch];
            fill_l0_buckets(dst, s, ch, downmix);
        });

        let rem_start = full_buckets * BASE_BUCKET_FRAMES;
        if rem_start < frame_count {
            let tail = &samples[rem_start * ch..frame_count * ch];
            self.levels[0].set(
                base_start + full_buckets,
                reduce_partial_i16(tail, ch, downmix),
            );
        }

        // Fold L0 -> L1 -> L2 -> L3 -> L4 using `self.total_frames` for valid sibling child
        // ranges and exact tail frame weights so out-of-order writes and sparse COW pages
        // only allocate touched dirty pages.
        let mut child_start = base_start;
        let mut child_count = num_l0;
        let mut child_stride = BASE_BUCKET_FRAMES as u64;

        for lvl in 1..NUM_MIP_LEVELS {
            let child_end = child_start.saturating_add(child_count);
            let parent_start = child_start / MIP_RATIO;
            let parent_end = child_end.div_ceil(MIP_RATIO);
            let parent_count = parent_end - parent_start;
            self.levels[lvl].ensure_sparse_len(parent_end);
            let prev_len = self.levels[lvl - 1].len();
            let valid_children = usize::try_from(self.total_frames.div_ceil(child_stride))
                .unwrap_or(prev_len)
                .min(prev_len);
            let tail_mod = self.total_frames % child_stride;
            let last_child_frames = if self.total_frames > 0 && tail_mod == 0 {
                child_stride
            } else {
                tail_mod.max(1)
            };

            let (prev_levels, cur_levels) = self.levels.split_at_mut(lvl);
            let prev = &prev_levels[lvl - 1];
            let cur = &mut cur_levels[0];

            let all_full_aligned = child_start.is_multiple_of(MIP_RATIO)
                && child_count.is_multiple_of(MIP_RATIO)
                && child_end <= valid_children
                && (child_end < valid_children || last_child_frames == child_stride);
            if all_full_aligned {
                cur.fold_aligned_4_range(prev, parent_start, parent_count);
            } else {
                let mut cursor = PageCursor::new(prev, parent_start * MIP_RATIO);
                cur.write_with_pages(parent_start, parent_count, |p_off, dst| {
                    for (i, slot) in dst.iter_mut().enumerate() {
                        let parent_idx = parent_start + p_off + i;
                        let c0 = parent_idx * MIP_RATIO;
                        let c1 = (c0 + MIP_RATIO).min(valid_children);
                        if c1 <= c0 {
                            continue;
                        }
                        let is_tail_group =
                            c1 == valid_children && last_child_frames != child_stride;
                        *slot = if is_tail_group {
                            prev.merge_range_weighted(c0, c1, child_stride, last_child_frames)
                        } else {
                            cursor.merge_bucket_range(c0, c1)
                        };
                    }
                });
            }
            // Keep folded_counts synchronized up to `valid_children` so a subsequent finish() does
            // not append duplicates or fold pre-sized phantom tail buckets.
            self.folded_counts[lvl - 1] = valid_children;

            child_stride *= MIP_RATIO as u64;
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
            let mut l0_write_idx = usize::try_from(self.total_frames / (BASE_BUCKET_FRAMES as u64))
                .unwrap_or(usize::MAX);
            self.revision = self.revision.wrapping_add(1);
            self.total_frames = self.total_frames.saturating_add(frame_count as u64);
            let inv_ch = 1.0 / (ch as f32);
            let single_ch = match self.downmix {
                DownmixMode::SingleChannel(c) => Some(usize::from(c)),
                DownmixMode::Equal | DownmixMode::ItuRBs775(_) => None,
            };
            for frame in samples[..frame_count * ch].chunks_exact(ch) {
                let mixed = if let Some(idx) = single_ch {
                    frame[idx]
                } else {
                    frame.iter().copied().sum::<f32>() * inv_ch
                };
                #[allow(clippy::cast_possible_truncation)]
                let sample = (mixed.clamp(-1.0, 1.0) * 32_767.0).round() as i16;
                self.partial_min = self.partial_min.min(sample);
                self.partial_max = self.partial_max.max(sample);
                let s = i64::from(sample);
                self.partial_sum_sq += (s * s).cast_unsigned();
                self.partial_count += 1;
                if self.partial_count == BASE_BUCKET_FRAMES {
                    self.flush_partial_bucket_at(l0_write_idx);
                    l0_write_idx += 1;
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
            f32_pcm_to_i16(slice, &mut stack_buf[..n]);
            self.push_interleaved_i16(&stack_buf[..n]);
        }
    }

    /// Flushes any trailing partial bucket (< 256 frames) and finalizes higher mip levels.
    pub fn finish(&mut self) {
        let mut mutated = false;
        let mut tail_frames = BASE_BUCKET_FRAMES as u64;
        if self.partial_count > 0 {
            tail_frames = self.partial_count as u64;
            let write_idx = usize::try_from(
                self.total_frames.saturating_sub(tail_frames) / (BASE_BUCKET_FRAMES as u64),
            )
            .unwrap_or(self.levels[0].len());
            self.flush_partial_bucket_at(write_idx);
            mutated = true;
        }
        self.fold_higher_levels();
        // Fold trailing partial groups (< 4) at each higher mip level with exact frame weights.
        let mut child_full_frames = BASE_BUCKET_FRAMES as u64;
        let mut child_last_frames = tail_frames;
        for lvl in 1..NUM_MIP_LEVELS {
            let raw_len = self.levels[lvl - 1].len();
            let src_len = usize::try_from(self.total_frames.div_ceil(child_full_frames))
                .unwrap_or(raw_len)
                .min(raw_len);
            let done = self.folded_counts[lvl - 1].min(src_len);
            if done < src_len {
                let merged = self.levels[lvl - 1].merge_range_weighted(
                    done,
                    src_len,
                    child_full_frames,
                    child_last_frames,
                );
                let dst_idx = done / MIP_RATIO;
                self.levels[lvl].set(dst_idx, merged);
                self.folded_counts[lvl - 1] = src_len;
                mutated = true;
                let tail_len = (src_len - done) as u64;
                child_last_frames += (tail_len - 1) * child_full_frames;
            } else {
                child_last_frames = child_full_frames * (MIP_RATIO as u64);
            }
            child_full_frames *= MIP_RATIO as u64;
        }
        if mutated {
            self.revision = self.revision.wrapping_add(1);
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
            || self.total_frames == 0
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
            let folded_children = self.folded_counts[lvl - 1];
            let folded_buckets = folded_children.div_ceil(MIP_RATIO).min(level_buckets.len());
            let level_covers = (folded_children as u64)
                .checked_mul(1u64 << bucket_shift)
                .is_some_and(|cov| cov >= needed_end);
            if next_stride <= frames_per_col && folded_buckets > 0 && level_covers {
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
        let full_bucket_frames = 1u64 << bucket_shift;
        let stored_len = if level_idx == 0 {
            let full_l0 = if include_partial {
                self.total_frames / full_bucket_frames
            } else {
                self.total_frames.div_ceil(full_bucket_frames)
            };
            usize::try_from(full_l0)
                .unwrap_or(buckets.len())
                .min(buckets.len())
        } else {
            let folded_buckets = self.folded_counts[level_idx - 1].div_ceil(MIP_RATIO);
            let total_buckets = usize::try_from(self.total_frames.div_ceil(full_bucket_frames))
                .unwrap_or(buckets.len());
            folded_buckets.min(total_buckets).min(buckets.len())
        };
        let max_b = stored_len + usize::from(include_partial);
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
            fill_query_columns_fast(
                buckets,
                dst_slice,
                c0,
                step,
                rem,
                cols_u64,
                bucket_shift,
                stored_len,
                full_bucket_frames,
                last_stored_frames,
                has_partial_tail,
            );
            return;
        }

        out.clear();
        out.reserve(num_columns);
        let mask = (1u64 << bucket_shift) - 1;
        let mut cursor = PageCursor::new(
            buckets,
            usize::try_from(c0 >> bucket_shift).unwrap_or(max_b),
        );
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
                    out.push(cursor.get_bucket(b0));
                } else {
                    out.push(partial_bucket);
                }
            } else if b1 <= stored_len {
                if b1 == stored_len && last_stored_frames != full_bucket_frames {
                    out.push(cursor.merge_bucket_range_weighted(
                        b0,
                        b1,
                        full_bucket_frames,
                        last_stored_frames,
                    ));
                } else {
                    out.push(cursor.merge_bucket_range(b0, b1));
                }
            } else {
                let full_w = full_bucket_frames;
                let partial_w = self.partial_count as u64;
                let mut min_v = partial_bucket.min;
                let mut max_v = partial_bucket.max;
                let mut w_sum = u128::from(partial_bucket.rms)
                    * u128::from(partial_bucket.rms)
                    * u128::from(partial_w);
                let mut w_tot = u128::from(partial_w);
                for b in b0..stored_len {
                    let c = cursor.get_bucket(b);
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
        let downmix = self.downmix;
        for frame in slice.chunks_exact(ch) {
            let sample = mix_frame_i16(frame, downmix);
            self.partial_min = self.partial_min.min(sample);
            self.partial_max = self.partial_max.max(sample);
            let s = i64::from(sample);
            self.partial_sum_sq += (s * s).cast_unsigned();
            self.partial_count += 1;
        }
    }

    fn flush_partial_bucket_at(&mut self, write_idx: usize) {
        let n = self.partial_count.max(1) as u64;
        let rms = integer_sqrt_u64(self.partial_sum_sq / n);
        self.levels[0].set(
            write_idx,
            PeakBucket {
                min: self.partial_min,
                max: self.partial_max,
                rms,
            },
        );
        self.partial_min = i16::MAX;
        self.partial_max = i16::MIN;
        self.partial_sum_sq = 0;
        self.partial_count = 0;
    }

    fn fold_higher_levels(&mut self) {
        let mut child_stride = BASE_BUCKET_FRAMES as u64;
        for lvl in 1..NUM_MIP_LEVELS {
            let done = self.folded_counts[lvl - 1];
            let (prev_levels, cur_levels) = self.levels.split_at_mut(lvl);
            let src = &prev_levels[lvl - 1];
            let populated = self.total_frames / child_stride;
            let valid_src = usize::try_from(populated)
                .unwrap_or(src.len())
                .min(src.len());
            let pending = valid_src.saturating_sub(done) / MIP_RATIO;
            if pending > 0 {
                let start_dst = done / MIP_RATIO;
                if done.is_multiple_of(MIP_RATIO) {
                    cur_levels[0].fold_aligned_4_range(src, start_dst, pending);
                } else {
                    let mut cursor = PageCursor::new(src, done);
                    cur_levels[0].write_with_pages(start_dst, pending, |off, dst| {
                        for (i, slot) in dst.iter_mut().enumerate() {
                            let s0 = done + (off + i) * MIP_RATIO;
                            *slot = PeakBucket::merge_4([
                                cursor.get_bucket(s0),
                                cursor.get_bucket(s0 + 1),
                                cursor.get_bucket(s0 + 2),
                                cursor.get_bucket(s0 + 3),
                            ]);
                        }
                    });
                }
                self.folded_counts[lvl - 1] = done + pending * MIP_RATIO;
            }
            child_stride = child_stride.saturating_mul(MIP_RATIO as u64);
        }
    }
}

/// Per-channel multi-resolution waveform pyramid storing an independent [`WaveformPyramid`]
/// for each audio channel (enabling multichannel waveform display and per-channel inspection).
#[derive(Debug, Clone)]
pub struct MultiChannelWaveformPyramid {
    sample_rate: u32,
    channels: Vec<WaveformPyramid>,
}

impl MultiChannelWaveformPyramid {
    /// Creates a per-channel pyramid for `channels` interleaved channels.
    ///
    /// # Errors
    /// Returns [`AudioPeaksError`] if `sample_rate` is outside `8_000..=384_000` or `channels == 0`.
    pub fn new(sample_rate: u32, channels: u16) -> Result<Self, AudioPeaksError> {
        if !(crate::MIN_SAMPLE_RATE..=crate::MAX_SAMPLE_RATE).contains(&sample_rate) {
            return Err(AudioPeaksError::InvalidSampleRate(sample_rate));
        }
        if channels == 0 {
            return Err(AudioPeaksError::InvalidChannels(channels));
        }
        let mut per_ch = Vec::with_capacity(usize::from(channels));
        for ch_idx in 0..channels {
            per_ch.push(WaveformPyramid::with_downmix(
                sample_rate,
                channels,
                DownmixMode::SingleChannel(ch_idx),
            )?);
        }
        Ok(Self {
            sample_rate,
            channels: per_ch,
        })
    }

    /// Sample rate in Hz.
    #[inline]
    #[must_use]
    pub const fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Number of tracked channels.
    #[inline]
    #[must_use]
    #[allow(clippy::cast_possible_truncation)]
    pub const fn channels(&self) -> u16 {
        self.channels.len() as u16
    }

    /// Total frames ingested so far.
    #[inline]
    #[must_use]
    pub fn total_frames(&self) -> u64 {
        self.channels
            .first()
            .map_or(0, WaveformPyramid::total_frames)
    }

    /// Approximate heap memory used across all channel pyramids in bytes.
    #[must_use]
    pub fn heap_bytes(&self) -> usize {
        self.channels.iter().map(WaveformPyramid::heap_bytes).sum()
    }

    /// Pre-allocates all per-channel pyramids for `expected_frames`.
    pub fn reserve_frames(&mut self, expected_frames: u64) {
        for pyr in &mut self.channels {
            pyr.reserve_frames(expected_frames);
        }
    }

    /// Pre-sizes all per-channel pyramids for random-access [`Self::write_block_i16`] writes.
    pub fn resize_for_frames(&mut self, expected_frames: u64) {
        for pyr in &mut self.channels {
            pyr.resize_for_frames(expected_frames);
        }
    }

    /// Pushes interleaved `i16` PCM samples into every channel pyramid in a single L1-local pass.
    pub fn push_interleaved_i16(&mut self, samples: &[i16]) {
        let ch = self.channels.len();
        if ch == 0 {
            return;
        }
        if ch == 1 {
            self.channels[0].push_interleaved_i16(samples);
            return;
        }
        let frame_count = samples.len() / ch;
        if frame_count == 0 {
            return;
        }
        let mut base_idx_start =
            usize::try_from(self.channels[0].total_frames / (BASE_BUCKET_FRAMES as u64))
                .unwrap_or(usize::MAX);
        for pyr in &mut self.channels {
            pyr.revision = pyr.revision.wrapping_add(1);
            pyr.total_frames = pyr.total_frames.saturating_add(frame_count as u64);
        }

        let mut frame_idx = 0usize;
        let cur_partial = self.channels[0].partial_count;
        if cur_partial > 0 {
            let need = BASE_BUCKET_FRAMES - cur_partial;
            let take = need.min(frame_count);
            for frame in samples[..take * ch].chunks_exact(ch) {
                for (pyr, &sample) in self.channels.iter_mut().zip(frame) {
                    pyr.partial_min = pyr.partial_min.min(sample);
                    pyr.partial_max = pyr.partial_max.max(sample);
                    let s = i64::from(sample);
                    pyr.partial_sum_sq += (s * s).cast_unsigned();
                    pyr.partial_count += 1;
                }
            }
            frame_idx += take;
            if self.channels[0].partial_count == BASE_BUCKET_FRAMES {
                for pyr in &mut self.channels {
                    pyr.flush_partial_bucket_at(base_idx_start);
                }
                base_idx_start += 1;
            }
        }

        let remaining_frames = frame_count - frame_idx;
        let full_buckets = remaining_frames / BASE_BUCKET_FRAMES;
        if full_buckets > 0 {
            let base_slice =
                &samples[frame_idx * ch..(frame_idx + full_buckets * BASE_BUCKET_FRAMES) * ch];
            for pyr in &mut self.channels {
                pyr.levels[0].ensure_sparse_len(base_idx_start + full_buckets);
            }
            fill_multichannel_l0_buckets(&mut self.channels, base_slice, ch, base_idx_start);
            frame_idx += full_buckets * BASE_BUCKET_FRAMES;
        }

        if frame_idx < frame_count {
            for frame in samples[frame_idx * ch..frame_count * ch].chunks_exact(ch) {
                for (pyr, &sample) in self.channels.iter_mut().zip(frame) {
                    pyr.partial_min = pyr.partial_min.min(sample);
                    pyr.partial_max = pyr.partial_max.max(sample);
                    let s = i64::from(sample);
                    pyr.partial_sum_sq += (s * s).cast_unsigned();
                    pyr.partial_count += 1;
                }
            }
        }

        for pyr in &mut self.channels {
            pyr.fold_higher_levels();
        }
    }

    /// Pushes interleaved `f32` PCM samples into every channel pyramid in a single pass.
    pub fn push_interleaved_f32(&mut self, samples: &[f32]) {
        let ch = self.channels.len();
        if ch == 0 {
            return;
        }
        if ch > 1024 {
            for pyr in &mut self.channels {
                pyr.push_interleaved_f32(samples);
            }
            return;
        }
        let frame_count = samples.len() / ch;
        if frame_count == 0 {
            return;
        }
        // Single-pass float->i16 conversion into a 1024-sample stack buffer, feeding the
        // multichannel single-pass L1-local i16 path (~ch x faster than per-channel rescans).
        let mut stack_buf = [0i16; 1024];
        let chunk_frames = 1024 / ch;
        let chunk_samples = chunk_frames * ch;
        for slice in samples[..frame_count * ch].chunks(chunk_samples) {
            let n = slice.len();
            f32_pcm_to_i16(slice, &mut stack_buf[..n]);
            self.push_interleaved_i16(&stack_buf[..n]);
        }
    }

    /// Writes a block-aligned interleaved `i16` chunk into every channel pyramid.
    pub fn write_block_i16(&mut self, block_index: usize, samples: &[i16]) {
        for pyr in &mut self.channels {
            pyr.write_block_i16(block_index, samples);
        }
    }

    /// Flushes any trailing partial buckets across all channels.
    pub fn finish(&mut self) {
        for pyr in &mut self.channels {
            pyr.finish();
        }
    }

    /// Returns a reference to the pyramid for `channel_index`.
    #[inline]
    #[must_use]
    pub fn channel(&self, channel_index: usize) -> Option<&WaveformPyramid> {
        self.channels.get(channel_index)
    }

    /// Queries `[start_frame, end_frame)` for a single channel into `out`.
    /// Returns `false` (and clears `out`) if `channel_index >= channels()`.
    pub fn query_channel_columns(
        &self,
        channel_index: usize,
        start_frame: u64,
        end_frame: u64,
        num_columns: usize,
        out: &mut Vec<PeakBucket>,
    ) -> bool {
        let Some(pyr) = self.channels.get(channel_index) else {
            out.clear();
            return false;
        };
        pyr.query_columns(start_frame, end_frame, num_columns, out);
        true
    }
}

#[inline]
fn fill_l0_buckets(dst: &mut [PeakBucket], full_slice: &[i16], ch: usize, downmix: DownmixMode) {
    match downmix {
        DownmixMode::Equal => match ch {
            1 => {
                crate::ffi::fill_mono_l0_buckets(
                    dst,
                    full_slice.as_chunks::<BASE_BUCKET_FRAMES>().0,
                );
            }
            2 => {
                crate::ffi::fill_stereo_l0_buckets(
                    dst,
                    full_slice.as_chunks::<{ BASE_BUCKET_FRAMES * 2 }>().0,
                );
            }
            6 => {
                crate::ffi::fill_6ch_l0_buckets(
                    dst,
                    full_slice.as_chunks::<{ BASE_BUCKET_FRAMES * 6 }>().0,
                );
            }
            _ => {
                for (out, chunk) in dst
                    .iter_mut()
                    .zip(full_slice.chunks_exact(BASE_BUCKET_FRAMES * ch))
                {
                    *out = reduce_generic_i16(chunk, ch);
                }
            }
        },
        DownmixMode::ItuRBs775(layout) => match layout {
            ChannelLayout::Mono => {
                crate::ffi::fill_mono_l0_buckets(
                    dst,
                    full_slice.as_chunks::<BASE_BUCKET_FRAMES>().0,
                );
            }
            ChannelLayout::Stereo => {
                crate::ffi::fill_stereo_l0_buckets(
                    dst,
                    full_slice.as_chunks::<{ BASE_BUCKET_FRAMES * 2 }>().0,
                );
            }
            ChannelLayout::Surround51 => {
                for (out, chunk) in dst
                    .iter_mut()
                    .zip(full_slice.as_chunks::<{ BASE_BUCKET_FRAMES * 6 }>().0)
                {
                    *out = reduce_6ch_itu_i16_256(chunk);
                }
            }
            ChannelLayout::Surround71 => {
                for (out, chunk) in dst
                    .iter_mut()
                    .zip(full_slice.as_chunks::<{ BASE_BUCKET_FRAMES * 8 }>().0)
                {
                    *out = reduce_8ch_itu_i16_256(chunk);
                }
            }
            _ => {
                for (out, chunk) in dst
                    .iter_mut()
                    .zip(full_slice.chunks_exact(BASE_BUCKET_FRAMES * ch))
                {
                    *out = reduce_downmix_generic_i16(chunk, ch, downmix);
                }
            }
        },
        DownmixMode::SingleChannel(ch_idx) => {
            if ch == 1 {
                crate::ffi::fill_mono_l0_buckets(
                    dst,
                    full_slice.as_chunks::<BASE_BUCKET_FRAMES>().0,
                );
            } else {
                let target = usize::from(ch_idx);
                for (out, chunk) in dst
                    .iter_mut()
                    .zip(full_slice.chunks_exact(BASE_BUCKET_FRAMES * ch))
                {
                    *out = reduce_single_channel_i16_256(chunk, ch, target);
                }
            }
        }
    }
}

#[inline]
fn mix_frame_equal_i16(frame: &[i16]) -> i16 {
    if frame.len() == 1 {
        frame[0]
    } else if frame.len() == 2 {
        #[allow(clippy::cast_possible_truncation)]
        {
            ((i32::from(frame[0]) + i32::from(frame[1])) >> 1) as i16
        }
    } else {
        let sum: i32 = frame.iter().map(|&s| i32::from(s)).sum();
        let len = i32::try_from(frame.len()).unwrap_or(1);
        #[allow(clippy::cast_possible_truncation)]
        {
            (sum / len) as i16
        }
    }
}

#[inline]
fn mix_frame_i16(frame: &[i16], downmix: DownmixMode) -> i16 {
    match downmix {
        DownmixMode::Equal => mix_frame_equal_i16(frame),
        DownmixMode::SingleChannel(ch_idx) => frame[usize::from(ch_idx)],
        DownmixMode::ItuRBs775(layout) => match layout.itu_mono_weights_q15() {
            Some(weights) if weights.len() == frame.len() => {
                let mut acc = 0i32;
                for (&s, &w) in frame.iter().zip(weights) {
                    acc += i32::from(s) * w;
                }
                #[allow(clippy::cast_possible_truncation)]
                {
                    (acc >> 15) as i16
                }
            }
            _ => mix_frame_equal_i16(frame),
        },
    }
}

fn fill_multichannel_l0_buckets(
    channels: &mut [WaveformPyramid],
    base_slice: &[i16],
    ch: usize,
    base_idx_start: usize,
) {
    match ch {
        2 => {
            let mut p0 = [0i16; BASE_BUCKET_FRAMES];
            let mut p1 = [0i16; BASE_BUCKET_FRAMES];
            for (b_off, chunk) in base_slice
                .as_chunks::<{ BASE_BUCKET_FRAMES * 2 }>()
                .0
                .iter()
                .enumerate()
            {
                for (i, frame) in chunk.as_chunks::<2>().0.iter().enumerate() {
                    p0[i] = frame[0];
                    p1[i] = frame[1];
                }
                channels[0].levels[0].set(base_idx_start + b_off, reduce_mono_i16_256(&p0));
                channels[1].levels[0].set(base_idx_start + b_off, reduce_mono_i16_256(&p1));
            }
        }
        6 => {
            let mut planes = [[0i16; BASE_BUCKET_FRAMES]; 6];
            for (b_off, chunk) in base_slice
                .as_chunks::<{ BASE_BUCKET_FRAMES * 6 }>()
                .0
                .iter()
                .enumerate()
            {
                for (i, frame) in chunk.as_chunks::<6>().0.iter().enumerate() {
                    for c in 0..6 {
                        planes[c][i] = frame[c];
                    }
                }
                for (c, plane) in planes.iter().enumerate() {
                    channels[c].levels[0].set(base_idx_start + b_off, reduce_mono_i16_256(plane));
                }
            }
        }
        8 => {
            let mut planes = [[0i16; BASE_BUCKET_FRAMES]; 8];
            for (b_off, chunk) in base_slice
                .as_chunks::<{ BASE_BUCKET_FRAMES * 8 }>()
                .0
                .iter()
                .enumerate()
            {
                for (i, frame) in chunk.as_chunks::<8>().0.iter().enumerate() {
                    for c in 0..8 {
                        planes[c][i] = frame[c];
                    }
                }
                for (c, plane) in planes.iter().enumerate() {
                    channels[c].levels[0].set(base_idx_start + b_off, reduce_mono_i16_256(plane));
                }
            }
        }
        _ => {
            let mut mins = vec![i16::MAX; ch];
            let mut maxs = vec![i16::MIN; ch];
            let mut sums = vec![0u64; ch];
            for (b_off, chunk) in base_slice.chunks_exact(BASE_BUCKET_FRAMES * ch).enumerate() {
                mins.fill(i16::MAX);
                maxs.fill(i16::MIN);
                sums.fill(0);
                for frame in chunk.chunks_exact(ch) {
                    for c in 0..ch {
                        let s = frame[c];
                        mins[c] = mins[c].min(s);
                        maxs[c] = maxs[c].max(s);
                        let v = i64::from(s);
                        sums[c] += (v * v).cast_unsigned();
                    }
                }
                for c in 0..ch {
                    channels[c].levels[0].set(
                        base_idx_start + b_off,
                        PeakBucket {
                            min: mins[c],
                            max: maxs[c],
                            rms: integer_sqrt_u64(sums[c] >> 8),
                        },
                    );
                }
            }
        }
    }
}

/// Exact SIMD 256-frame mono reduction (bit-identical to `reduce_generic_i16`).
#[inline]
fn reduce_mono_i16_256(chunk: &[i16; BASE_BUCKET_FRAMES]) -> PeakBucket {
    let (min, max, sum_sq) = crate::ffi::reduce_mono_i16_256(chunk);
    PeakBucket {
        min,
        max,
        rms: integer_sqrt_u64(sum_sq >> 8),
    }
}

/// Exact SIMD 256-frame stereo reduction (512 interleaved `i16` samples,
/// bit-identical to `reduce_generic_i16`).
#[cfg(test)]
#[inline]
fn reduce_stereo_i16_256(chunk: &[i16; BASE_BUCKET_FRAMES * 2]) -> PeakBucket {
    let (min, max, sum_sq) = crate::ffi::reduce_stereo_i16_256(chunk);
    PeakBucket {
        min,
        max,
        rms: integer_sqrt_u64(sum_sq >> 8),
    }
}

/// Exact SIMD 256-frame 5.1 equal-average reduction (1,536 interleaved `i16` samples,
/// bit-identical to `reduce_generic_i16`).
#[cfg(test)]
#[inline]
fn reduce_6ch_i16_256(chunk: &[i16; BASE_BUCKET_FRAMES * 6]) -> PeakBucket {
    let (min, max, sum_sq) = crate::ffi::reduce_6ch_i16_256(chunk);
    PeakBucket {
        min,
        max,
        rms: integer_sqrt_u64(sum_sq >> 8),
    }
}

/// Exact auto-vectorizable 256-frame 5.1 ITU-R BS.775 / `FFmpeg` `swr` mono reduction
/// (FL=6786, FR=6786, FC=9598, LFE=0, BL=4799, BR=4799 in Q15).
#[inline]
fn reduce_6ch_itu_i16_256(chunk: &[i16; BASE_BUCKET_FRAMES * 6]) -> PeakBucket {
    let mut mono = [0i16; BASE_BUCKET_FRAMES];
    for (dst, frame) in mono.iter_mut().zip(chunk.as_chunks::<6>().0) {
        let acc = (i32::from(frame[0]) + i32::from(frame[1])) * 6_786
            + i32::from(frame[2]) * 9_598
            + (i32::from(frame[4]) + i32::from(frame[5])) * 4_799;
        #[allow(clippy::cast_possible_truncation)]
        {
            *dst = (acc >> 15) as i16;
        }
    }
    reduce_mono_i16_256(&mono)
}

/// Exact auto-vectorizable 256-frame 7.1 ITU-R BS.775 / `FFmpeg` `swr` mono reduction
/// (FL/FR=5249, FC=7424, LFE=0, BL/BR=3712, SL/SR=3711 in Q15).
#[inline]
fn reduce_8ch_itu_i16_256(chunk: &[i16; BASE_BUCKET_FRAMES * 8]) -> PeakBucket {
    let mut mono = [0i16; BASE_BUCKET_FRAMES];
    for (dst, frame) in mono.iter_mut().zip(chunk.as_chunks::<8>().0) {
        let acc = (i32::from(frame[0]) + i32::from(frame[1])) * 5_249
            + i32::from(frame[2]) * 7_424
            + (i32::from(frame[4]) + i32::from(frame[5])) * 3_712
            + (i32::from(frame[6]) + i32::from(frame[7])) * 3_711;
        #[allow(clippy::cast_possible_truncation)]
        {
            *dst = (acc >> 15) as i16;
        }
    }
    reduce_mono_i16_256(&mono)
}

/// Exact auto-vectorizable 256-frame single-channel extraction.
#[inline]
fn reduce_single_channel_i16_256(chunk: &[i16], channels: usize, target: usize) -> PeakBucket {
    let mut mono = [0i16; BASE_BUCKET_FRAMES];
    for (dst, frame) in mono.iter_mut().zip(chunk.chunks_exact(channels)) {
        *dst = frame[target];
    }
    reduce_mono_i16_256(&mono)
}

#[inline]
fn reduce_generic_i16(chunk: &[i16], channels: usize) -> PeakBucket {
    reduce_downmix_generic_i16(chunk, channels, DownmixMode::Equal)
}

#[inline]
fn reduce_downmix_generic_i16(chunk: &[i16], channels: usize, downmix: DownmixMode) -> PeakBucket {
    let mut min_v = i16::MAX;
    let mut max_v = i16::MIN;
    let mut sum_sq = 0u64;
    for frame in chunk.chunks_exact(channels) {
        let m = mix_frame_i16(frame, downmix);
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
fn reduce_partial_i16(slice: &[i16], channels: usize, downmix: DownmixMode) -> PeakBucket {
    let mut min_v = i16::MAX;
    let mut max_v = i16::MIN;
    let mut sum_sq = 0u64;
    let mut count = 0u64;
    for frame in slice.chunks_exact(channels) {
        let m = mix_frame_i16(frame, downmix);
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
pub(crate) fn integer_sqrt_u64(v: u64) -> u16 {
    (v as f64).sqrt().min(f64::from(u16::MAX)) as u16
}

#[inline]
fn f32_pcm_to_i16(src: &[f32], dst: &mut [i16]) {
    for (out, &s) in dst.iter_mut().zip(src.iter()) {
        #[allow(clippy::cast_possible_truncation)]
        let scaled = (s.clamp(-1.0, 1.0) * 32_767.0).round() as i16;
        *out = scaled;
    }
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
    fn write_quarter_block_i16_out_of_order_matches_sequential_push() {
        let total = PYRAMID_BLOCK_FRAMES + QUARTER_BLOCK_FRAMES * 2 + 700;
        let mut pcm = Vec::with_capacity(total * 2);
        for i in 0..total {
            #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
            let s = (((i.wrapping_mul(1_664_525)) >> 17) as i16) / 3;
            pcm.push(s);
            pcm.push(s.saturating_neg());
        }

        let mut seq = WaveformPyramid::new(48_000, 2).expect("seq");
        seq.push_interleaved_i16(&pcm);
        seq.finish();

        let num_quarters = total.div_ceil(QUARTER_BLOCK_FRAMES);
        let mut qpyr = WaveformPyramid::new(48_000, 2).expect("quarter");
        qpyr.resize_for_frames(total as u64);
        for q in (0..num_quarters).rev() {
            let s = q * QUARTER_BLOCK_FRAMES * 2;
            let e = ((q + 1) * QUARTER_BLOCK_FRAMES * 2).min(pcm.len());
            qpyr.write_quarter_block_i16(q, &pcm[s..e]);
        }
        qpyr.finish();

        assert_eq!(qpyr.total_frames(), seq.total_frames());
        let mut cols_seq = Vec::new();
        let mut cols_q = Vec::new();
        for (start, end, px) in [
            (0, total as u64, 512),
            (0, total as u64, 8),
            (QUARTER_BLOCK_FRAMES as u64, total as u64, 128),
        ] {
            seq.query_columns(start, end, px, &mut cols_seq);
            qpyr.query_columns(start, end, px, &mut cols_q);
            assert_eq!(cols_q, cols_seq);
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
            assert_eq!(
                reduce_6ch_itu_i16_256(case),
                reduce_downmix_generic_i16(
                    case,
                    6,
                    DownmixMode::ItuRBs775(ChannelLayout::Surround51)
                )
            );
        }

        // 7.1 (8-channel) ITU-R BS.775: random, all i16::MIN, all i16::MAX.
        let ch8_cases: [[i16; BASE_BUCKET_FRAMES * 8]; 3] = [
            std::array::from_fn(|_| next_i16()),
            [i16::MIN; BASE_BUCKET_FRAMES * 8],
            [i16::MAX; BASE_BUCKET_FRAMES * 8],
        ];
        for case in &ch8_cases {
            assert_eq!(
                reduce_8ch_itu_i16_256(case),
                reduce_downmix_generic_i16(
                    case,
                    8,
                    DownmixMode::ItuRBs775(ChannelLayout::Surround71)
                )
            );
        }

        // Also verify parallel rayon push matches chunked serial push for 1, 2, 6, 8 channels.
        for ch in [1u16, 2, 6, 8] {
            let ch_us = usize::from(ch);
            let frames = BASE_BUCKET_FRAMES * 1_200 + 73;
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
    fn itu_downmix_weights_sum_to_q15_and_prioritize_center_while_excluding_lfe() {
        for layout in [
            ChannelLayout::Mono,
            ChannelLayout::Stereo,
            ChannelLayout::Surround21,
            ChannelLayout::Surround30,
            ChannelLayout::Quad,
            ChannelLayout::Surround50,
            ChannelLayout::Surround51,
            ChannelLayout::Surround71,
        ] {
            let w = layout.itu_mono_weights_q15().expect("weights");
            assert_eq!(w.len(), usize::from(layout.channels()));
            assert_eq!(w.iter().sum::<i32>(), 32_768, "layout={layout:?}");
        }

        // 5.1 with LFE-only signal produces silence under ITU-R BS.775 downmix.
        let mut lfe_only = vec![0i16; BASE_BUCKET_FRAMES * 6];
        for frame in lfe_only.as_chunks_mut::<6>().0 {
            frame[3] = 28_000;
        }
        let mut itu = WaveformPyramid::with_downmix(
            48_000,
            6,
            DownmixMode::ItuRBs775(ChannelLayout::Surround51),
        )
        .expect("itu");
        itu.push_interleaved_i16(&lfe_only);
        itu.finish();
        let mut cols = Vec::new();
        itu.query_columns(0, BASE_BUCKET_FRAMES as u64, 1, &mut cols);
        assert_eq!(cols[0], PeakBucket::default());

        // 5.1 with Center-only dialogue produces stronger peaks under ITU (~0.293) than Equal (1/6 ~= 0.167).
        let mut center_only = vec![0i16; BASE_BUCKET_FRAMES * 6];
        for frame in center_only.as_chunks_mut::<6>().0 {
            frame[2] = 24_000;
        }
        let mut itu_c = WaveformPyramid::with_downmix(
            48_000,
            6,
            DownmixMode::ItuRBs775(ChannelLayout::Surround51),
        )
        .expect("itu_c");
        itu_c.push_interleaved_i16(&center_only);
        itu_c.finish();
        let mut eq_c = WaveformPyramid::new(48_000, 6).expect("eq_c");
        eq_c.push_interleaved_i16(&center_only);
        eq_c.finish();

        let mut cols_itu = Vec::new();
        let mut cols_eq = Vec::new();
        itu_c.query_columns(0, BASE_BUCKET_FRAMES as u64, 1, &mut cols_itu);
        eq_c.query_columns(0, BASE_BUCKET_FRAMES as u64, 1, &mut cols_eq);
        assert!(
            cols_itu[0].max > cols_eq[0].max * 3 / 2,
            "expected ITU center peak ({}) > 1.5x Equal ({})",
            cols_itu[0].max,
            cols_eq[0].max
        );

        // Validation errors on mismatched layout or out-of-range SingleChannel.
        assert!(
            WaveformPyramid::with_downmix(
                48_000,
                2,
                DownmixMode::ItuRBs775(ChannelLayout::Surround51),
            )
            .is_err()
        );
        assert!(WaveformPyramid::with_downmix(48_000, 2, DownmixMode::SingleChannel(2)).is_err());
    }

    #[test]
    fn multichannel_pyramid_extracts_independent_per_channel_peaks() {
        let frames = BASE_BUCKET_FRAMES * 2 + 50;
        let mut pcm = Vec::with_capacity(frames * 6);
        for _ in 0..frames {
            pcm.extend_from_slice(&[1_000, -2_000, 15_000, 3_000, 4_000, -5_000]);
        }
        let mut multi = MultiChannelWaveformPyramid::new(48_000, 6).expect("multi");
        multi.reserve_frames(frames as u64);
        multi.push_interleaved_i16(&pcm);
        multi.finish();

        assert_eq!(multi.channels(), 6);
        assert_eq!(multi.total_frames(), frames as u64);
        let mut cols = Vec::new();
        assert!(multi.query_channel_columns(2, 0, frames as u64, 4, &mut cols));
        assert!(cols.iter().all(|b| b.max == 15_000 && b.rms == 15_000));
        assert!(multi.query_channel_columns(5, 0, frames as u64, 4, &mut cols));
        assert!(cols.iter().all(|b| b.min == -5_000 && b.rms == 5_000));
        assert!(!multi.query_channel_columns(6, 0, frames as u64, 4, &mut cols));
        assert_eq!(cols.len(), 0);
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

    #[test]
    fn write_quarter_block_out_of_order_with_overestimated_resize_matches_incremental_l4() {
        let total = 65_000usize; // Quarter 0..2 full (16_384 each), Quarter 3 partial (15_848).
        let mut pcm = Vec::with_capacity(total);
        for i in 0..total {
            #[allow(clippy::cast_possible_truncation)]
            let s = (((i as f64) * 0.031).sin() * 22_000.0) as i16;
            pcm.push(s);
        }

        let mut inc = WaveformPyramid::new(48_000, 1).expect("inc");
        inc.push_interleaved_i16(&pcm);
        inc.finish();

        let mut ooo = WaveformPyramid::new(48_000, 1).expect("ooo");
        ooo.resize_for_frames(100_000);
        // Write partial quarter 3 first, then 1, 2, and 0 last (child_start == 0!).
        ooo.write_quarter_block_i16(3, &pcm[3 * QUARTER_BLOCK_FRAMES..total]);
        ooo.write_quarter_block_i16(1, &pcm[QUARTER_BLOCK_FRAMES..2 * QUARTER_BLOCK_FRAMES]);
        ooo.write_quarter_block_i16(2, &pcm[2 * QUARTER_BLOCK_FRAMES..3 * QUARTER_BLOCK_FRAMES]);
        ooo.write_quarter_block_i16(0, &pcm[..QUARTER_BLOCK_FRAMES]);

        assert_eq!(ooo.total_frames(), total as u64);
        assert_eq!(ooo.levels[4].get(0), inc.levels[4].get(0));

        let mut q_inc = Vec::new();
        let mut q_ooo = Vec::new();
        inc.query_columns(0, total as u64, 1, &mut q_inc);
        ooo.query_columns(0, total as u64, 1, &mut q_ooo);
        assert_eq!(q_ooo, q_inc);
    }

    #[test]
    fn multichannel_single_pass_i16_is_bit_identical_to_per_channel_pyramids() {
        for ch in [1u16, 2, 4, 6, 8, 12] {
            let total = 2_600usize;
            let mut pcm = Vec::with_capacity(total * usize::from(ch));
            for f in 0..total {
                for c in 0..usize::from(ch) {
                    #[allow(clippy::cast_possible_truncation)]
                    let v = (((f as f64) * 0.019 + (c as f64) * 0.7).sin() * 28_000.0) as i16;
                    pcm.push(v);
                }
            }

            let mut multi = MultiChannelWaveformPyramid::new(48_000, ch).expect("multi");
            // Push across unaligned splits to test partial carry, full 256-frame SIMD, and tail!
            multi.push_interleaved_i16(&pcm[..100 * usize::from(ch)]);
            multi.push_interleaved_i16(&pcm[100 * usize::from(ch)..]);
            multi.finish();

            let mut ref_pyrs = Vec::new();
            for c in 0..ch {
                let mut p =
                    WaveformPyramid::with_downmix(48_000, ch, DownmixMode::SingleChannel(c))
                        .expect("single");
                p.push_interleaved_i16(&pcm[..100 * usize::from(ch)]);
                p.push_interleaved_i16(&pcm[100 * usize::from(ch)..]);
                p.finish();
                ref_pyrs.push(p);
            }

            for (c, ref_pyr) in ref_pyrs.iter().enumerate() {
                let got = multi.channel(c).expect("channel");
                assert_eq!(got.total_frames(), ref_pyr.total_frames());
                assert_eq!(got.levels, ref_pyr.levels, "mip mismatch ch={ch} idx={c}");
            }
        }
    }

    #[test]
    fn high_sample_rates_352800_and_384000_supported_by_waveform_pyramids() {
        for sr in [352_800u32, 384_000] {
            let mut single = WaveformPyramid::new(sr, 2).expect("384k single");
            let mut multi = MultiChannelWaveformPyramid::new(sr, 6).expect("384k multi");
            single.push_interleaved_i16(&vec![10_000i16; 512 * 2]);
            single.finish();
            multi.push_interleaved_f32(&vec![0.25f32; 512 * 6]);
            multi.finish();
            assert_eq!(single.total_frames(), 512);
            assert_eq!(multi.total_frames(), 512);
        }
        assert!(matches!(
            WaveformPyramid::new(384_001, 2),
            Err(AudioPeaksError::InvalidSampleRate(384_001))
        ));
    }

    #[test]
    fn multichannel_single_pass_f32_is_bit_identical_to_per_channel_f32() {
        for ch in [1u16, 2, 6, 8, 12] {
            let total = 2_600usize;
            let mut pcm = Vec::with_capacity(total * usize::from(ch));
            for f in 0..total {
                for c in 0..usize::from(ch) {
                    let v = (((f as f32) * 0.019 + (c as f32) * 0.7).sin() * 0.95).clamp(-1.0, 1.0);
                    pcm.push(v);
                }
            }

            let mut multi = MultiChannelWaveformPyramid::new(48_000, ch).expect("multi f32");
            multi.push_interleaved_f32(&pcm[..100 * usize::from(ch)]);
            multi.push_interleaved_f32(&pcm[100 * usize::from(ch)..]);
            multi.finish();

            let mut i16_pcm = vec![0i16; pcm.len()];
            f32_pcm_to_i16(&pcm, &mut i16_pcm);
            let mut multi_i16 = MultiChannelWaveformPyramid::new(48_000, ch).expect("multi i16");
            multi_i16.push_interleaved_i16(&i16_pcm);
            multi_i16.finish();

            for c in 0..usize::from(ch) {
                let mut ref_p = WaveformPyramid::with_downmix(
                    48_000,
                    ch,
                    DownmixMode::SingleChannel(u16::try_from(c).expect("ch")),
                )
                .expect("ref");
                ref_p.push_interleaved_f32(&pcm[..100 * usize::from(ch)]);
                ref_p.push_interleaved_f32(&pcm[100 * usize::from(ch)..]);
                ref_p.finish();

                let got = multi.channel(c).expect("channel");
                assert_eq!(got.total_frames(), ref_p.total_frames());
                assert_eq!(got.levels, ref_p.levels, "f32 mip mismatch ch={ch} idx={c}");
                assert_eq!(
                    got.levels,
                    multi_i16.channel(c).expect("i16 ch").levels,
                    "f32 vs i16 mismatch ch={ch} idx={c}"
                );
            }
        }
    }

    #[test]
    fn sparse_eof_write_allocates_only_dirty_pages_and_snapshots_cow() {
        let mut pyr = WaveformPyramid::new(192_000, 8).expect("pyr");
        // Write first quarter-block, then jump directly to a sparse EOF block (~2.5h @ 192 kHz).
        let q_pcm = vec![4_000i16; QUARTER_BLOCK_FRAMES * 8];
        pyr.write_quarter_block_i16(0, &q_pcm);
        let eof_quarter = 105_468usize;
        let eof_pcm = vec![9_000i16; QUARTER_BLOCK_FRAMES * 8];
        pyr.write_quarter_block_i16(eof_quarter, &eof_pcm);

        // Must NOT allocate ~54 MB of dense zeroed mip buckets for untouched middle frames.
        assert!(
            pyr.heap_bytes() < 512 * 1024,
            "sparse EOF write bloated pyramid to {} bytes",
            pyr.heap_bytes()
        );

        let snap = pyr.clone();
        // Verify clean pages share underlying Arc pointers (`strong_count == 2`).
        let page0 = pyr.levels[0].pages[0].as_ref().expect("page 0");
        assert_eq!(Arc::strong_count(page0), 2);
        let snap_page0 = snap.levels[0].pages[0].as_ref().expect("snap page 0");
        assert!(Arc::ptr_eq(page0, snap_page0));

        // Modify a dirty page near EOF after snapshot: page 0 remains shared, snapshot stays intact.
        let mut eof_next = vec![-12_000i16; QUARTER_BLOCK_FRAMES * 8];
        eof_next[0] = -20_000;
        pyr.write_quarter_block_i16(eof_quarter - 1, &eof_next);
        assert!(Arc::ptr_eq(
            pyr.levels[0].pages[0].as_ref().expect("page 0"),
            snap.levels[0].pages[0].as_ref().expect("snap page 0")
        ));

        let q_start = (eof_quarter - 1) as u64 * QUARTER_BLOCK_FRAMES as u64;
        let mut old_cols = Vec::new();
        snap.query_columns(
            q_start,
            q_start + QUARTER_BLOCK_FRAMES as u64,
            1,
            &mut old_cols,
        );
        assert_eq!(old_cols[0], PeakBucket::default());

        let mut new_cols = Vec::new();
        pyr.query_columns(
            q_start,
            q_start + QUARTER_BLOCK_FRAMES as u64,
            1,
            &mut new_cols,
        );
        assert_ne!(new_cols[0], PeakBucket::default());
    }

    #[test]
    fn b28_pyramid_revision_tracks_actual_page_mutations() {
        let mut pyr = WaveformPyramid::new(48_000, 2).expect("pyr");
        assert_eq!(pyr.revision(), 0);
        // Empty writes and no-op finish do not bump revision.
        pyr.push_interleaved_i16(&[]);
        pyr.write_quarter_block_i16(0, &[]);
        pyr.finish();
        assert_eq!(pyr.revision(), 0);

        let block = vec![4_000i16; QUARTER_BLOCK_FRAMES * 2];
        pyr.write_quarter_block_i16(0, &block);
        let r1 = pyr.revision();
        assert!(r1 > 0);

        // Snapshot clone preserves exact revision; no-op push keeps revision equal.
        let snap = pyr.clone();
        assert_eq!(snap.revision(), r1);
        pyr.push_interleaved_i16(&[]);
        assert_eq!(pyr.revision(), r1);

        pyr.write_quarter_block_i16(1, &block);
        assert!(pyr.revision() > r1);
    }

    #[test]
    fn opus38_resize_for_frames_writes_from_total_frames_cursor_without_leading_zeros() {
        let frames = 256_000usize;
        let pcm: Vec<i16> = (0..frames)
            .map(|i| if (i / 128) % 2 == 0 { 12_000 } else { -12_000 })
            .collect();

        let mut expected = WaveformPyramid::new(48_000, 1).expect("expected");
        expected.push_interleaved_i16(&pcm);
        expected.finish();

        let mut resized = WaveformPyramid::new(48_000, 1).expect("resized");
        resized.resize_for_frames(frames as u64);
        assert_eq!(resized.levels[0].len(), 1_000);
        // Push incrementally across misaligned partial bucket boundaries to cover all write cursors.
        resized.push_interleaved_i16(&pcm[..100]);
        resized.push_interleaved_i16(&pcm[100..64_000]);
        resized.push_interleaved_i16(&pcm[64_000..]);
        resized.finish();

        assert_eq!(resized.levels[0].len(), 1_000);
        assert_ne!(resized.levels[0].get(0), PeakBucket::default());
        assert_eq!(resized.levels, expected.levels);

        // Also cover MultiChannelWaveformPyramid::resize_for_frames + push_interleaved_i16.
        let mut stereo_pcm = Vec::with_capacity(2048 * 2);
        for i in 0..2048 {
            stereo_pcm.push(if i % 2 == 0 { 9_000 } else { -9_000 });
            stereo_pcm.push(if i % 2 == 0 { -6_000 } else { 6_000 });
        }
        let mut multi_exp = MultiChannelWaveformPyramid::new(48_000, 2).expect("multi exp");
        multi_exp.push_interleaved_i16(&stereo_pcm);
        multi_exp.finish();

        let mut multi_res = MultiChannelWaveformPyramid::new(48_000, 2).expect("multi res");
        multi_res.resize_for_frames(2048);
        multi_res.push_interleaved_i16(&stereo_pcm[..200]);
        multi_res.push_interleaved_i16(&stereo_pcm[200..]);
        multi_res.finish();

        for ch_idx in 0..2 {
            assert_eq!(
                multi_res.channel(ch_idx).unwrap().levels,
                multi_exp.channel(ch_idx).unwrap().levels
            );
        }
    }
}
