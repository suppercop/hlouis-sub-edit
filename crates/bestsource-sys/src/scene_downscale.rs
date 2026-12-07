//! Bit-exact 4x4 box-filter luma downscaler matching `scene-detect`.
//!
//! Zero-copy input: C++ hands the decoded luma plane pointer and stride directly to Rust,
//! which downscales into a thread-local scratch buffer and invokes the scene callback.

#![allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]

use crate::bs_scene_frame_cb;
use std::cell::RefCell;
use std::os::raw::{c_int, c_void};

thread_local! {
    static SCENE_SCRATCH: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// Checks out the thread-local scratch buffer without holding a `RefCell` borrow across C callbacks.
struct ScratchGuard(Vec<u8>);

impl ScratchGuard {
    fn take() -> Self {
        let buf = SCENE_SCRATCH.with(|cell| {
            cell.try_borrow_mut()
                .map_or_else(|_| Vec::new(), |mut slot| std::mem::take(&mut *slot))
        });
        Self(buf)
    }
}

impl Drop for ScratchGuard {
    fn drop(&mut self) {
        let returned = std::mem::take(&mut self.0);
        SCENE_SCRATCH.with(|cell| {
            if let Ok(mut slot) = cell.try_borrow_mut()
                && returned.capacity() >= slot.capacity()
            {
                *slot = returned;
            }
        });
    }
}

#[inline]
fn downscale_4x4_row_u8_scalar(
    r0: &[u8],
    r1: &[u8],
    r2: &[u8],
    r3: &[u8],
    full_w: usize,
    out_row: &mut [u8],
) {
    let mut dx = 0usize;
    while dx + 8 <= full_w {
        let sx = dx * 4;
        let mut v = [0u16; 32];
        for i in 0..32 {
            v[i] = u16::from(r0[sx + i])
                + u16::from(r1[sx + i])
                + u16::from(r2[sx + i])
                + u16::from(r3[sx + i]);
        }
        for g in 0..8 {
            let s = v[g * 4] + v[g * 4 + 1] + v[g * 4 + 2] + v[g * 4 + 3] + 8;
            out_row[dx + g] = (s >> 4) as u8;
        }
        dx += 8;
    }
    while dx < full_w {
        let sx = dx * 4;
        let v0 = u16::from(r0[sx]) + u16::from(r1[sx]) + u16::from(r2[sx]) + u16::from(r3[sx]);
        let v1 = u16::from(r0[sx + 1])
            + u16::from(r1[sx + 1])
            + u16::from(r2[sx + 1])
            + u16::from(r3[sx + 1]);
        let v2 = u16::from(r0[sx + 2])
            + u16::from(r1[sx + 2])
            + u16::from(r2[sx + 2])
            + u16::from(r3[sx + 2]);
        let v3 = u16::from(r0[sx + 3])
            + u16::from(r1[sx + 3])
            + u16::from(r2[sx + 3])
            + u16::from(r3[sx + 3]);
        out_row[dx] = ((v0 + v1 + v2 + v3 + 8) >> 4) as u8;
        dx += 1;
    }
}

/// AVX2 4x4 box-filter row kernel for 8-bit luma (processes 16 output pixels = 64 input columns
/// per iteration using unaligned loads and direct 128-bit stores).
///
/// # Safety
/// - Caller must verify `is_x86_feature_detected!("avx2")`.
/// - `r0..r3` must each have at least `full_w * 4` readable bytes; `out_row` at least `full_w`.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[allow(clippy::cast_ptr_alignment)]
unsafe fn downscale_4x4_row_u8_avx2(
    r0: &[u8],
    r1: &[u8],
    r2: &[u8],
    r3: &[u8],
    full_w: usize,
    out_row: &mut [u8],
) {
    use std::arch::x86_64::{
        __m128i, __m256i, _mm_storeu_si128, _mm256_add_epi16, _mm256_castsi256_si128,
        _mm256_hadd_epi16, _mm256_loadu_si256, _mm256_maddubs_epi16, _mm256_packus_epi16,
        _mm256_permute4x64_epi64, _mm256_set1_epi8, _mm256_set1_epi16, _mm256_srli_epi16,
    };

    let ones = _mm256_set1_epi8(1);
    let round8 = _mm256_set1_epi16(8);
    let mut dx = 0usize;

    while dx + 16 <= full_w {
        let sx = dx * 4;
        // SAFETY: `(dx + 16) * 4 <= full_w * 4 <= r*.len()` and `dx + 16 <= out_row.len()`.
        unsafe {
            let a0 = _mm256_maddubs_epi16(
                _mm256_loadu_si256(r0.as_ptr().add(sx).cast::<__m256i>()),
                ones,
            );
            let a1 = _mm256_maddubs_epi16(
                _mm256_loadu_si256(r1.as_ptr().add(sx).cast::<__m256i>()),
                ones,
            );
            let a2 = _mm256_maddubs_epi16(
                _mm256_loadu_si256(r2.as_ptr().add(sx).cast::<__m256i>()),
                ones,
            );
            let a3 = _mm256_maddubs_epi16(
                _mm256_loadu_si256(r3.as_ptr().add(sx).cast::<__m256i>()),
                ones,
            );
            let sum_a = _mm256_add_epi16(_mm256_add_epi16(a0, a1), _mm256_add_epi16(a2, a3));

            let b0 = _mm256_maddubs_epi16(
                _mm256_loadu_si256(r0.as_ptr().add(sx + 32).cast::<__m256i>()),
                ones,
            );
            let b1 = _mm256_maddubs_epi16(
                _mm256_loadu_si256(r1.as_ptr().add(sx + 32).cast::<__m256i>()),
                ones,
            );
            let b2 = _mm256_maddubs_epi16(
                _mm256_loadu_si256(r2.as_ptr().add(sx + 32).cast::<__m256i>()),
                ones,
            );
            let b3 = _mm256_maddubs_epi16(
                _mm256_loadu_si256(r3.as_ptr().add(sx + 32).cast::<__m256i>()),
                ones,
            );
            let sum_b = _mm256_add_epi16(_mm256_add_epi16(b0, b1), _mm256_add_epi16(b2, b3));

            let h = _mm256_hadd_epi16(sum_a, sum_b);
            let rounded = _mm256_srli_epi16::<4>(_mm256_add_epi16(h, round8));
            let ordered = _mm256_permute4x64_epi64::<0xD8>(rounded);
            let packed = _mm256_packus_epi16(ordered, ordered);
            let packed = _mm256_permute4x64_epi64::<0xD8>(packed);
            _mm_storeu_si128(
                out_row.as_mut_ptr().add(dx).cast::<__m128i>(),
                _mm256_castsi256_si128(packed),
            );
        }
        dx += 16;
    }

    if dx < full_w {
        let sx = dx * 4;
        downscale_4x4_row_u8_scalar(
            &r0[sx..],
            &r1[sx..],
            &r2[sx..],
            &r3[sx..],
            full_w - dx,
            &mut out_row[dx..],
        );
    }
}

/// Downscales an 8-bit luma plane by 4x4 box filter (bit-exact with `scene-detect`).
///
/// # Safety
/// `src` must point to a valid plane of `height` rows with byte stride `stride >= width`.
// One straight-line SIMD kernel with its scalar tail; splitting it would add calls in the hot loop.
#[allow(clippy::too_many_lines)]
pub(crate) unsafe fn downscale_4x4_u8(
    src: *const u8,
    width: usize,
    height: usize,
    stride: usize,
    dst: &mut Vec<u8>,
) -> (usize, usize) {
    if src.is_null() || width == 0 || height == 0 || stride < width {
        dst.clear();
        return (0, 0);
    }
    let max_offset = isize::MAX.cast_unsigned();
    if (height - 1)
        .checked_mul(stride)
        .and_then(|n| n.checked_add(width))
        .is_none_or(|n| n > max_offset)
    {
        dst.clear();
        return (0, 0);
    }
    if width < 8 || height < 8 {
        let Some(total) = width.checked_mul(height) else {
            dst.clear();
            return (0, 0);
        };
        dst.resize(total, 0);
        for y in 0..height {
            // SAFETY: Row `y` has `width` readable bytes within `stride`.
            let row = unsafe { std::slice::from_raw_parts(src.add(y * stride), width) };
            dst[y * width..(y + 1) * width].copy_from_slice(row);
        }
        return (width, height);
    }

    let dst_w = width.div_ceil(4);
    let dst_h = height.div_ceil(4);
    let Some(dst_len) = dst_w.checked_mul(dst_h) else {
        dst.clear();
        return (0, 0);
    };
    let full_w = width / 4;
    let full_h = height / 4;
    let rem_w = width % 4;
    let rem_h = height % 4;
    dst.resize(dst_len, 0);

    #[cfg(target_arch = "x86_64")]
    let use_avx2 = std::is_x86_feature_detected!("avx2");
    #[cfg(not(target_arch = "x86_64"))]
    let use_avx2 = false;

    for dy in 0..full_h {
        let sy = dy * 4;
        // SAFETY: `sy + 3 < height` and each row has `width` readable bytes.
        let (r0, r1, r2, r3) = unsafe {
            (
                std::slice::from_raw_parts(src.add(sy * stride), width),
                std::slice::from_raw_parts(src.add((sy + 1) * stride), width),
                std::slice::from_raw_parts(src.add((sy + 2) * stride), width),
                std::slice::from_raw_parts(src.add((sy + 3) * stride), width),
            )
        };
        let out_row = &mut dst[dy * dst_w..(dy + 1) * dst_w];

        #[cfg(target_arch = "x86_64")]
        if use_avx2 {
            // SAFETY: AVX2 support verified above; row lengths are `width >= full_w * 4`.
            unsafe {
                downscale_4x4_row_u8_avx2(r0, r1, r2, r3, full_w, out_row);
            }
        } else {
            downscale_4x4_row_u8_scalar(r0, r1, r2, r3, full_w, out_row);
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            let _ = use_avx2;
            downscale_4x4_row_u8_scalar(r0, r1, r2, r3, full_w, out_row);
        }

        if rem_w > 0 {
            let x0 = full_w * 4;
            let mut sum = 0u32;
            for row in [r0, r1, r2, r3] {
                for &px in &row[x0..width] {
                    sum += u32::from(px);
                }
            }
            let cnt = (rem_w * 4) as u32;
            out_row[full_w] = ((sum + cnt / 2) / cnt) as u8;
        }
    }

    if rem_h > 0 {
        let sy = full_h * 4;
        let out_row = &mut dst[full_h * dst_w..(full_h + 1) * dst_w];
        let full_cnt = (4 * rem_h) as u32;
        for (dx, dst_px) in out_row.iter_mut().enumerate().take(full_w) {
            let x0 = dx * 4;
            let mut sum = 0u32;
            for oy in 0..rem_h {
                // SAFETY: `sy + oy < height` and `x0 + 4 <= width`.
                let row =
                    unsafe { std::slice::from_raw_parts(src.add((sy + oy) * stride + x0), 4) };
                sum +=
                    u32::from(row[0]) + u32::from(row[1]) + u32::from(row[2]) + u32::from(row[3]);
            }
            *dst_px = ((sum + full_cnt / 2) / full_cnt) as u8;
        }
        if rem_w > 0 {
            let x0 = full_w * 4;
            let mut sum = 0u32;
            for oy in 0..rem_h {
                // SAFETY: `sy + oy < height` and `width <= stride`.
                let row = unsafe { std::slice::from_raw_parts(src.add((sy + oy) * stride), width) };
                for &px in &row[x0..width] {
                    sum += u32::from(px);
                }
            }
            let cnt = (rem_w * rem_h) as u32;
            out_row[full_w] = ((sum + cnt / 2) / cnt) as u8;
        }
    }

    (dst_w, dst_h)
}

#[inline]
const fn shift_clamp8(v: u16, shift: u32) -> u16 {
    let shifted = v >> shift;
    if shifted > 255 { 255 } else { shifted }
}

#[inline]
fn downscale_4x4_row_u16_scalar(
    r0: &[u16],
    r1: &[u16],
    r2: &[u16],
    r3: &[u16],
    full_w: usize,
    shift: u32,
    out_row: &mut [u8],
) {
    let mut dx = 0usize;
    while dx + 8 <= full_w {
        let sx = dx * 4;
        let mut v = [0u16; 32];
        for i in 0..32 {
            v[i] = shift_clamp8(r0[sx + i], shift)
                + shift_clamp8(r1[sx + i], shift)
                + shift_clamp8(r2[sx + i], shift)
                + shift_clamp8(r3[sx + i], shift);
        }
        for g in 0..8 {
            let s = v[g * 4] + v[g * 4 + 1] + v[g * 4 + 2] + v[g * 4 + 3] + 8;
            out_row[dx + g] = (s >> 4) as u8;
        }
        dx += 8;
    }
    while dx < full_w {
        let sx = dx * 4;
        let mut s = 8u16;
        for i in 0..4 {
            s += shift_clamp8(r0[sx + i], shift)
                + shift_clamp8(r1[sx + i], shift)
                + shift_clamp8(r2[sx + i], shift)
                + shift_clamp8(r3[sx + i], shift);
        }
        out_row[dx] = (s >> 4) as u8;
        dx += 1;
    }
}

/// AVX2 4x4 box-filter row kernel for 9..16-bit luma (processes 8 output pixels = 32 `u16`
/// input columns per iteration, bit-exact with `downscale_4x4_row_u16_scalar`).
///
/// # Safety
/// - Caller must verify `is_x86_feature_detected!("avx2")`.
/// - `r0..r3` must each have at least `full_w * 4` readable `u16` samples; `out_row` at least `full_w`.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[allow(clippy::cast_ptr_alignment, clippy::cast_possible_wrap)]
unsafe fn downscale_4x4_row_u16_avx2(
    r0: &[u16],
    r1: &[u16],
    r2: &[u16],
    r3: &[u16],
    full_w: usize,
    shift: u32,
    out_row: &mut [u8],
) {
    use std::arch::x86_64::{
        __m128i, __m256i, _mm_cvtsi32_si128, _mm_packus_epi16, _mm_storel_epi64,
        _mm_unpacklo_epi32, _mm256_add_epi16, _mm256_castsi256_si128, _mm256_extracti128_si256,
        _mm256_hadd_epi16, _mm256_loadu_si256, _mm256_min_epu16, _mm256_set1_epi16,
        _mm256_srl_epi16, _mm256_srli_epi16,
    };

    let shift_v = _mm_cvtsi32_si128(shift as i32);
    let max255 = _mm256_set1_epi16(255);
    let round8 = _mm256_set1_epi16(8);
    let mut dx = 0usize;

    while dx + 8 <= full_w {
        let sx = dx * 4;
        // SAFETY: `(dx + 8) * 4 <= full_w * 4 <= r*.len()` and `dx + 8 <= out_row.len()`.
        unsafe {
            let a0 = _mm256_min_epu16(
                _mm256_srl_epi16(
                    _mm256_loadu_si256(r0.as_ptr().add(sx).cast::<__m256i>()),
                    shift_v,
                ),
                max255,
            );
            let a1 = _mm256_min_epu16(
                _mm256_srl_epi16(
                    _mm256_loadu_si256(r1.as_ptr().add(sx).cast::<__m256i>()),
                    shift_v,
                ),
                max255,
            );
            let a2 = _mm256_min_epu16(
                _mm256_srl_epi16(
                    _mm256_loadu_si256(r2.as_ptr().add(sx).cast::<__m256i>()),
                    shift_v,
                ),
                max255,
            );
            let a3 = _mm256_min_epu16(
                _mm256_srl_epi16(
                    _mm256_loadu_si256(r3.as_ptr().add(sx).cast::<__m256i>()),
                    shift_v,
                ),
                max255,
            );
            let sum_a = _mm256_add_epi16(_mm256_add_epi16(a0, a1), _mm256_add_epi16(a2, a3));

            let b0 = _mm256_min_epu16(
                _mm256_srl_epi16(
                    _mm256_loadu_si256(r0.as_ptr().add(sx + 16).cast::<__m256i>()),
                    shift_v,
                ),
                max255,
            );
            let b1 = _mm256_min_epu16(
                _mm256_srl_epi16(
                    _mm256_loadu_si256(r1.as_ptr().add(sx + 16).cast::<__m256i>()),
                    shift_v,
                ),
                max255,
            );
            let b2 = _mm256_min_epu16(
                _mm256_srl_epi16(
                    _mm256_loadu_si256(r2.as_ptr().add(sx + 16).cast::<__m256i>()),
                    shift_v,
                ),
                max255,
            );
            let b3 = _mm256_min_epu16(
                _mm256_srl_epi16(
                    _mm256_loadu_si256(r3.as_ptr().add(sx + 16).cast::<__m256i>()),
                    shift_v,
                ),
                max255,
            );
            let sum_b = _mm256_add_epi16(_mm256_add_epi16(b0, b1), _mm256_add_epi16(b2, b3));

            let h1 = _mm256_hadd_epi16(sum_a, sum_b);
            let h2 = _mm256_hadd_epi16(h1, h1);
            let rounded = _mm256_srli_epi16::<4>(_mm256_add_epi16(h2, round8));
            let lo128 = _mm256_castsi256_si128(rounded);
            let hi128 = _mm256_extracti128_si256::<1>(rounded);
            let ordered = _mm_unpacklo_epi32(lo128, hi128);
            let packed = _mm_packus_epi16(ordered, ordered);
            _mm_storel_epi64(out_row.as_mut_ptr().add(dx).cast::<__m128i>(), packed);
        }
        dx += 8;
    }

    if dx < full_w {
        let sx = dx * 4;
        downscale_4x4_row_u16_scalar(
            &r0[sx..],
            &r1[sx..],
            &r2[sx..],
            &r3[sx..],
            full_w - dx,
            shift,
            &mut out_row[dx..],
        );
    }
}

/// Downscales a little-endian 16-bit luma plane (9..16 bits) to 8-bit by 4x4 box filter.
///
/// # Safety
/// `src` must point to a valid plane of `height` rows with `stride_samples >= width` (`u16` units).
// One straight-line SIMD kernel with its scalar tail; splitting it would add calls in the hot loop.
#[allow(clippy::too_many_lines)]
pub(crate) unsafe fn downscale_4x4_u16(
    src: *const u16,
    width: usize,
    height: usize,
    stride_samples: usize,
    shift: u32,
    dst: &mut Vec<u8>,
) -> (usize, usize) {
    if src.is_null() || width == 0 || height == 0 || stride_samples < width || shift > 15 {
        dst.clear();
        return (0, 0);
    }
    let max_samples = isize::MAX.cast_unsigned() / 2;
    if (height - 1)
        .checked_mul(stride_samples)
        .and_then(|n| n.checked_add(width))
        .is_none_or(|n| n > max_samples)
    {
        dst.clear();
        return (0, 0);
    }
    if width < 8 || height < 8 {
        let Some(total) = width.checked_mul(height) else {
            dst.clear();
            return (0, 0);
        };
        dst.resize(total, 0);
        for y in 0..height {
            // SAFETY: Row `y` has `width` readable `u16` samples within `stride_samples`.
            let row = unsafe { std::slice::from_raw_parts(src.add(y * stride_samples), width) };
            let out_row = &mut dst[y * width..(y + 1) * width];
            for (dst_px, &src_px) in out_row.iter_mut().zip(row.iter()) {
                *dst_px = shift_clamp8(src_px, shift) as u8;
            }
        }
        return (width, height);
    }

    let dst_w = width.div_ceil(4);
    let dst_h = height.div_ceil(4);
    let Some(dst_len) = dst_w.checked_mul(dst_h) else {
        dst.clear();
        return (0, 0);
    };
    let full_w = width / 4;
    let full_h = height / 4;
    let rem_w = width % 4;
    let rem_h = height % 4;
    dst.resize(dst_len, 0);

    #[cfg(target_arch = "x86_64")]
    let use_avx2 = std::is_x86_feature_detected!("avx2");
    #[cfg(not(target_arch = "x86_64"))]
    let use_avx2 = false;

    for dy in 0..full_h {
        let sy = dy * 4;
        // SAFETY: `sy + 3 < height` and each row has `width` readable `u16` samples.
        let (r0, r1, r2, r3) = unsafe {
            (
                std::slice::from_raw_parts(src.add(sy * stride_samples), width),
                std::slice::from_raw_parts(src.add((sy + 1) * stride_samples), width),
                std::slice::from_raw_parts(src.add((sy + 2) * stride_samples), width),
                std::slice::from_raw_parts(src.add((sy + 3) * stride_samples), width),
            )
        };
        let out_row = &mut dst[dy * dst_w..(dy + 1) * dst_w];

        #[cfg(target_arch = "x86_64")]
        if use_avx2 {
            // SAFETY: AVX2 support verified above; row lengths are `width >= full_w * 4`.
            unsafe {
                downscale_4x4_row_u16_avx2(r0, r1, r2, r3, full_w, shift, out_row);
            }
        } else {
            downscale_4x4_row_u16_scalar(r0, r1, r2, r3, full_w, shift, out_row);
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            let _ = use_avx2;
            downscale_4x4_row_u16_scalar(r0, r1, r2, r3, full_w, shift, out_row);
        }

        if rem_w > 0 {
            let x0 = full_w * 4;
            let mut sum = 0u32;
            for row in [r0, r1, r2, r3] {
                for &px in &row[x0..width] {
                    sum += u32::from(shift_clamp8(px, shift));
                }
            }
            let cnt = (rem_w * 4) as u32;
            out_row[full_w] = ((sum + cnt / 2) / cnt) as u8;
        }
    }

    if rem_h > 0 {
        let sy = full_h * 4;
        let out_row = &mut dst[full_h * dst_w..(full_h + 1) * dst_w];
        let full_cnt = (4 * rem_h) as u32;
        for (dx, dst_px) in out_row.iter_mut().enumerate().take(full_w) {
            let x0 = dx * 4;
            let mut sum = 0u32;
            for oy in 0..rem_h {
                // SAFETY: `sy + oy < height` and `x0 + 4 <= width`.
                let row = unsafe {
                    std::slice::from_raw_parts(src.add((sy + oy) * stride_samples + x0), 4)
                };
                for &px in row {
                    sum += u32::from(shift_clamp8(px, shift));
                }
            }
            *dst_px = ((sum + full_cnt / 2) / full_cnt) as u8;
        }
        if rem_w > 0 {
            let x0 = full_w * 4;
            let mut sum = 0u32;
            for oy in 0..rem_h {
                // SAFETY: `sy + oy < height` and `width <= stride_samples`.
                let row = unsafe {
                    std::slice::from_raw_parts(src.add((sy + oy) * stride_samples), width)
                };
                for &px in &row[x0..width] {
                    sum += u32::from(shift_clamp8(px, shift));
                }
            }
            let cnt = (rem_w * rem_h) as u32;
            out_row[full_w] = ((sum + cnt / 2) / cnt) as u8;
        }
    }

    (dst_w, dst_h)
}

#[inline]
fn downscale_4x4_row_u8_step2_scalar(
    r0: &[u8],
    r1: &[u8],
    r2: &[u8],
    r3: &[u8],
    full_w: usize,
    out_row: &mut [u8],
) {
    let mut dx = 0usize;
    while dx + 8 <= full_w {
        let bx = dx * 8;
        let mut v = [0u16; 32];
        for (i, slot) in v.iter_mut().enumerate() {
            let off = bx + i * 2;
            *slot =
                u16::from(r0[off]) + u16::from(r1[off]) + u16::from(r2[off]) + u16::from(r3[off]);
        }
        for g in 0..8 {
            let s = v[g * 4] + v[g * 4 + 1] + v[g * 4 + 2] + v[g * 4 + 3] + 8;
            out_row[dx + g] = (s >> 4) as u8;
        }
        dx += 8;
    }
    while dx < full_w {
        let bx = dx * 8;
        let mut s = 8u16;
        for i in 0..4 {
            let off = bx + i * 2;
            s += u16::from(r0[off]) + u16::from(r1[off]) + u16::from(r2[off]) + u16::from(r3[off]);
        }
        out_row[dx] = (s >> 4) as u8;
        dx += 1;
    }
}

/// AVX2 4x4 box-filter row kernel for packed 2-byte/pixel 8-bit luma (`YUYV422`, `GRAY8A`),
/// masking low-byte luma (`& 0x00FF`) per pixel without clamping high chroma/alpha bytes.
///
/// # Safety
/// - Caller must verify `is_x86_feature_detected!("avx2")`.
/// - `r0..r3` must each have at least `full_w * 8` readable bytes; `out_row` at least `full_w`.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[allow(clippy::cast_ptr_alignment)]
unsafe fn downscale_4x4_row_u8_step2_avx2(
    r0: &[u8],
    r1: &[u8],
    r2: &[u8],
    r3: &[u8],
    full_w: usize,
    out_row: &mut [u8],
) {
    use std::arch::x86_64::{
        __m128i, __m256i, _mm_packus_epi16, _mm_storel_epi64, _mm_unpacklo_epi32, _mm256_add_epi16,
        _mm256_and_si256, _mm256_castsi256_si128, _mm256_extracti128_si256, _mm256_hadd_epi16,
        _mm256_loadu_si256, _mm256_set1_epi16, _mm256_srli_epi16,
    };

    let mask_lo = _mm256_set1_epi16(0x00FF);
    let round8 = _mm256_set1_epi16(8);
    let mut dx = 0usize;

    while dx + 8 <= full_w {
        let bx = dx * 8;
        // SAFETY: `(dx + 8) * 8 <= full_w * 8 <= r*.len()` and `dx + 8 <= out_row.len()`.
        unsafe {
            let a0 = _mm256_and_si256(
                _mm256_loadu_si256(r0.as_ptr().add(bx).cast::<__m256i>()),
                mask_lo,
            );
            let a1 = _mm256_and_si256(
                _mm256_loadu_si256(r1.as_ptr().add(bx).cast::<__m256i>()),
                mask_lo,
            );
            let a2 = _mm256_and_si256(
                _mm256_loadu_si256(r2.as_ptr().add(bx).cast::<__m256i>()),
                mask_lo,
            );
            let a3 = _mm256_and_si256(
                _mm256_loadu_si256(r3.as_ptr().add(bx).cast::<__m256i>()),
                mask_lo,
            );
            let sum_a = _mm256_add_epi16(_mm256_add_epi16(a0, a1), _mm256_add_epi16(a2, a3));

            let b0 = _mm256_and_si256(
                _mm256_loadu_si256(r0.as_ptr().add(bx + 32).cast::<__m256i>()),
                mask_lo,
            );
            let b1 = _mm256_and_si256(
                _mm256_loadu_si256(r1.as_ptr().add(bx + 32).cast::<__m256i>()),
                mask_lo,
            );
            let b2 = _mm256_and_si256(
                _mm256_loadu_si256(r2.as_ptr().add(bx + 32).cast::<__m256i>()),
                mask_lo,
            );
            let b3 = _mm256_and_si256(
                _mm256_loadu_si256(r3.as_ptr().add(bx + 32).cast::<__m256i>()),
                mask_lo,
            );
            let sum_b = _mm256_add_epi16(_mm256_add_epi16(b0, b1), _mm256_add_epi16(b2, b3));

            let h1 = _mm256_hadd_epi16(sum_a, sum_b);
            let h2 = _mm256_hadd_epi16(h1, h1);
            let rounded = _mm256_srli_epi16::<4>(_mm256_add_epi16(h2, round8));
            let lo128 = _mm256_castsi256_si128(rounded);
            let hi128 = _mm256_extracti128_si256::<1>(rounded);
            let ordered = _mm_unpacklo_epi32(lo128, hi128);
            let packed = _mm_packus_epi16(ordered, ordered);
            _mm_storel_epi64(out_row.as_mut_ptr().add(dx).cast::<__m128i>(), packed);
        }
        dx += 8;
    }

    if dx < full_w {
        let bx = dx * 8;
        downscale_4x4_row_u8_step2_scalar(
            &r0[bx..],
            &r1[bx..],
            &r2[bx..],
            &r3[bx..],
            full_w - dx,
            &mut out_row[dx..],
        );
    }
}

/// Downscales a packed 2-byte/pixel 8-bit luma plane (`GRAY8A`, `YUYV422`, luma at byte 0 of
/// each pair, masking `& 0x00FF`) to 8-bit by 4x4 box filter.
///
/// # Safety
/// `src` must point to a valid plane of `height` rows with byte `stride >= width * 2`.
#[allow(clippy::too_many_lines)]
pub(crate) unsafe fn downscale_4x4_u8_step2(
    src: *const u8,
    width: usize,
    height: usize,
    stride: usize,
    dst: &mut Vec<u8>,
) -> (usize, usize) {
    let Some(row_bytes) = width.checked_mul(2) else {
        dst.clear();
        return (0, 0);
    };
    if src.is_null() || width == 0 || height == 0 || stride < row_bytes {
        dst.clear();
        return (0, 0);
    }
    let max_offset = isize::MAX.cast_unsigned();
    if (height - 1)
        .checked_mul(stride)
        .and_then(|n| n.checked_add(row_bytes))
        .is_none_or(|n| n > max_offset)
    {
        dst.clear();
        return (0, 0);
    }
    if width < 8 || height < 8 {
        let Some(total) = width.checked_mul(height) else {
            dst.clear();
            return (0, 0);
        };
        dst.resize(total, 0);
        for y in 0..height {
            // SAFETY: Row `y` has `row_bytes` readable bytes within `stride`.
            let row = unsafe { std::slice::from_raw_parts(src.add(y * stride), row_bytes) };
            let out_row = &mut dst[y * width..(y + 1) * width];
            for (x, dst_px) in out_row.iter_mut().enumerate() {
                *dst_px = row[x * 2];
            }
        }
        return (width, height);
    }

    let dst_w = width.div_ceil(4);
    let dst_h = height.div_ceil(4);
    let Some(dst_len) = dst_w.checked_mul(dst_h) else {
        dst.clear();
        return (0, 0);
    };
    let full_w = width / 4;
    let full_h = height / 4;
    let rem_w = width % 4;
    let rem_h = height % 4;
    dst.resize(dst_len, 0);

    #[cfg(target_arch = "x86_64")]
    let use_avx2 = std::is_x86_feature_detected!("avx2");
    #[cfg(not(target_arch = "x86_64"))]
    let use_avx2 = false;

    for dy in 0..full_h {
        let sy = dy * 4;
        // SAFETY: `sy + 3 < height` and each row has `row_bytes` readable bytes.
        let (r0, r1, r2, r3) = unsafe {
            (
                std::slice::from_raw_parts(src.add(sy * stride), row_bytes),
                std::slice::from_raw_parts(src.add((sy + 1) * stride), row_bytes),
                std::slice::from_raw_parts(src.add((sy + 2) * stride), row_bytes),
                std::slice::from_raw_parts(src.add((sy + 3) * stride), row_bytes),
            )
        };
        let out_row = &mut dst[dy * dst_w..(dy + 1) * dst_w];

        #[cfg(target_arch = "x86_64")]
        if use_avx2 {
            // SAFETY: AVX2 support verified above; row lengths are `row_bytes >= full_w * 8`.
            unsafe {
                downscale_4x4_row_u8_step2_avx2(r0, r1, r2, r3, full_w, out_row);
            }
        } else {
            downscale_4x4_row_u8_step2_scalar(r0, r1, r2, r3, full_w, out_row);
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            let _ = use_avx2;
            downscale_4x4_row_u8_step2_scalar(r0, r1, r2, r3, full_w, out_row);
        }

        if rem_w > 0 {
            let x0 = full_w * 4;
            let mut sum = 0u32;
            for row in [r0, r1, r2, r3] {
                for x in x0..width {
                    sum += u32::from(row[x * 2]);
                }
            }
            let cnt = (rem_w * 4) as u32;
            out_row[full_w] = ((sum + cnt / 2) / cnt) as u8;
        }
    }

    if rem_h > 0 {
        let sy = full_h * 4;
        let out_row = &mut dst[full_h * dst_w..(full_h + 1) * dst_w];
        let full_cnt = (4 * rem_h) as u32;
        for (dx, dst_px) in out_row.iter_mut().enumerate().take(full_w) {
            let x0 = dx * 4;
            let mut sum = 0u32;
            for oy in 0..rem_h {
                // SAFETY: `sy + oy < height` and `(x0 + 4) * 2 <= row_bytes`.
                let row =
                    unsafe { std::slice::from_raw_parts(src.add((sy + oy) * stride + x0 * 2), 8) };
                for x in 0..4 {
                    sum += u32::from(row[x * 2]);
                }
            }
            *dst_px = ((sum + full_cnt / 2) / full_cnt) as u8;
        }
        if rem_w > 0 {
            let x0 = full_w * 4;
            let mut sum = 0u32;
            for oy in 0..rem_h {
                // SAFETY: `sy + oy < height` and `row_bytes <= stride`.
                let row =
                    unsafe { std::slice::from_raw_parts(src.add((sy + oy) * stride), row_bytes) };
                for x in x0..width {
                    sum += u32::from(row[x * 2]);
                }
            }
            let cnt = (rem_w * rem_h) as u32;
            out_row[full_w] = ((sum + cnt / 2) / cnt) as u8;
        }
    }

    (dst_w, dst_h)
}

/// Zero-copy scene tap entry point called from C++ `OnFrameIndexed`.
///
/// Downscales `y_plane` directly into a thread-local buffer and invokes `cb`.
/// Returns non-zero if `cb` requested detaching the scene tap.
///
/// # Safety
/// - `y_plane` must point to a valid readable luma plane of `height` rows with byte stride `stride`.
/// - `cb` (if `Some`) and `user` must remain valid for the duration of this synchronous call.
#[unsafe(no_mangle)]
#[allow(clippy::cast_ptr_alignment)]
pub unsafe extern "C" fn bs_rust_scene_downscale_and_emit(
    y_plane: *const u8,
    width: c_int,
    height: c_int,
    stride: isize,
    step: c_int,
    depth: c_int,
    shift: c_int,
    frame_idx: u32,
    cb: bs_scene_frame_cb,
    user: *mut c_void,
) -> c_int {
    let Some(callback) = cb else {
        return 0;
    };
    if y_plane.is_null() || width <= 0 || height <= 0 || stride <= 0 {
        return 0;
    }
    let w = width as usize;
    let h = height as usize;
    let s = stride as usize;

    // Move the scratch buffer out of TLS so no `RefCell` borrow is held across the C callback.
    let mut scratch = ScratchGuard::take();
    let (out_w, out_h) = if step == 1 && depth == 8 && s >= w {
        // SAFETY: Validated non-null, positive dims, and `s >= w`.
        unsafe { downscale_4x4_u8(y_plane, w, h, s, &mut scratch.0) }
    } else if step == 2
        && depth == 8
        && shift == 0
        && w.checked_mul(2).is_some_and(|min_s| s >= min_s)
    {
        // SAFETY: Validated non-null packed 8-bit 2-byte/pixel plane with `s >= w * 2`.
        unsafe { downscale_4x4_u8_step2(y_plane, w, h, s, &mut scratch.0) }
    } else if step == 2
        && (9..=16).contains(&depth)
        && w.checked_mul(2).is_some_and(|min_s| s >= min_s)
        && (s & 1) == 0
        && (y_plane as usize).is_multiple_of(2)
    {
        let right_shift = (depth - 8) + shift;
        if !(0..=15).contains(&right_shift) {
            return 0;
        }
        // SAFETY: Validated non-null, 2-byte aligned, even byte stride `>= w * 2`, and `u16` plane.
        unsafe {
            downscale_4x4_u16(
                y_plane.cast::<u16>(),
                w,
                h,
                s / 2,
                right_shift as u32,
                &mut scratch.0,
            )
        }
    } else {
        return 0;
    };

    if out_w == 0 || out_h == 0 {
        return 0;
    }
    let Ok(ow) = c_int::try_from(out_w) else {
        return 0;
    };
    let Ok(oh) = c_int::try_from(out_h) else {
        return 0;
    };
    // SAFETY: `scratch.0` holds `out_w * out_h` tightly packed bytes valid during this call.
    unsafe { callback(user, frame_idx, scratch.0.as_ptr(), ow, oh) }
}
