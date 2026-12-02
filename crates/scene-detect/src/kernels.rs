//! Low-level pixel processing kernels for `scene-detect`:
//! - 4-bank L1-resident 64-bin histogram (1 KiB) for compact/quarter-res working planes
//! - 1-bank 2-pixel 64×64 `u32` pair-histogram (16 KiB + 6 KiB tiles = 22 KiB working set,
//!   fitting comfortably in 32 KiB L1d with zero intermediate flushes) for medium/large planes
//! - Explicit SSE2 / SSSE3 / SSE4.1 / AVX2 SIMD kernels via `crate::simd` for SAD, 4×4 box-filter
//!   downscaling (`u8` and `u16`), and `SCXvid` 8×8 macroblock metrics

use crate::simd::{
    block_intra_limit_8x8, block_sad_8x8, detect_simd_level, downscale_4x4_row_u8,
    downscale_4x4_row_u16, row_sad_u8,
};

pub(crate) const HIST_BINS: usize = 64;
const PAIR_BINS: usize = HIST_BINS * HIST_BINS;

/// Output plane & optional reference/histogram targets for a single frame ingestion pass.
pub(crate) struct PlaneTargets<'a> {
    pub(crate) dst: &'a mut [u8],
    pub(crate) prev: Option<&'a [u8]>,
    pub(crate) anchor: Option<&'a [u8]>,
    pub(crate) hist: Option<&'a mut [u32; HIST_BINS]>,
}

/// 4-bank L1-resident 64-bin histogram accumulator (1 KiB total) with 64-bit word loads.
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
        dst[i] = (h0[i] + h1[i]) + (h2[i] + h3[i]);
    }
}

/// 1-bank 2-pixel 64×64 `u32` pair-histogram accumulator (16 KiB total, fits in 32 KiB L1d).
///
/// Packs each adjacent pixel pair `(b0, b1)` into a 12-bit index `(b1 << 6) | b0` after a
/// single `>> 2` pre-shift on the `u64` word, halving histogram RMW traffic vs 1-pixel updates
/// while keeping the entire table inside 16 KiB (half of a 32 KiB L1d cache).
#[inline]
fn accum_pair_hist_1bank(row: &[u8], pairs: &mut [u32; PAIR_BINS], tail: &mut [u32; HIST_BINS]) {
    let (chunks8, rem8) = row.as_chunks::<8>();
    for c in chunks8 {
        let mut w = u64::from_le_bytes(*c) >> 2;
        #[allow(clippy::cast_possible_truncation)]
        {
            let i0 = ((w & 0x3F) | ((w >> 2) & 0xFC0)) as usize;
            w >>= 16;
            let i1 = ((w & 0x3F) | ((w >> 2) & 0xFC0)) as usize;
            w >>= 16;
            let i2 = ((w & 0x3F) | ((w >> 2) & 0xFC0)) as usize;
            w >>= 16;
            let i3 = ((w & 0x3F) | ((w >> 2) & 0xFC0)) as usize;
            pairs[i0] += 1;
            pairs[i1] += 1;
            pairs[i2] += 1;
            pairs[i3] += 1;
        }
    }
    let (chunks2, rem1) = rem8.as_chunks::<2>();
    for c in chunks2 {
        let idx = (usize::from(c[1] >> 2) << 6) | usize::from(c[0] >> 2);
        pairs[idx] += 1;
    }
    for &px in rem1 {
        tail[usize::from(px >> 2)] += 1;
    }
}

/// Folds the 64×64 `u32` pair-histogram plus any odd tail counts into the exact 64-bin histogram.
#[inline]
fn fold_pair_hist_1bank(
    dst: &mut [u32; HIST_BINS],
    pairs: &[u32; PAIR_BINS],
    tail: &[u32; HIST_BINS],
) {
    *dst = *tail;
    for b1 in 0..HIST_BINS {
        let mut row_sum = 0u32;
        let base = b1 * HIST_BINS;
        let r = &pairs[base..base + HIST_BINS];
        for b0 in 0..HIST_BINS {
            let cnt = r[b0];
            row_sum += cnt;
            dst[b0] += cnt;
        }
        dst[b1] += row_sum;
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

/// Decoupled SIMD 4×4 box-filter downscale + L1-hot 4-bank histogram + fused L1-hot SIMD SAD
/// against `prev` and optional `anchor`.
pub(crate) fn downscale_4x4_u8<const NEED_HIST: bool>(
    src: &[u8],
    src_w: usize,
    src_h: usize,
    stride: usize,
    targets: PlaneTargets<'_>,
) -> (f32, f32) {
    let level = detect_simd_level();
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

        downscale_4x4_row_u8(r0, r1, r2, r3, &mut out_row[..full_w], level);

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
            sad_sum += row_sad_u8(out_row, &prev_buf[dy * dst_w..(dy + 1) * dst_w], level);
        }
        if let Some(anchor_buf) = targets.anchor {
            anchor_sum += row_sad_u8(out_row, &anchor_buf[dy * dst_w..(dy + 1) * dst_w], level);
        }
    }

    if rem_h > 0 {
        let out_row = &mut targets.dst[full_h * dst_w..(full_h + 1) * dst_w];
        downscale_rem_row_u8(src, src_w, stride, full_h * 4, rem_h, out_row);
        if NEED_HIST {
            accum_hist_row(out_row, &mut h0, &mut h1, &mut h2, &mut h3);
        }
        if let Some(prev_buf) = targets.prev {
            sad_sum += row_sad_u8(
                out_row,
                &prev_buf[full_h * dst_w..(full_h + 1) * dst_w],
                level,
            );
        }
        if let Some(anchor_buf) = targets.anchor {
            anchor_sum += row_sad_u8(
                out_row,
                &anchor_buf[full_h * dst_w..(full_h + 1) * dst_w],
                level,
            );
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

/// Medium/large tight-copy path using a single 16 KiB 64×64 `u32` pair-histogram plus 2 KiB
/// tiles (22 KiB total L1d working set, fitting comfortably in 32 KiB L1d with zero flushes).
fn copy_tight_u8_pair_hist(src_all: &[u8], targets: PlaneTargets<'_>) -> (f32, f32) {
    const TILE: usize = 2048;

    let level = detect_simd_level();
    let total = src_all.len();
    let mut pairs = [0u32; PAIR_BINS];
    let mut tail = [0u32; HIST_BINS];
    let mut sad_sum = 0u64;
    let mut anchor_sum = 0u64;

    match (targets.prev, targets.anchor) {
        (Some(prev_buf), Some(anchor_buf)) => {
            let mut off = 0usize;
            while off < total {
                let end = (off + TILE).min(total);
                let row = &src_all[off..end];
                targets.dst[off..end].copy_from_slice(row);
                accum_pair_hist_1bank(row, &mut pairs, &mut tail);
                sad_sum += row_sad_u8(row, &prev_buf[off..end], level);
                anchor_sum += row_sad_u8(row, &anchor_buf[off..end], level);
                off = end;
            }
        }
        (Some(prev_buf), None) => {
            let mut off = 0usize;
            while off < total {
                let end = (off + TILE).min(total);
                let row = &src_all[off..end];
                targets.dst[off..end].copy_from_slice(row);
                accum_pair_hist_1bank(row, &mut pairs, &mut tail);
                sad_sum += row_sad_u8(row, &prev_buf[off..end], level);
                off = end;
            }
        }
        (None, Some(anchor_buf)) => {
            let mut off = 0usize;
            while off < total {
                let end = (off + TILE).min(total);
                let row = &src_all[off..end];
                targets.dst[off..end].copy_from_slice(row);
                accum_pair_hist_1bank(row, &mut pairs, &mut tail);
                anchor_sum += row_sad_u8(row, &anchor_buf[off..end], level);
                off = end;
            }
        }
        (None, None) => {
            let mut off = 0usize;
            while off < total {
                let end = (off + TILE).min(total);
                let row = &src_all[off..end];
                targets.dst[off..end].copy_from_slice(row);
                accum_pair_hist_1bank(row, &mut pairs, &mut tail);
                off = end;
            }
        }
    }

    if let Some(hist_out) = targets.hist {
        fold_pair_hist_1bank(hist_out, &pairs, &tail);
    }

    let sad_norm = if targets.prev.is_some() {
        normalize_sad_sum(sad_sum, total)
    } else {
        0.0
    };
    let anchor_norm = if targets.anchor.is_some() {
        normalize_sad_sum(anchor_sum, total)
    } else {
        0.0
    };
    (sad_norm, anchor_norm)
}

/// Fused tight-copy + L1-hot histogram + hoisted tile-level SIMD SAD against `prev` and optional
/// `anchor`.
pub(crate) fn copy_tight_u8<const NEED_HIST: bool>(
    src: &[u8],
    width: usize,
    height: usize,
    stride: usize,
    targets: PlaneTargets<'_>,
) -> (f32, f32) {
    if NEED_HIST && width == stride && width * height >= 65_536 {
        return copy_tight_u8_pair_hist(&src[..width * height], targets);
    }

    let level = detect_simd_level();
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
        match (targets.prev, targets.anchor) {
            (Some(prev_buf), Some(anchor_buf)) => {
                let mut off = 0usize;
                while off < total {
                    let end = (off + TILE).min(total);
                    let row = &src_all[off..end];
                    targets.dst[off..end].copy_from_slice(row);
                    if NEED_HIST {
                        accum_hist_row(row, &mut h0, &mut h1, &mut h2, &mut h3);
                    }
                    sad_sum += row_sad_u8(row, &prev_buf[off..end], level);
                    anchor_sum += row_sad_u8(row, &anchor_buf[off..end], level);
                    off = end;
                }
            }
            (Some(prev_buf), None) => {
                let mut off = 0usize;
                while off < total {
                    let end = (off + TILE).min(total);
                    let row = &src_all[off..end];
                    targets.dst[off..end].copy_from_slice(row);
                    if NEED_HIST {
                        accum_hist_row(row, &mut h0, &mut h1, &mut h2, &mut h3);
                    }
                    sad_sum += row_sad_u8(row, &prev_buf[off..end], level);
                    off = end;
                }
            }
            (None, Some(anchor_buf)) => {
                let mut off = 0usize;
                while off < total {
                    let end = (off + TILE).min(total);
                    let row = &src_all[off..end];
                    targets.dst[off..end].copy_from_slice(row);
                    if NEED_HIST {
                        accum_hist_row(row, &mut h0, &mut h1, &mut h2, &mut h3);
                    }
                    anchor_sum += row_sad_u8(row, &anchor_buf[off..end], level);
                    off = end;
                }
            }
            (None, None) => {
                let mut off = 0usize;
                while off < total {
                    let end = (off + TILE).min(total);
                    let row = &src_all[off..end];
                    targets.dst[off..end].copy_from_slice(row);
                    if NEED_HIST {
                        accum_hist_row(row, &mut h0, &mut h1, &mut h2, &mut h3);
                    }
                    off = end;
                }
            }
        }
    } else {
        for y in 0..height {
            let row = &src[y * stride..y * stride + width];
            let out_row = &mut targets.dst[y * width..(y + 1) * width];
            out_row.copy_from_slice(row);
            if NEED_HIST {
                accum_hist_row(row, &mut h0, &mut h1, &mut h2, &mut h3);
            }
            if let Some(prev_buf) = targets.prev {
                sad_sum += row_sad_u8(row, &prev_buf[y * width..(y + 1) * width], level);
            }
            if let Some(anchor_buf) = targets.anchor {
                anchor_sum += row_sad_u8(row, &anchor_buf[y * width..(y + 1) * width], level);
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
/// with fused L1-hot histogram and SIMD SAD (no full-res intermediate `scratch_u8` buffer).
pub(crate) fn downscale_4x4_u16(
    src: &[u16],
    src_w: usize,
    src_h: usize,
    stride: usize,
    shift: u8,
    targets: PlaneTargets<'_>,
) -> (f32, f32) {
    let level = detect_simd_level();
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

        downscale_4x4_row_u16(r0, r1, r2, r3, shift, &mut out_row[..full_w], level);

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
            sad_sum += row_sad_u8(out_row, &prev_buf[dy * dst_w..(dy + 1) * dst_w], level);
        }
        if let Some(anchor_buf) = targets.anchor {
            anchor_sum += row_sad_u8(out_row, &anchor_buf[dy * dst_w..(dy + 1) * dst_w], level);
        }
    }

    if rem_h > 0 {
        let out_row = &mut targets.dst[full_h * dst_w..(full_h + 1) * dst_w];
        downscale_rem_row_u16(src, src_w, stride, shift, full_h * 4, rem_h, out_row);
        if need_hist {
            accum_hist_row(out_row, &mut h0, &mut h1, &mut h2, &mut h3);
        }
        if let Some(prev_buf) = targets.prev {
            sad_sum += row_sad_u8(
                out_row,
                &prev_buf[full_h * dst_w..(full_h + 1) * dst_w],
                level,
            );
        }
        if let Some(anchor_buf) = targets.anchor {
            anchor_sum += row_sad_u8(
                out_row,
                &anchor_buf[full_h * dst_w..(full_h + 1) * dst_w],
                level,
            );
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

/// Fused `u16 -> u8` downshift + L1-hot 4-bank histogram + L1-hot SIMD SAD against `prev` and
/// `anchor`.
pub(crate) fn copy_tight_u16(
    src: &[u16],
    width: usize,
    height: usize,
    stride: usize,
    shift: u8,
    targets: PlaneTargets<'_>,
) -> (f32, f32) {
    let level = detect_simd_level();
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
        if need_hist {
            accum_hist_row(out_row, &mut h0, &mut h1, &mut h2, &mut h3);
        }
        if let Some(prev_buf) = targets.prev {
            sad_sum += row_sad_u8(out_row, &prev_buf[y * width..(y + 1) * width], level);
        }
        if let Some(anchor_buf) = targets.anchor {
            anchor_sum += row_sad_u8(out_row, &anchor_buf[y * width..(y + 1) * width], level);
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

#[inline]
pub(crate) fn normalized_hist_diff(
    a: &[u32; HIST_BINS],
    b: &[u32; HIST_BINS],
    num_px: usize,
) -> f32 {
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
pub(crate) fn scxvid_intra_block_ratio(cur: &[u8], prev: &[u8], w: usize, h: usize) -> f32 {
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

            let intra_limit = block_intra_limit_8x8(&cur_blk);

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
