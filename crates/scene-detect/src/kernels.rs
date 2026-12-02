//! Low-level pixel processing kernels for `scene-detect`:
//! - 8-bank L1-resident 64-bin histogram (2 KiB) for compact/quarter-res working planes
//! - 2-bank 2-pixel 64×64 `u32` pair-histogram (32 KiB L1-resident) for large full-res planes
//!   (halves histogram RMW stores & eliminates adjacent-pair store-to-load forwarding stalls)
//! - Auto-vectorizable 32-byte chunked `u16` row SAD
//! - 4×4 box-filter downscaling (`u8` and high-bit-depth `u16`)
//! - Fused tight-copy + histogram + SAD
//! - `SCXvid` 8×8 macroblock motion-compensated SAD vs intra deviation

pub(crate) const HIST_BINS: usize = 64;
const PAIR_BINS: usize = HIST_BINS * HIST_BINS;

/// Output plane & optional reference/histogram targets for a single frame ingestion pass.
pub(crate) struct PlaneTargets<'a> {
    pub(crate) dst: &'a mut [u8],
    pub(crate) prev: Option<&'a [u8]>,
    pub(crate) anchor: Option<&'a [u8]>,
    pub(crate) hist: Option<&'a mut [u32; HIST_BINS]>,
}

/// 8-bank L1-resident 64-bin histogram accumulator (2 KiB total) with 16-byte unrolled `u64` loads.
#[inline]
fn accum_hist_row(row: &[u8], banks: &mut [[u32; HIST_BINS]; 8]) {
    let [h0, h1, h2, h3, h4, h5, h6, h7] = banks;
    let (chunks16, rem16) = row.as_chunks::<16>();
    for c in chunks16 {
        let w0 = u64::from_le_bytes([c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7]]);
        let w1 = u64::from_le_bytes([c[8], c[9], c[10], c[11], c[12], c[13], c[14], c[15]]);
        #[allow(clippy::cast_possible_truncation)]
        {
            h0[((w0 >> 2) & 0x3F) as usize] += 1;
            h1[((w0 >> 10) & 0x3F) as usize] += 1;
            h2[((w0 >> 18) & 0x3F) as usize] += 1;
            h3[((w0 >> 26) & 0x3F) as usize] += 1;
            h4[((w0 >> 34) & 0x3F) as usize] += 1;
            h5[((w0 >> 42) & 0x3F) as usize] += 1;
            h6[((w0 >> 50) & 0x3F) as usize] += 1;
            h7[(w0 >> 58) as usize] += 1;

            h0[((w1 >> 2) & 0x3F) as usize] += 1;
            h1[((w1 >> 10) & 0x3F) as usize] += 1;
            h2[((w1 >> 18) & 0x3F) as usize] += 1;
            h3[((w1 >> 26) & 0x3F) as usize] += 1;
            h4[((w1 >> 34) & 0x3F) as usize] += 1;
            h5[((w1 >> 42) & 0x3F) as usize] += 1;
            h6[((w1 >> 50) & 0x3F) as usize] += 1;
            h7[(w1 >> 58) as usize] += 1;
        }
    }
    let (chunks8, rem) = rem16.as_chunks::<8>();
    for c in chunks8 {
        let w = u64::from_le_bytes(*c);
        #[allow(clippy::cast_possible_truncation)]
        {
            h0[((w >> 2) & 0x3F) as usize] += 1;
            h1[((w >> 10) & 0x3F) as usize] += 1;
            h2[((w >> 18) & 0x3F) as usize] += 1;
            h3[((w >> 26) & 0x3F) as usize] += 1;
            h4[((w >> 34) & 0x3F) as usize] += 1;
            h5[((w >> 42) & 0x3F) as usize] += 1;
            h6[((w >> 50) & 0x3F) as usize] += 1;
            h7[(w >> 58) as usize] += 1;
        }
    }
    for &px in rem {
        h0[usize::from(px >> 2)] += 1;
    }
}

#[inline]
fn merge_hist_banks(dst: &mut [u32; HIST_BINS], banks: &[[u32; HIST_BINS]; 8]) {
    let [h0, h1, h2, h3, h4, h5, h6, h7] = banks;
    for i in 0..HIST_BINS {
        dst[i] = (h0[i] + h1[i]) + (h2[i] + h3[i]) + (h4[i] + h5[i]) + (h6[i] + h7[i]);
    }
}

/// 2-bank 2-pixel 64×64 `u32` pair-histogram accumulator (32 KiB total, L1d-resident).
///
/// Packs each adjacent pixel pair `(b0, b1)` into a 12-bit index `(b1 << 6) | b0` after a
/// single `>> 2` pre-shift on the `u64` word, alternating between two banks so consecutive
/// identical pairs never stall on store-to-load forwarding.
#[inline]
fn accum_pair_hist_2bank(
    row: &[u8],
    p0: &mut [u32; PAIR_BINS],
    p1: &mut [u32; PAIR_BINS],
    tail: &mut [u32; HIST_BINS],
) {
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
            p0[i0] += 1;
            p1[i1] += 1;
            p0[i2] += 1;
            p1[i3] += 1;
        }
    }
    let (chunks2, rem1) = rem8.as_chunks::<2>();
    for c in chunks2 {
        let idx = (usize::from(c[1] >> 2) << 6) | usize::from(c[0] >> 2);
        p0[idx] += 1;
    }
    for &px in rem1 {
        tail[usize::from(px >> 2)] += 1;
    }
}

/// Folds both 64×64 `u32` pair-histogram banks plus any odd tail counts into the exact
/// 64-bin histogram.
#[inline]
fn fold_pair_hist_2bank(
    dst: &mut [u32; HIST_BINS],
    p0: &[u32; PAIR_BINS],
    p1: &[u32; PAIR_BINS],
    tail: &[u32; HIST_BINS],
) {
    *dst = *tail;
    for b1 in 0..HIST_BINS {
        let mut row_sum = 0u32;
        let base = b1 * HIST_BINS;
        let r0 = &p0[base..base + HIST_BINS];
        let r1 = &p1[base..base + HIST_BINS];
        for b0 in 0..HIST_BINS {
            let cnt = r0[b0] + r1[b0];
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

/// Decoupled auto-vectorizable 4×4 box-filter downscale + L1-hot 8-bank histogram
/// + fused L1-hot SAD against `prev` and optional `anchor`.
pub(crate) fn downscale_4x4_u8<const NEED_HIST: bool>(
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

    let mut banks = [[0u32; HIST_BINS]; 8];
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
            accum_hist_row(out_row, &mut banks);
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
            accum_hist_row(out_row, &mut banks);
        }
        if let Some(prev_buf) = targets.prev {
            sad_sum += row_sad_u32(out_row, &prev_buf[full_h * dst_w..(full_h + 1) * dst_w]);
        }
        if let Some(anchor_buf) = targets.anchor {
            anchor_sum += row_sad_u32(out_row, &anchor_buf[full_h * dst_w..(full_h + 1) * dst_w]);
        }
    }

    if NEED_HIST && let Some(hist_out) = targets.hist {
        merge_hist_banks(hist_out, &banks);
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

/// Large full-res tight-copy path using a 2-bank 2-pixel 64×64 `u32` pair-histogram
/// (32 KiB L1-resident, 50% fewer RMW stores, zero consecutive-pair forwarding stalls).
fn copy_tight_u8_large_pair_hist(src_all: &[u8], targets: PlaneTargets<'_>) -> (f32, f32) {
    const TILE: usize = 4096;
    let total = src_all.len();
    let mut p0 = [0u32; PAIR_BINS];
    let mut p1 = [0u32; PAIR_BINS];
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
                accum_pair_hist_2bank(row, &mut p0, &mut p1, &mut tail);
                sad_sum += row_sad_u32(row, &prev_buf[off..end]);
                anchor_sum += row_sad_u32(row, &anchor_buf[off..end]);
                off = end;
            }
        }
        (Some(prev_buf), None) => {
            let mut off = 0usize;
            while off < total {
                let end = (off + TILE).min(total);
                let row = &src_all[off..end];
                targets.dst[off..end].copy_from_slice(row);
                accum_pair_hist_2bank(row, &mut p0, &mut p1, &mut tail);
                sad_sum += row_sad_u32(row, &prev_buf[off..end]);
                off = end;
            }
        }
        (None, Some(anchor_buf)) => {
            let mut off = 0usize;
            while off < total {
                let end = (off + TILE).min(total);
                let row = &src_all[off..end];
                targets.dst[off..end].copy_from_slice(row);
                accum_pair_hist_2bank(row, &mut p0, &mut p1, &mut tail);
                anchor_sum += row_sad_u32(row, &anchor_buf[off..end]);
                off = end;
            }
        }
        (None, None) => {
            let mut off = 0usize;
            while off < total {
                let end = (off + TILE).min(total);
                let row = &src_all[off..end];
                targets.dst[off..end].copy_from_slice(row);
                accum_pair_hist_2bank(row, &mut p0, &mut p1, &mut tail);
                off = end;
            }
        }
    }

    if let Some(hist_out) = targets.hist {
        fold_pair_hist_2bank(hist_out, &p0, &p1, &tail);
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

/// Fused tight-copy + L1-hot histogram + hoisted tile-level SAD against `prev` and optional
/// `anchor`.
pub(crate) fn copy_tight_u8<const NEED_HIST: bool>(
    src: &[u8],
    width: usize,
    height: usize,
    stride: usize,
    targets: PlaneTargets<'_>,
) -> (f32, f32) {
    if width == stride {
        let total = width * height;
        if NEED_HIST && total >= 262_144 {
            return copy_tight_u8_large_pair_hist(&src[..total], targets);
        }
    }

    let mut banks = [[0u32; HIST_BINS]; 8];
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
                        accum_hist_row(row, &mut banks);
                    }
                    sad_sum += row_sad_u32(row, &prev_buf[off..end]);
                    anchor_sum += row_sad_u32(row, &anchor_buf[off..end]);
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
                        accum_hist_row(row, &mut banks);
                    }
                    sad_sum += row_sad_u32(row, &prev_buf[off..end]);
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
                        accum_hist_row(row, &mut banks);
                    }
                    anchor_sum += row_sad_u32(row, &anchor_buf[off..end]);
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
                        accum_hist_row(row, &mut banks);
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
                accum_hist_row(row, &mut banks);
            }
            if let Some(prev_buf) = targets.prev {
                sad_sum += row_sad_u32(row, &prev_buf[y * width..(y + 1) * width]);
            }
            if let Some(anchor_buf) = targets.anchor {
                anchor_sum += row_sad_u32(row, &anchor_buf[y * width..(y + 1) * width]);
            }
        }
    }

    if NEED_HIST && let Some(hist_out) = targets.hist {
        merge_hist_banks(hist_out, &banks);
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
pub(crate) fn downscale_4x4_u16(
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

    let mut banks = [[0u32; HIST_BINS]; 8];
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
            accum_hist_row(out_row, &mut banks);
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
            accum_hist_row(out_row, &mut banks);
        }
        if let Some(prev_buf) = targets.prev {
            sad_sum += row_sad_u32(out_row, &prev_buf[full_h * dst_w..(full_h + 1) * dst_w]);
        }
        if let Some(anchor_buf) = targets.anchor {
            anchor_sum += row_sad_u32(out_row, &anchor_buf[full_h * dst_w..(full_h + 1) * dst_w]);
        }
    }

    if let Some(hist_out) = targets.hist {
        merge_hist_banks(hist_out, &banks);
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

/// Fused `u16 -> u8` downshift + L1-hot 8-bank histogram + L1-hot SAD against `prev` and `anchor`.
pub(crate) fn copy_tight_u16(
    src: &[u16],
    width: usize,
    height: usize,
    stride: usize,
    shift: u8,
    targets: PlaneTargets<'_>,
) -> (f32, f32) {
    let mut banks = [[0u32; HIST_BINS]; 8];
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
            accum_hist_row(out_row, &mut banks);
        }
        if let Some(prev_buf) = targets.prev {
            sad_sum += row_sad_u32(out_row, &prev_buf[y * width..(y + 1) * width]);
        }
        if let Some(anchor_buf) = targets.anchor {
            anchor_sum += row_sad_u32(out_row, &anchor_buf[y * width..(y + 1) * width]);
        }
    }

    if let Some(hist_out) = targets.hist {
        merge_hist_banks(hist_out, &banks);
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
pub(crate) fn row_sad_u32(a: &[u8], b: &[u8]) -> u64 {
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
