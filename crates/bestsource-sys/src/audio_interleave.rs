//! Zero-copy audio sample interleaving and packed copy for streaming PCM decode.
//!
//! Uses runtime AVX2 dispatch for common stereo 16-bit and 32-bit planar formats with
//! unaligned loads/stores and scalar fallbacks for all channel layouts and sample sizes.

use std::os::raw::c_int;

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[allow(clippy::cast_ptr_alignment)]
unsafe fn interleave_stereo_u32_avx2(l: *const u8, r: *const u8, dst: *mut u8, count: usize) {
    use std::arch::x86_64::{
        __m256i, _mm256_loadu_si256, _mm256_permute2x128_si256, _mm256_storeu_si256,
        _mm256_unpackhi_epi32, _mm256_unpacklo_epi32,
    };

    let mut i = 0usize;
    while i + 8 <= count {
        // SAFETY: `i + 8 <= count`, so 32 bytes are readable from `l + i*4` and `r + i*4`,
        // and 64 bytes are writable to `dst + i*8`. Unaligned ops handle arbitrary alignment.
        unsafe {
            let lv = _mm256_loadu_si256(l.add(i * 4).cast::<__m256i>());
            let rv = _mm256_loadu_si256(r.add(i * 4).cast::<__m256i>());
            let lo = _mm256_unpacklo_epi32(lv, rv);
            let hi = _mm256_unpackhi_epi32(lv, rv);
            let out0 = _mm256_permute2x128_si256::<0x20>(lo, hi);
            let out1 = _mm256_permute2x128_si256::<0x31>(lo, hi);
            _mm256_storeu_si256(dst.add(i * 8).cast::<__m256i>(), out0);
            _mm256_storeu_si256(dst.add(i * 8 + 32).cast::<__m256i>(), out1);
        }
        i += 8;
    }
    while i < count {
        // SAFETY: `i < count`; copies 4 bytes per channel.
        unsafe {
            std::ptr::copy_nonoverlapping(l.add(i * 4), dst.add(i * 8), 4);
            std::ptr::copy_nonoverlapping(r.add(i * 4), dst.add(i * 8 + 4), 4);
        }
        i += 1;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[allow(clippy::cast_ptr_alignment)]
unsafe fn interleave_stereo_u16_avx2(l: *const u8, r: *const u8, dst: *mut u8, count: usize) {
    use std::arch::x86_64::{
        __m256i, _mm256_loadu_si256, _mm256_permute2x128_si256, _mm256_storeu_si256,
        _mm256_unpackhi_epi16, _mm256_unpacklo_epi16,
    };

    let mut i = 0usize;
    while i + 16 <= count {
        // SAFETY: `i + 16 <= count`, so 32 bytes are readable from `l + i*2` and `r + i*2`,
        // and 64 bytes are writable to `dst + i*4`. Unaligned ops handle arbitrary alignment.
        unsafe {
            let lv = _mm256_loadu_si256(l.add(i * 2).cast::<__m256i>());
            let rv = _mm256_loadu_si256(r.add(i * 2).cast::<__m256i>());
            let lo = _mm256_unpacklo_epi16(lv, rv);
            let hi = _mm256_unpackhi_epi16(lv, rv);
            let out0 = _mm256_permute2x128_si256::<0x20>(lo, hi);
            let out1 = _mm256_permute2x128_si256::<0x31>(lo, hi);
            _mm256_storeu_si256(dst.add(i * 4).cast::<__m256i>(), out0);
            _mm256_storeu_si256(dst.add(i * 4 + 32).cast::<__m256i>(), out1);
        }
        i += 16;
    }
    while i < count {
        // SAFETY: `i < count`; copies 2 bytes per channel.
        unsafe {
            std::ptr::copy_nonoverlapping(l.add(i * 2), dst.add(i * 4), 2);
            std::ptr::copy_nonoverlapping(r.add(i * 2), dst.add(i * 4 + 2), 2);
        }
        i += 1;
    }
}

/// Scalar audio interleave / packed copy helper.
///
/// # Safety
/// Same invariants as [`bs_rust_interleave_audio`].
pub(crate) unsafe fn interleave_audio_scalar(
    planes: *const *const u8,
    offset: usize,
    count: usize,
    channels: usize,
    sample_bytes: usize,
    is_planar: bool,
    dst: *mut u8,
) {
    if count == 0 || channels == 0 || sample_bytes == 0 || planes.is_null() || dst.is_null() {
        return;
    }
    let Some(stride) = channels.checked_mul(sample_bytes) else {
        return;
    };
    let Some(total_frames) = offset.checked_add(count) else {
        return;
    };
    let Some(dst_bytes) = count.checked_mul(stride) else {
        return;
    };
    let max_offset = isize::MAX.cast_unsigned();
    if dst_bytes > max_offset {
        return;
    }
    if !is_planar || channels == 1 {
        let Some(src_end) = total_frames.checked_mul(stride) else {
            return;
        };
        if src_end > max_offset {
            return;
        }
        // SAFETY: `planes[0]` holds at least `(offset + count) * stride` readable bytes;
        // `dst` holds at least `count * stride` writable bytes.
        unsafe {
            let p0 = *planes;
            if p0.is_null() {
                return;
            }
            let src = p0.add(offset * stride);
            std::ptr::copy_nonoverlapping(src, dst, dst_bytes);
        }
        return;
    }

    let Some(plane_end) = total_frames.checked_mul(sample_bytes) else {
        return;
    };
    if plane_end > max_offset {
        return;
    }

    if channels == 2 && sample_bytes == 4 {
        // SAFETY: `planes[0]` and `planes[1]` each hold `(offset + count) * 4` readable bytes.
        unsafe {
            let p0 = *planes;
            let p1 = *planes.add(1);
            if p0.is_null() || p1.is_null() {
                return;
            }
            let l = p0.add(offset * 4);
            let r = p1.add(offset * 4);
            for i in 0..count {
                std::ptr::copy_nonoverlapping(l.add(i * 4), dst.add(i * 8), 4);
                std::ptr::copy_nonoverlapping(r.add(i * 4), dst.add(i * 8 + 4), 4);
            }
        }
        return;
    }

    if channels == 2 && sample_bytes == 2 {
        // SAFETY: `planes[0]` and `planes[1]` each hold `(offset + count) * 2` readable bytes.
        unsafe {
            let p0 = *planes;
            let p1 = *planes.add(1);
            if p0.is_null() || p1.is_null() {
                return;
            }
            let l = p0.add(offset * 2);
            let r = p1.add(offset * 2);
            for i in 0..count {
                std::ptr::copy_nonoverlapping(l.add(i * 2), dst.add(i * 4), 2);
                std::ptr::copy_nonoverlapping(r.add(i * 2), dst.add(i * 4 + 2), 2);
            }
        }
        return;
    }

    for ch in 0..channels {
        // SAFETY: `ch < channels` guaranteed by caller contract.
        if unsafe { (*planes.add(ch)).is_null() } {
            return;
        }
    }

    for i in 0..count {
        for ch in 0..channels {
            // SAFETY: `ch < channels`, `planes[ch]` has `(offset + count) * sample_bytes` readable
            // bytes, and `dst` has `count * channels * sample_bytes` writable bytes.
            unsafe {
                let src = (*planes.add(ch)).add((offset + i) * sample_bytes);
                let out = dst.add((i * channels + ch) * sample_bytes);
                std::ptr::copy_nonoverlapping(src, out, sample_bytes);
            }
        }
    }
}

/// Interleaves planar audio or copies packed audio from `planes` starting at sample `offset`
/// into `dst` (zero-copy input).
///
/// # Safety
/// - If `is_planar != 0`, `planes` must point to at least `channels` valid channel buffers,
///   each containing at least `(offset + count) * sample_bytes` readable bytes.
/// - If `is_planar == 0`, `planes[0]` must contain at least `(offset + count) * channels * sample_bytes`
///   readable bytes.
/// - `dst` must point to at least `count * channels * sample_bytes` writable bytes, non-overlapping
///   with the source planes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bs_rust_interleave_audio(
    planes: *const *const u8,
    offset: usize,
    count: usize,
    channels: usize,
    sample_bytes: usize,
    is_planar: c_int,
    dst: *mut u8,
) {
    if count == 0 || channels == 0 || sample_bytes == 0 || planes.is_null() || dst.is_null() {
        return;
    }
    let max_offset = isize::MAX.cast_unsigned();
    let Some(total_frames) = offset.checked_add(count) else {
        return;
    };
    let Some(stride) = channels.checked_mul(sample_bytes) else {
        return;
    };
    if count.checked_mul(stride).is_none_or(|b| b > max_offset) {
        return;
    }

    #[cfg(target_arch = "x86_64")]
    if is_planar != 0
        && channels == 2
        && total_frames
            .checked_mul(sample_bytes)
            .is_some_and(|b| b <= max_offset)
        && std::is_x86_feature_detected!("avx2")
    {
        if sample_bytes == 4 {
            // SAFETY: AVX2 verified; `planes[0..2]` and `dst` meet caller bounds.
            unsafe {
                let p0 = *planes;
                let p1 = *planes.add(1);
                if p0.is_null() || p1.is_null() {
                    return;
                }
                let l = p0.add(offset * 4);
                let r = p1.add(offset * 4);
                interleave_stereo_u32_avx2(l, r, dst, count);
            }
            return;
        }
        if sample_bytes == 2 {
            // SAFETY: AVX2 verified; `planes[0..2]` and `dst` meet caller bounds.
            unsafe {
                let p0 = *planes;
                let p1 = *planes.add(1);
                if p0.is_null() || p1.is_null() {
                    return;
                }
                let l = p0.add(offset * 2);
                let r = p1.add(offset * 2);
                interleave_stereo_u16_avx2(l, r, dst, count);
            }
            return;
        }
    }

    // SAFETY: Caller upholds all pointer and length invariants.
    unsafe {
        interleave_audio_scalar(
            planes,
            offset,
            count,
            channels,
            sample_bytes,
            is_planar != 0,
            dst,
        );
    }
}
