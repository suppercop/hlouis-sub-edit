//! Motion-adaptive `BWDIF` (Weston 5-tap) + `7-Angle ESTDIF` deinterlacing with
//! comb detection and cold-seek spatial fallback (1:1 frame count).

use crate::color::DeinterlaceField;

trait SamplePlane {
    fn sample(&self, x: isize, y: isize, width: usize, height: usize) -> f32;
}

struct PlaneU8<'a> {
    data: &'a [u8],
    stride: usize,
}

impl SamplePlane for PlaneU8<'_> {
    #[inline]
    fn sample(&self, x: isize, y: isize, width: usize, height: usize) -> f32 {
        let cx = clamp_coord(x, width);
        let cy = clamp_coord(y, height);
        f32::from(self.data[cy * self.stride + cx]) / 255.0
    }
}

struct PlaneU16<'a> {
    data: &'a [u8],
    stride: usize,
    shift: u32,
    inv_max: f32,
}

impl SamplePlane for PlaneU16<'_> {
    #[inline]
    fn sample(&self, x: isize, y: isize, width: usize, height: usize) -> f32 {
        let cx = clamp_coord(x, width);
        let cy = clamp_coord(y, height);
        let off = cy * self.stride + cx * 2;
        let raw = u16::from_le_bytes([self.data[off], self.data[off + 1]]);
        f32::from(raw >> self.shift) * self.inv_max
    }
}

#[inline]
fn clamp_coord(v: isize, limit: usize) -> usize {
    if limit <= 1 {
        return 0;
    }
    let max_idx = isize::try_from(limit - 1).unwrap_or(isize::MAX);
    usize::try_from(v.clamp(0, max_idx)).unwrap_or(0)
}

#[derive(Clone, Copy)]
struct TemporalSamples {
    prev_mid: f32,
    next_mid: f32,
    prev_top: f32,
    prev_bot: f32,
    next_top: f32,
    next_bot: f32,
}

#[inline]
fn eval_bwdif_estdif_core(
    top1: f32,
    mid: f32,
    bot1: f32,
    spatial: f32,
    temporal: Option<TemporalSamples>,
) -> f32 {
    let Some(t_samples) = temporal else {
        return spatial;
    };

    let t0 = (t_samples.prev_mid - t_samples.next_mid).abs();
    let t1 = f32::midpoint(
        (t_samples.prev_top - top1).abs(),
        (t_samples.prev_bot - bot1).abs(),
    );
    let t2 = f32::midpoint(
        (t_samples.next_top - top1).abs(),
        (t_samples.next_bot - bot1).abs(),
    );
    let diff = (0.5 * t0).max(t1).max(t2);
    let comb = (mid - top1.max(bot1)).max(top1.min(bot1) - mid).max(0.0);

    if diff <= 1e-4 {
        // Cold seek with cloned prev/curr/next or stationary combed pixel: break comb spatially.
        return if comb > 0.025 { spatial } else { mid };
    }

    let temp_mid = f32::midpoint(t_samples.prev_mid, t_samples.next_mid);
    let lo = (top1.min(bot1) - diff).min(spatial);
    let hi = (top1.max(bot1) + diff).max(spatial);
    let weston_temp = temp_mid.clamp(lo, hi);

    let diff_weight = ((diff - 0.01) / 0.07).clamp(0.0, 1.0);
    let comb_weight = (comb / 0.04).clamp(0.0, 1.0);
    let blend = diff_weight.max(comb_weight);
    (weston_temp + (spatial - weston_temp) * blend).clamp(0.0, 1.0)
}

#[inline]
#[allow(clippy::too_many_arguments)]
fn eval_bwdif_estdif<P: SamplePlane>(
    prev: &P,
    curr: &P,
    next: &P,
    x: isize,
    y: isize,
    width: usize,
    height: usize,
    has_temporal: bool,
) -> f32 {
    let h_isize = isize::try_from(height).unwrap_or(isize::MAX);
    let ym1 = if y == 0 { (h_isize - 1).min(1) } else { y - 1 };
    let yp1 = if y + 1 >= h_isize {
        (h_isize - 2).max(0)
    } else {
        y + 1
    };
    let ym3 = if y >= 3 { y - 3 } else { ym1 };
    let yp3 = if y + 3 < h_isize { y + 3 } else { yp1 };

    let top3 = curr.sample(x, ym3, width, height);
    let top1 = curr.sample(x, ym1, width, height);
    let mid = curr.sample(x, y, width, height);
    let bot1 = curr.sample(x, yp1, width, height);
    let bot3 = curr.sample(x, yp3, width, height);

    let weston_v = (0.526_001 * (top1 + bot1) - 0.026_001 * (top3 + bot3)).clamp(0.0, 1.0);

    // 7-Angle ESTDIF across horizontal shifts dx in -3..=3.
    let mut best_dx = 0isize;
    let mut best_score = f32::MAX;
    for dx in -3..=3isize {
        let mut sad = 0.0f32;
        for k in -1..=1isize {
            let top = curr.sample(x + dx + k, ym1, width, height);
            let bot = curr.sample(x - dx + k, yp1, width, height);
            sad += (top - bot).abs();
        }
        #[allow(clippy::cast_precision_loss)]
        let score = sad + 0.002 * (dx.abs() as f32);
        if score < best_score {
            best_score = score;
            best_dx = dx;
        }
    }

    let spatial = if best_dx == 0 {
        weston_v
    } else {
        f32::midpoint(
            curr.sample(x + best_dx, ym1, width, height),
            curr.sample(x - best_dx, yp1, width, height),
        )
    };

    if !has_temporal {
        return spatial;
    }

    eval_bwdif_estdif_core(
        top1,
        mid,
        bot1,
        spatial,
        Some(TemporalSamples {
            prev_mid: prev.sample(x, y, width, height),
            next_mid: next.sample(x, y, width, height),
            prev_top: prev.sample(x, ym1, width, height),
            prev_bot: prev.sample(x, yp1, width, height),
            next_top: next.sample(x, ym1, width, height),
            next_bot: next.sample(x, yp1, width, height),
        }),
    )
}

#[inline]
#[allow(clippy::too_many_arguments)]
fn eval_bwdif_interior_u8(
    curr: &[u8],
    prev: &[u8],
    next: &[u8],
    stride: usize,
    x: usize,
    y: usize,
    has_temporal: bool,
) -> u8 {
    let inv = 1.0f32 / 255.0;
    let rm3 = (y - 3) * stride;
    let rm1 = (y - 1) * stride;
    let r0 = y * stride;
    let rp1 = (y + 1) * stride;
    let rp3 = (y + 3) * stride;

    let top3 = f32::from(curr[rm3 + x]) * inv;
    let top1 = f32::from(curr[rm1 + x]) * inv;
    let mid = f32::from(curr[r0 + x]) * inv;
    let bot1 = f32::from(curr[rp1 + x]) * inv;
    let bot3 = f32::from(curr[rp3 + x]) * inv;
    let weston_v = (0.526_001 * (top1 + bot1) - 0.026_001 * (top3 + bot3)).clamp(0.0, 1.0);

    let mut best_dx = 0isize;
    let mut best_score = f32::MAX;
    for dx in -3..=3isize {
        let mut sad = 0.0f32;
        for k in -1..=1isize {
            let tx = x.checked_add_signed(dx + k).unwrap_or(x);
            let bx = x.checked_add_signed(-dx + k).unwrap_or(x);
            sad += (f32::from(curr[rm1 + tx]) - f32::from(curr[rp1 + bx])).abs() * inv;
        }
        #[allow(clippy::cast_precision_loss)]
        let score = sad + 0.002 * (dx.abs() as f32);
        if score < best_score {
            best_score = score;
            best_dx = dx;
        }
    }

    let spatial = if best_dx == 0 {
        weston_v
    } else {
        let tx = x.checked_add_signed(best_dx).unwrap_or(x);
        let bx = x.checked_add_signed(-best_dx).unwrap_or(x);
        f32::midpoint(
            f32::from(curr[rm1 + tx]) * inv,
            f32::from(curr[rp1 + bx]) * inv,
        )
    };

    let v = eval_bwdif_estdif_core(
        top1,
        mid,
        bot1,
        spatial,
        has_temporal.then(|| TemporalSamples {
            prev_mid: f32::from(prev[r0 + x]) * inv,
            next_mid: f32::from(next[r0 + x]) * inv,
            prev_top: f32::from(prev[rm1 + x]) * inv,
            prev_bot: f32::from(prev[rp1 + x]) * inv,
            next_top: f32::from(next[rm1 + x]) * inv,
            next_bot: f32::from(next[rp1 + x]) * inv,
        }),
    );
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    {
        (v * 255.0).round().clamp(0.0, 255.0) as u8
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
unsafe fn load_u8x8_norm(
    ptr: *const u8,
    inv_max: std::arch::x86_64::__m256,
) -> std::arch::x86_64::__m256 {
    use std::arch::x86_64::{
        _mm_cvtsi64_si128, _mm256_cvtepi32_ps, _mm256_cvtepu8_epi32, _mm256_mul_ps,
    };
    // SAFETY: Caller guarantees 8 readable bytes at `ptr`.
    let bits = unsafe { std::ptr::read_unaligned(ptr.cast::<u64>()) };
    let raw = _mm_cvtsi64_si128(bits.cast_signed());
    let wide = _mm256_cvtepu8_epi32(raw);
    _mm256_mul_ps(_mm256_cvtepi32_ps(wide), inv_max)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[allow(clippy::too_many_arguments)]
unsafe fn eval_bwdif_spatial_x8_avx2(
    curr_ptr: *const u8,
    above_off: usize,
    below_off: usize,
    top1: std::arch::x86_64::__m256,
    bot1: std::arch::x86_64::__m256,
    top3: std::arch::x86_64::__m256,
    bot3: std::arch::x86_64::__m256,
    inv: std::arch::x86_64::__m256,
    sign_mask: std::arch::x86_64::__m256,
) -> std::arch::x86_64::__m256 {
    use std::arch::x86_64::{
        _CMP_LT_OQ, _mm256_add_ps, _mm256_and_ps, _mm256_blendv_ps, _mm256_cmp_ps, _mm256_max_ps,
        _mm256_min_ps, _mm256_mul_ps, _mm256_set1_ps, _mm256_setzero_ps, _mm256_sub_ps,
    };
    let zero = _mm256_setzero_ps();
    let one = _mm256_set1_ps(1.0);
    let half = _mm256_set1_ps(0.5);
    let weston = _mm256_sub_ps(
        _mm256_mul_ps(_mm256_set1_ps(0.526_001), _mm256_add_ps(top1, bot1)),
        _mm256_mul_ps(_mm256_set1_ps(0.026_001), _mm256_add_ps(top3, bot3)),
    );
    let weston_v = _mm256_min_ps(_mm256_max_ps(weston, zero), one);

    let mut best_score = _mm256_set1_ps(f32::MAX);
    let mut best_spatial = weston_v;

    for dx in -3..=3isize {
        let mut sad = zero;
        for shift_k in -1..=1isize {
            // SAFETY: Caller guarantees `col_x in 4..width-4` and `row_y in 3..height-3`.
            unsafe {
                let top_px = load_u8x8_norm(
                    curr_ptr.add(above_off.checked_add_signed(dx + shift_k).unwrap_or(0)),
                    inv,
                );
                let bot_px = load_u8x8_norm(
                    curr_ptr.add(below_off.checked_add_signed(-dx + shift_k).unwrap_or(0)),
                    inv,
                );
                let abs_diff = _mm256_and_ps(_mm256_sub_ps(top_px, bot_px), sign_mask);
                sad = _mm256_add_ps(sad, abs_diff);
            }
        }
        #[allow(clippy::cast_precision_loss)]
        let penalty = _mm256_set1_ps(0.002 * (dx.abs() as f32));
        let score = _mm256_add_ps(sad, penalty);
        let cand = if dx == 0 {
            weston_v
        } else {
            // SAFETY: Same interior row/column guarantees as above.
            unsafe {
                let top_samp = load_u8x8_norm(
                    curr_ptr.add(above_off.checked_add_signed(dx).unwrap_or(0)),
                    inv,
                );
                let bot_samp = load_u8x8_norm(
                    curr_ptr.add(below_off.checked_add_signed(-dx).unwrap_or(0)),
                    inv,
                );
                _mm256_mul_ps(half, _mm256_add_ps(top_samp, bot_samp))
            }
        };
        let lt_mask = _mm256_cmp_ps::<_CMP_LT_OQ>(score, best_score);
        best_score = _mm256_min_ps(score, best_score);
        best_spatial = _mm256_blendv_ps(best_spatial, cand, lt_mask);
    }
    best_spatial
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[allow(clippy::too_many_arguments)]
unsafe fn eval_bwdif_temporal_x8_avx2(
    prev_ptr: *const u8,
    next_ptr: *const u8,
    above_off: usize,
    r0_off: usize,
    below_off: usize,
    top1: std::arch::x86_64::__m256,
    mid: std::arch::x86_64::__m256,
    bot1: std::arch::x86_64::__m256,
    best_spatial: std::arch::x86_64::__m256,
    inv: std::arch::x86_64::__m256,
    sign_mask: std::arch::x86_64::__m256,
) -> std::arch::x86_64::__m256 {
    use std::arch::x86_64::{
        _CMP_GT_OQ, _CMP_LE_OQ, _mm256_add_ps, _mm256_and_ps, _mm256_blendv_ps, _mm256_cmp_ps,
        _mm256_max_ps, _mm256_min_ps, _mm256_mul_ps, _mm256_set1_ps, _mm256_setzero_ps,
        _mm256_sub_ps,
    };
    let zero = _mm256_setzero_ps();
    let one = _mm256_set1_ps(1.0);
    let half = _mm256_set1_ps(0.5);

    // SAFETY: Caller guarantees valid offsets inside `prev` and `next`.
    let (prev_mid, next_mid, prev_top, prev_bot, next_top, next_bot) = unsafe {
        (
            load_u8x8_norm(prev_ptr.add(r0_off), inv),
            load_u8x8_norm(next_ptr.add(r0_off), inv),
            load_u8x8_norm(prev_ptr.add(above_off), inv),
            load_u8x8_norm(prev_ptr.add(below_off), inv),
            load_u8x8_norm(next_ptr.add(above_off), inv),
            load_u8x8_norm(next_ptr.add(below_off), inv),
        )
    };

    let t0 = _mm256_and_ps(_mm256_sub_ps(prev_mid, next_mid), sign_mask);
    let t1 = _mm256_mul_ps(
        half,
        _mm256_add_ps(
            _mm256_and_ps(_mm256_sub_ps(prev_top, top1), sign_mask),
            _mm256_and_ps(_mm256_sub_ps(prev_bot, bot1), sign_mask),
        ),
    );
    let t2 = _mm256_mul_ps(
        half,
        _mm256_add_ps(
            _mm256_and_ps(_mm256_sub_ps(next_top, top1), sign_mask),
            _mm256_and_ps(_mm256_sub_ps(next_bot, bot1), sign_mask),
        ),
    );
    let diff = _mm256_max_ps(_mm256_mul_ps(half, t0), _mm256_max_ps(t1, t2));
    let tb_max = _mm256_max_ps(top1, bot1);
    let tb_min = _mm256_min_ps(top1, bot1);
    let comb = _mm256_max_ps(
        _mm256_max_ps(_mm256_sub_ps(mid, tb_max), _mm256_sub_ps(tb_min, mid)),
        zero,
    );

    let comb_stat = _mm256_cmp_ps::<_CMP_GT_OQ>(comb, _mm256_set1_ps(0.025));
    let stationary = _mm256_blendv_ps(mid, best_spatial, comb_stat);

    let temp_mid = _mm256_mul_ps(half, _mm256_add_ps(prev_mid, next_mid));
    let lo = _mm256_min_ps(_mm256_sub_ps(tb_min, diff), best_spatial);
    let hi = _mm256_max_ps(_mm256_add_ps(tb_max, diff), best_spatial);
    let weston_temp = _mm256_min_ps(_mm256_max_ps(temp_mid, lo), hi);

    let diff_w = _mm256_min_ps(
        _mm256_max_ps(
            _mm256_mul_ps(
                _mm256_sub_ps(diff, _mm256_set1_ps(0.01)),
                _mm256_set1_ps(1.0 / 0.07),
            ),
            zero,
        ),
        one,
    );
    let comb_w = _mm256_min_ps(
        _mm256_max_ps(_mm256_mul_ps(comb, _mm256_set1_ps(1.0 / 0.04)), zero),
        one,
    );
    let blend = _mm256_max_ps(diff_w, comb_w);
    let motion = _mm256_min_ps(
        _mm256_max_ps(
            _mm256_add_ps(
                weston_temp,
                _mm256_mul_ps(_mm256_sub_ps(best_spatial, weston_temp), blend),
            ),
            zero,
        ),
        one,
    );
    let stat_mask = _mm256_cmp_ps::<_CMP_LE_OQ>(diff, _mm256_set1_ps(1e-4));
    _mm256_blendv_ps(motion, stationary, stat_mask)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[allow(clippy::too_many_arguments)]
unsafe fn eval_bwdif_interior_u8_row_avx2(
    prev: &[u8],
    curr: &[u8],
    next: &[u8],
    stride: usize,
    row_y: usize,
    x_start: usize,
    x_end: usize,
    has_temporal: bool,
    dst_row: &mut [u8],
) {
    use std::arch::x86_64::{
        _mm_cvtsi128_si64, _mm_packus_epi16, _mm_packus_epi32, _mm256_castsi256_ps,
        _mm256_castsi256_si128, _mm256_cvtps_epi32, _mm256_extracti128_si256, _mm256_max_ps,
        _mm256_min_ps, _mm256_mul_ps, _mm256_set1_epi32, _mm256_set1_ps, _mm256_setzero_ps,
    };
    let inv = _mm256_set1_ps(1.0 / 255.0);
    let zero = _mm256_setzero_ps();
    let one = _mm256_set1_ps(1.0);
    let sign_mask = _mm256_castsi256_ps(_mm256_set1_epi32(0x7FFF_FFFF_u32.cast_signed()));
    let max_val = _mm256_set1_ps(255.0);

    let rm3 = (row_y - 3) * stride;
    let rm1 = (row_y - 1) * stride;
    let r0 = row_y * stride;
    let rp1 = (row_y + 1) * stride;
    let rp3 = (row_y + 3) * stride;

    let mut col_x = x_start;
    while col_x + 8 <= x_end {
        // SAFETY: Caller guarantees `row_y in 3..height-3` and `col_x in 4..width-4` with `col_x+8 <= x_end`.
        unsafe {
            let curr_ptr = curr.as_ptr();
            let top3 = load_u8x8_norm(curr_ptr.add(rm3 + col_x), inv);
            let top1 = load_u8x8_norm(curr_ptr.add(rm1 + col_x), inv);
            let mid = load_u8x8_norm(curr_ptr.add(r0 + col_x), inv);
            let bot1 = load_u8x8_norm(curr_ptr.add(rp1 + col_x), inv);
            let bot3 = load_u8x8_norm(curr_ptr.add(rp3 + col_x), inv);

            let best_spatial = eval_bwdif_spatial_x8_avx2(
                curr_ptr,
                rm1 + col_x,
                rp1 + col_x,
                top1,
                bot1,
                top3,
                bot3,
                inv,
                sign_mask,
            );
            let out_f = if has_temporal {
                eval_bwdif_temporal_x8_avx2(
                    prev.as_ptr(),
                    next.as_ptr(),
                    rm1 + col_x,
                    r0 + col_x,
                    rp1 + col_x,
                    top1,
                    mid,
                    bot1,
                    best_spatial,
                    inv,
                    sign_mask,
                )
            } else {
                best_spatial
            };

            let scaled = _mm256_mul_ps(_mm256_min_ps(_mm256_max_ps(out_f, zero), one), max_val);
            let ints = _mm256_cvtps_epi32(scaled);
            let lo128 = _mm256_castsi256_si128(ints);
            let hi128 = _mm256_extracti128_si256::<1>(ints);
            let packed16 = _mm_packus_epi32(lo128, hi128);
            let packed8 = _mm_packus_epi16(packed16, packed16);
            let word = _mm_cvtsi128_si64(packed8).cast_unsigned();
            std::ptr::write_unaligned(dst_row.as_mut_ptr().add(col_x).cast::<u64>(), word);
        }
        col_x += 8;
    }
    for (col, pixel) in dst_row.iter_mut().enumerate().take(x_end).skip(col_x) {
        *pixel = eval_bwdif_interior_u8(curr, prev, next, stride, col, row_y, has_temporal);
    }
}

#[inline]
const fn keep_row_parity(field: DeinterlaceField) -> Option<usize> {
    match field {
        DeinterlaceField::Off => None,
        DeinterlaceField::TopFieldFirst => Some(0),
        DeinterlaceField::BottomFieldFirst => Some(1),
    }
}

#[allow(clippy::too_many_arguments)]
fn deinterlace_u8_interp_row(
    prev: &[u8],
    curr: &[u8],
    next: &[u8],
    width: usize,
    height: usize,
    stride: usize,
    row_y: usize,
    has_temporal: bool,
    use_avx2: bool,
    dst_row: &mut [u8],
) {
    let prev_v = PlaneU8 { data: prev, stride };
    let curr_v = PlaneU8 { data: curr, stride };
    let next_v = PlaneU8 { data: next, stride };
    let y_i = isize::try_from(row_y).unwrap_or(0);
    let write_boundary = |out_slice: &mut [u8], x_range: std::ops::Range<usize>| {
        for x in x_range {
            let x_i = isize::try_from(x).unwrap_or(0);
            let v = eval_bwdif_estdif(
                &prev_v,
                &curr_v,
                &next_v,
                x_i,
                y_i,
                width,
                height,
                has_temporal,
            );
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            {
                out_slice[x] = (v * 255.0).round().clamp(0.0, 255.0) as u8;
            }
        }
    };

    if row_y >= 3 && row_y + 3 < height && width > 8 {
        write_boundary(dst_row, 0..4);
        if use_avx2 && width >= 16 {
            #[cfg(target_arch = "x86_64")]
            // SAFETY: `use_avx2` checked by caller, `row_y in 3..height-3`, interior in `4..width-4`.
            unsafe {
                eval_bwdif_interior_u8_row_avx2(
                    prev,
                    curr,
                    next,
                    stride,
                    row_y,
                    4,
                    width - 4,
                    has_temporal,
                    dst_row,
                );
            }
        } else {
            for (x, pixel) in dst_row.iter_mut().enumerate().take(width - 4).skip(4) {
                *pixel = eval_bwdif_interior_u8(curr, prev, next, stride, x, row_y, has_temporal);
            }
        }
        write_boundary(dst_row, (width - 4)..width);
    } else {
        write_boundary(dst_row, 0..width);
    }
}

/// Deinterlaces an 8-bit single-component plane (`NV12` luma or planar `Y`/`U`/`V`)
/// into `dst` (same `width x height x stride` geometry, 1:1 frame count).
///
/// When `prev`, `curr`, and `next` alias the same backing memory, cold-seek spatial
/// interpolation (`7-Angle ESTDIF` + Weston 5-tap) runs cleanly without temporal assumptions.
#[allow(clippy::too_many_arguments)]
pub fn deinterlace_plane_u8_into(
    prev: &[u8],
    curr: &[u8],
    next: &[u8],
    width: usize,
    height: usize,
    stride: usize,
    field: DeinterlaceField,
    dst: &mut [u8],
) {
    if width == 0 || height == 0 || stride < width {
        return;
    }
    let Some(required) = (height - 1)
        .checked_mul(stride)
        .and_then(|n| n.checked_add(width))
    else {
        return;
    };
    if prev.len() < required
        || curr.len() < required
        || next.len() < required
        || dst.len() < required
    {
        return;
    }

    let Some(keep_parity) = keep_row_parity(field) else {
        for y in 0..height {
            let off = y * stride;
            dst[off..off + width].copy_from_slice(&curr[off..off + width]);
        }
        return;
    };

    let has_temporal =
        !std::ptr::eq(prev.as_ptr(), curr.as_ptr()) && !std::ptr::eq(next.as_ptr(), curr.as_ptr());

    #[cfg(target_arch = "x86_64")]
    let use_avx2 = is_x86_feature_detected!("avx2");
    #[cfg(not(target_arch = "x86_64"))]
    let use_avx2 = false;

    for row_y in 0..height {
        let off = row_y * stride;
        if (row_y & 1) == keep_parity {
            dst[off..off + width].copy_from_slice(&curr[off..off + width]);
        } else {
            deinterlace_u8_interp_row(
                prev,
                curr,
                next,
                width,
                height,
                stride,
                row_y,
                has_temporal,
                use_avx2,
                &mut dst[off..off + width],
            );
        }
    }
}

/// Allocates and returns a deinterlaced 8-bit luma/planar frame (`stride * height` bytes).
#[must_use]
pub fn deinterlace_plane_u8(
    prev: &[u8],
    curr: &[u8],
    next: &[u8],
    width: usize,
    height: usize,
    stride: usize,
    field: DeinterlaceField,
) -> Vec<u8> {
    if width == 0 || height == 0 || stride < width {
        return Vec::new();
    }
    let Some(size) = (height - 1)
        .checked_mul(stride)
        .and_then(|n| n.checked_add(width))
    else {
        return Vec::new();
    };
    let mut out = vec![0u8; size];
    deinterlace_plane_u8_into(prev, curr, next, width, height, stride, field, &mut out);
    out
}

/// Deinterlaces a 10-bit little-endian luma plane (`YUV420P10LE` with `shift=0` or `P010LE` with `shift=6`)
/// into `dst` (byte slice of `u16` samples, `stride` in bytes).
#[allow(clippy::too_many_arguments)]
pub fn deinterlace_plane_u16_into(
    prev: &[u8],
    curr: &[u8],
    next: &[u8],
    width: usize,
    height: usize,
    stride_bytes: usize,
    shift: u32,
    field: DeinterlaceField,
    dst: &mut [u8],
) {
    deinterlace_plane_u16_depth_into(
        prev,
        curr,
        next,
        width,
        height,
        stride_bytes,
        shift,
        10,
        field,
        dst,
    );
}

/// Deinterlaces a high-bit-depth (`9..=16` bits) little-endian luma plane into `dst` (`stride_bytes`
/// in bytes).
#[allow(clippy::too_many_arguments)]
pub fn deinterlace_plane_u16_depth_into(
    prev: &[u8],
    curr: &[u8],
    next: &[u8],
    width: usize,
    height: usize,
    stride_bytes: usize,
    shift: u32,
    bit_depth: u8,
    field: DeinterlaceField,
    dst: &mut [u8],
) {
    let Some(row_bytes) = width.checked_mul(2) else {
        return;
    };
    if width == 0 || height == 0 || stride_bytes < row_bytes {
        return;
    }
    let Some(required) = (height - 1)
        .checked_mul(stride_bytes)
        .and_then(|n| n.checked_add(row_bytes))
    else {
        return;
    };
    if prev.len() < required
        || curr.len() < required
        || next.len() < required
        || dst.len() < required
    {
        return;
    }

    let Some(keep_parity) = keep_row_parity(field) else {
        for y in 0..height {
            let off = y * stride_bytes;
            dst[off..off + row_bytes].copy_from_slice(&curr[off..off + row_bytes]);
        }
        return;
    };

    let depth = u32::from(bit_depth.clamp(1, 16));
    let max_u16 = u16::try_from((1u32 << depth) - 1).unwrap_or(u16::MAX);
    let max_val = f32::from(max_u16);
    let inv_max = 1.0 / max_val;

    let has_temporal =
        !std::ptr::eq(prev.as_ptr(), curr.as_ptr()) && !std::ptr::eq(next.as_ptr(), curr.as_ptr());
    let prev_v = PlaneU16 {
        data: prev,
        stride: stride_bytes,
        shift,
        inv_max,
    };
    let curr_v = PlaneU16 {
        data: curr,
        stride: stride_bytes,
        shift,
        inv_max,
    };
    let next_v = PlaneU16 {
        data: next,
        stride: stride_bytes,
        shift,
        inv_max,
    };

    for y in 0..height {
        let off = y * stride_bytes;
        if (y & 1) == keep_parity {
            dst[off..off + row_bytes].copy_from_slice(&curr[off..off + row_bytes]);
            continue;
        }
        let y_i = isize::try_from(y).unwrap_or(0);
        for x in 0..width {
            let x_i = isize::try_from(x).unwrap_or(0);
            let v = eval_bwdif_estdif(
                &prev_v,
                &curr_v,
                &next_v,
                x_i,
                y_i,
                width,
                height,
                has_temporal,
            );
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let code = ((v * max_val).round().clamp(0.0, max_val) as u16) << shift;
            let bytes = code.to_le_bytes();
            let px_off = off + x * 2;
            dst[px_off] = bytes[0];
            dst[px_off + 1] = bytes[1];
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn off_mode_copies_exact_bytes_and_preserves_frame_count() {
        let mut src = vec![0u8; 32 * 16];
        for (i, px) in src.iter_mut().enumerate() {
            *px = u8::try_from((i * 37) & 0xff).unwrap_or(0);
        }
        let out = deinterlace_plane_u8(&src, &src, &src, 32, 16, 32, DeinterlaceField::Off);
        assert_eq!(out, src);
    }

    #[test]
    fn tff_keeps_even_rows_and_cold_seek_eliminates_combing() {
        let w = 48usize;
        let h = 24usize;
        // Synthetic combed interlaced frame: even rows contain box at x=8..16, odd rows at x=24..32.
        let mut frame = vec![0u8; w * h];
        for y in 0..h {
            let x_start = if y % 2 == 0 { 8 } else { 24 };
            for x in x_start..(x_start + 8) {
                frame[y * w + x] = 240;
            }
        }
        let out = deinterlace_plane_u8(
            &frame,
            &frame,
            &frame,
            w,
            h,
            w,
            DeinterlaceField::TopFieldFirst,
        );
        // Kept even rows are untouched; reconstructed odd rows follow even-field box without ghost at x=24..32.
        for y in (0..h).step_by(2) {
            assert_eq!(&out[y * w..(y + 1) * w], &frame[y * w..(y + 1) * w]);
        }
        for y in (1..h).step_by(2) {
            for x in 24..32 {
                assert_eq!(
                    out[y * w + x],
                    0,
                    "combing tooth leaked into odd row {y} col {x}"
                );
            }
            for x in 8..16 {
                assert!(
                    out[y * w + x] >= 220,
                    "kept field structure missing at row {y} col {x}: {}",
                    out[y * w + x]
                );
            }
        }
    }

    #[test]
    fn estdif_7_angle_smoothly_reconstructs_diagonal_edge() {
        let w = 32usize;
        let h = 16usize;
        let mut frame = vec![0u8; w * h];
        // Diagonal bright stripe of slope dx/dy = +1 across kept even rows.
        for y in (0..h).step_by(2) {
            let cx = 20usize.saturating_sub(y);
            for dx in 0..4 {
                if cx + dx < w {
                    frame[y * w + cx + dx] = 220;
                }
            }
        }
        let out = deinterlace_plane_u8(
            &frame,
            &frame,
            &frame,
            w,
            h,
            w,
            DeinterlaceField::TopFieldFirst,
        );
        // At interpolated row y=5, center shifts to x=15 (between even row 4 x=16 and even row 6 x=14).
        let row5 = &out[5 * w..6 * w];
        assert!(
            row5[16] > 180,
            "expected bright diagonal pixel at x=16, got {}",
            row5[16]
        );
        assert!(
            row5[17] > 180,
            "expected bright diagonal pixel at x=17, got {}",
            row5[17]
        );
    }

    #[test]
    fn bwdif_preserves_static_texture_across_distinct_temporal_frames() {
        let w = 24usize;
        let h = 16usize;
        let mut frame = vec![40u8; w * h];
        // Valid non-combed horizontal 1px boundary: top half bright, bottom half dark, with 1px fine detail.
        for y in 0..8 {
            for x in 4..20 {
                frame[y * w + x] = 200;
            }
        }
        let prev = frame.clone();
        let next = frame.clone();
        let out = deinterlace_plane_u8(
            &prev,
            &frame,
            &next,
            w,
            h,
            w,
            DeinterlaceField::TopFieldFirst,
        );
        assert_eq!(out, frame);
    }

    #[test]
    fn p010_deinterlace_eliminates_comb_in_10bit() {
        let w = 32usize;
        let h = 16usize;
        let stride = w * 2;
        let mut frame = vec![0u8; stride * h];
        for y in 0..h {
            let x_range = if y % 2 == 0 { 4..10 } else { 18..24 };
            for x in x_range {
                let code = 900u16 << 6;
                let bytes = code.to_le_bytes();
                frame[y * stride + x * 2] = bytes[0];
                frame[y * stride + x * 2 + 1] = bytes[1];
            }
        }
        let mut dst = vec![0u8; stride * h];
        deinterlace_plane_u16_into(
            &frame,
            &frame,
            &frame,
            w,
            h,
            stride,
            6,
            DeinterlaceField::BottomFieldFirst,
            &mut dst,
        );
        // BottomFieldFirst keeps odd rows (x=18..24 bright) and reconstructs even rows without x=4..10 comb!
        for y in (0..h).step_by(2) {
            for x in 4..10 {
                let off = y * stride + x * 2;
                let v = u16::from_le_bytes([dst[off], dst[off + 1]]) >> 6;
                assert_eq!(v, 0, "expected comb removed at row {y} col {x}, got {v}");
            }
        }
    }

    #[test]
    fn a17_overflowing_geometry_returns_cleanly() {
        // A-17: overflowing stride/height/width must never wrap or panic.
        let empty: [u8; 0] = [];
        let mut dst: [u8; 0] = [];
        assert_eq!(
            deinterlace_plane_u8(
                &empty,
                &empty,
                &empty,
                4,
                usize::MAX / 2,
                16,
                DeinterlaceField::TopFieldFirst
            ),
            [] as [u8; 0]
        );
        deinterlace_plane_u8_into(
            &empty,
            &empty,
            &empty,
            4,
            usize::MAX / 2,
            16,
            DeinterlaceField::TopFieldFirst,
            &mut dst,
        );
        deinterlace_plane_u16_into(
            &empty,
            &empty,
            &empty,
            usize::MAX / 2,
            4,
            usize::MAX,
            6,
            DeinterlaceField::TopFieldFirst,
            &mut dst,
        );
    }

    #[test]
    fn a18_avx2_matches_scalar() {
        // A-18: fast interior + AVX2 output matches scalar `eval_bwdif_estdif` within <= 1 LSB.
        let (plane_w, plane_h, stride) = (73usize, 19usize, 80usize);
        let mut prev = vec![0u8; stride * plane_h];
        let mut curr = vec![0u8; stride * plane_h];
        let mut next = vec![0u8; stride * plane_h];
        let mut rng_state: u32 = 0xDEAD_BEEF;
        for byte in prev
            .iter_mut()
            .chain(curr.iter_mut())
            .chain(next.iter_mut())
        {
            rng_state = rng_state
                .wrapping_mul(1_664_525)
                .wrapping_add(1_013_904_223);
            *byte = (rng_state >> 24) as u8;
        }
        for has_t in [false, true] {
            let mut fast = vec![0u8; stride * plane_h];
            let (prev_in, next_in) = if has_t {
                (&prev[..], &next[..])
            } else {
                (&curr[..], &curr[..])
            };
            deinterlace_plane_u8_into(
                prev_in,
                &curr,
                next_in,
                plane_w,
                plane_h,
                stride,
                DeinterlaceField::TopFieldFirst,
                &mut fast,
            );
            let pv = PlaneU8 {
                data: prev_in,
                stride,
            };
            let cv = PlaneU8 {
                data: &curr,
                stride,
            };
            let nv = PlaneU8 {
                data: next_in,
                stride,
            };
            for row_y in 0..plane_h {
                for col_x in 0..plane_w {
                    let expected = if (row_y & 1) == 0 {
                        curr[row_y * stride + col_x]
                    } else {
                        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                        {
                            (eval_bwdif_estdif(
                                &pv,
                                &cv,
                                &nv,
                                col_x.cast_signed(),
                                row_y.cast_signed(),
                                plane_w,
                                plane_h,
                                has_t,
                            ) * 255.0)
                                .round()
                                .clamp(0.0, 255.0) as u8
                        }
                    };
                    let got = fast[row_y * stride + col_x];
                    assert!(
                        i32::from(got).abs_diff(i32::from(expected)) <= 1,
                        "mismatch has_temporal={has_t} ({col_x},{row_y}): got={got} expected={expected}"
                    );
                }
            }
        }
    }

    #[test]
    fn h14_03_half_missing_temporal_neighbor_does_not_leak_curr_combing() {
        let (w, h) = (32usize, 16usize);
        let prev = vec![0u8; w * h];
        let mut curr = vec![0u8; w * h];
        for y in (1..h).step_by(2) {
            for x in 10..20 {
                curr[y * w + x] = 240;
            }
        }
        // `prev != curr` while `next == curr` must use spatial ESTDIF, never leaking odd-row teeth.
        let out = deinterlace_plane_u8(
            &prev,
            &curr,
            &curr,
            w,
            h,
            w,
            DeinterlaceField::TopFieldFirst,
        );
        for y in (1..h).step_by(2) {
            for x in 10..20 {
                assert_eq!(
                    out[y * w + x],
                    0,
                    "half-temporal leaked combing tooth at ({x},{y})"
                );
            }
        }
    }

    #[test]
    fn h14_10_u16_depth_preserves_12bit_values_above_1023() {
        let (w, h) = (24usize, 16usize);
        let stride = w * 2;
        let mut frame = vec![0u8; stride * h];
        for y in 0..h {
            for x in 0..w {
                // Kept even rows = uniform 3600 (above 1023!), odd rows have combed notch.
                let code = if y % 2 == 0 {
                    3600u16
                } else if (6..16).contains(&x) {
                    200u16
                } else {
                    3600u16
                };
                let b = code.to_le_bytes();
                frame[y * stride + x * 2] = b[0];
                frame[y * stride + x * 2 + 1] = b[1];
            }
        }
        let mut dst = vec![0u8; stride * h];
        deinterlace_plane_u16_depth_into(
            &frame,
            &frame,
            &frame,
            w,
            h,
            stride,
            0,
            12,
            DeinterlaceField::TopFieldFirst,
            &mut dst,
        );
        for y in (1..h).step_by(2) {
            for x in 6..16 {
                let off = y * stride + x * 2;
                let v = u16::from_le_bytes([dst[off], dst[off + 1]]);
                assert_eq!(v, 3600, "12-bit code clamped or combed at ({x},{y}): {v}");
            }
        }

        // BottomFieldFirst (keeps odd rows, interpolates even rows including top-edge y=0, 2).
        let mut bff_frame = vec![0u8; stride * h];
        for y in 0..h {
            for x in 0..w {
                let code = if y % 2 == 1 {
                    3600u16
                } else if (6..16).contains(&x) {
                    200u16
                } else {
                    3600u16
                };
                let b = code.to_le_bytes();
                bff_frame[y * stride + x * 2] = b[0];
                bff_frame[y * stride + x * 2 + 1] = b[1];
            }
        }
        let mut bff_dst = vec![0u8; stride * h];
        deinterlace_plane_u16_depth_into(
            &bff_frame,
            &bff_frame,
            &bff_frame,
            w,
            h,
            stride,
            0,
            12,
            DeinterlaceField::BottomFieldFirst,
            &mut bff_dst,
        );
        for y in (0..h).step_by(2) {
            for x in 6..16 {
                let off = y * stride + x * 2;
                let v = u16::from_le_bytes([bff_dst[off], bff_dst[off + 1]]);
                assert_eq!(
                    v, 3600,
                    "BFF 12-bit edge leaked combed row at ({x},{y}): {v}"
                );
            }
        }
    }
}
