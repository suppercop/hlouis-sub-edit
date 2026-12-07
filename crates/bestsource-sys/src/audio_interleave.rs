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

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[allow(clippy::cast_ptr_alignment)]
unsafe fn interleave_8ch_u32_avx2(c: [*const u8; 8], dst: *mut u8, count: usize) {
    use std::arch::x86_64::{
        __m256i, _mm256_loadu_si256, _mm256_permute2x128_si256, _mm256_storeu_si256,
        _mm256_unpackhi_epi32, _mm256_unpackhi_epi64, _mm256_unpacklo_epi32, _mm256_unpacklo_epi64,
    };

    let mut i = 0usize;
    while i + 8 <= count {
        // SAFETY: `i + 8 <= count`, so 32 bytes are readable from `c[ch] + i * 4`,
        // and 256 bytes are writable to `dst + i * 32`.
        unsafe {
            let v0 = _mm256_loadu_si256(c[0].add(i * 4).cast::<__m256i>());
            let v1 = _mm256_loadu_si256(c[1].add(i * 4).cast::<__m256i>());
            let v2 = _mm256_loadu_si256(c[2].add(i * 4).cast::<__m256i>());
            let v3 = _mm256_loadu_si256(c[3].add(i * 4).cast::<__m256i>());
            let v4 = _mm256_loadu_si256(c[4].add(i * 4).cast::<__m256i>());
            let v5 = _mm256_loadu_si256(c[5].add(i * 4).cast::<__m256i>());
            let v6 = _mm256_loadu_si256(c[6].add(i * 4).cast::<__m256i>());
            let v7 = _mm256_loadu_si256(c[7].add(i * 4).cast::<__m256i>());

            let t0 = _mm256_unpacklo_epi32(v0, v1);
            let t1 = _mm256_unpackhi_epi32(v0, v1);
            let t2 = _mm256_unpacklo_epi32(v2, v3);
            let t3 = _mm256_unpackhi_epi32(v2, v3);
            let t4 = _mm256_unpacklo_epi32(v4, v5);
            let t5 = _mm256_unpackhi_epi32(v4, v5);
            let t6 = _mm256_unpacklo_epi32(v6, v7);
            let t7 = _mm256_unpackhi_epi32(v6, v7);

            let p0 = _mm256_unpacklo_epi64(t0, t2);
            let p1 = _mm256_unpackhi_epi64(t0, t2);
            let p2 = _mm256_unpacklo_epi64(t1, t3);
            let p3 = _mm256_unpackhi_epi64(t1, t3);
            let q0 = _mm256_unpacklo_epi64(t4, t6);
            let q1 = _mm256_unpackhi_epi64(t4, t6);
            let q2 = _mm256_unpacklo_epi64(t5, t7);
            let q3 = _mm256_unpackhi_epi64(t5, t7);

            let out0 = _mm256_permute2x128_si256::<0x20>(p0, q0);
            let out1 = _mm256_permute2x128_si256::<0x20>(p1, q1);
            let out2 = _mm256_permute2x128_si256::<0x20>(p2, q2);
            let out3 = _mm256_permute2x128_si256::<0x20>(p3, q3);
            let out4 = _mm256_permute2x128_si256::<0x31>(p0, q0);
            let out5 = _mm256_permute2x128_si256::<0x31>(p1, q1);
            let out6 = _mm256_permute2x128_si256::<0x31>(p2, q2);
            let out7 = _mm256_permute2x128_si256::<0x31>(p3, q3);

            let base = dst.add(i * 32);
            _mm256_storeu_si256(base.cast::<__m256i>(), out0);
            _mm256_storeu_si256(base.add(32).cast::<__m256i>(), out1);
            _mm256_storeu_si256(base.add(64).cast::<__m256i>(), out2);
            _mm256_storeu_si256(base.add(96).cast::<__m256i>(), out3);
            _mm256_storeu_si256(base.add(128).cast::<__m256i>(), out4);
            _mm256_storeu_si256(base.add(160).cast::<__m256i>(), out5);
            _mm256_storeu_si256(base.add(192).cast::<__m256i>(), out6);
            _mm256_storeu_si256(base.add(224).cast::<__m256i>(), out7);
        }
        i += 8;
    }
    while i < count {
        // SAFETY: `i < count`; copies 4 bytes per channel.
        unsafe {
            let out = dst.add(i * 32);
            for (ch, &ptr) in c.iter().enumerate() {
                std::ptr::copy_nonoverlapping(ptr.add(i * 4), out.add(ch * 4), 4);
            }
        }
        i += 1;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[allow(clippy::cast_ptr_alignment)]
unsafe fn interleave_8ch_u16_avx2(c: [*const u8; 8], dst: *mut u8, count: usize) {
    use std::arch::x86_64::{
        __m256i, _mm256_loadu_si256, _mm256_permute2x128_si256, _mm256_storeu_si256,
        _mm256_unpackhi_epi16, _mm256_unpackhi_epi32, _mm256_unpackhi_epi64, _mm256_unpacklo_epi16,
        _mm256_unpacklo_epi32, _mm256_unpacklo_epi64,
    };

    let mut i = 0usize;
    while i + 16 <= count {
        // SAFETY: `i + 16 <= count`, so 32 bytes are readable from `c[ch] + i * 2`,
        // and 256 bytes are writable to `dst + i * 16`.
        unsafe {
            let v0 = _mm256_loadu_si256(c[0].add(i * 2).cast::<__m256i>());
            let v1 = _mm256_loadu_si256(c[1].add(i * 2).cast::<__m256i>());
            let v2 = _mm256_loadu_si256(c[2].add(i * 2).cast::<__m256i>());
            let v3 = _mm256_loadu_si256(c[3].add(i * 2).cast::<__m256i>());
            let v4 = _mm256_loadu_si256(c[4].add(i * 2).cast::<__m256i>());
            let v5 = _mm256_loadu_si256(c[5].add(i * 2).cast::<__m256i>());
            let v6 = _mm256_loadu_si256(c[6].add(i * 2).cast::<__m256i>());
            let v7 = _mm256_loadu_si256(c[7].add(i * 2).cast::<__m256i>());

            let t0 = _mm256_unpacklo_epi16(v0, v1);
            let t1 = _mm256_unpackhi_epi16(v0, v1);
            let t2 = _mm256_unpacklo_epi16(v2, v3);
            let t3 = _mm256_unpackhi_epi16(v2, v3);
            let t4 = _mm256_unpacklo_epi16(v4, v5);
            let t5 = _mm256_unpackhi_epi16(v4, v5);
            let t6 = _mm256_unpacklo_epi16(v6, v7);
            let t7 = _mm256_unpackhi_epi16(v6, v7);

            let p0 = _mm256_unpacklo_epi32(t0, t2);
            let p1 = _mm256_unpackhi_epi32(t0, t2);
            let p2 = _mm256_unpacklo_epi32(t1, t3);
            let p3 = _mm256_unpackhi_epi32(t1, t3);
            let q0 = _mm256_unpacklo_epi32(t4, t6);
            let q1 = _mm256_unpackhi_epi32(t4, t6);
            let q2 = _mm256_unpacklo_epi32(t5, t7);
            let q3 = _mm256_unpackhi_epi32(t5, t7);

            let w0 = _mm256_unpacklo_epi64(p0, q0);
            let w1 = _mm256_unpackhi_epi64(p0, q0);
            let w2 = _mm256_unpacklo_epi64(p1, q1);
            let w3 = _mm256_unpackhi_epi64(p1, q1);
            let w4 = _mm256_unpacklo_epi64(p2, q2);
            let w5 = _mm256_unpackhi_epi64(p2, q2);
            let w6 = _mm256_unpacklo_epi64(p3, q3);
            let w7 = _mm256_unpackhi_epi64(p3, q3);

            let z0 = _mm256_permute2x128_si256::<0x20>(w0, w1);
            let z1 = _mm256_permute2x128_si256::<0x20>(w2, w3);
            let z2 = _mm256_permute2x128_si256::<0x20>(w4, w5);
            let z3 = _mm256_permute2x128_si256::<0x20>(w6, w7);
            let z4 = _mm256_permute2x128_si256::<0x31>(w0, w1);
            let z5 = _mm256_permute2x128_si256::<0x31>(w2, w3);
            let z6 = _mm256_permute2x128_si256::<0x31>(w4, w5);
            let z7 = _mm256_permute2x128_si256::<0x31>(w6, w7);

            let base = dst.add(i * 16);
            _mm256_storeu_si256(base.cast::<__m256i>(), z0);
            _mm256_storeu_si256(base.add(32).cast::<__m256i>(), z1);
            _mm256_storeu_si256(base.add(64).cast::<__m256i>(), z2);
            _mm256_storeu_si256(base.add(96).cast::<__m256i>(), z3);
            _mm256_storeu_si256(base.add(128).cast::<__m256i>(), z4);
            _mm256_storeu_si256(base.add(160).cast::<__m256i>(), z5);
            _mm256_storeu_si256(base.add(192).cast::<__m256i>(), z6);
            _mm256_storeu_si256(base.add(224).cast::<__m256i>(), z7);
        }
        i += 16;
    }
    while i < count {
        // SAFETY: `i < count`; copies 2 bytes per channel.
        unsafe {
            let out = dst.add(i * 16);
            for (ch, &ptr) in c.iter().enumerate() {
                std::ptr::copy_nonoverlapping(ptr.add(i * 2), out.add(ch * 2), 2);
            }
        }
        i += 1;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[allow(clippy::cast_ptr_alignment)]
unsafe fn interleave_6ch_u32_avx2(c: [*const u8; 6], dst: *mut u8, count: usize) {
    use std::arch::x86_64::{
        __m128i, __m256i, _mm_storel_epi64, _mm_storeu_si128, _mm256_castsi256_si128,
        _mm256_extracti128_si256, _mm256_loadu_si256, _mm256_permute2x128_si256,
        _mm256_setzero_si256, _mm256_unpackhi_epi32, _mm256_unpackhi_epi64, _mm256_unpacklo_epi32,
        _mm256_unpacklo_epi64,
    };

    let mut i = 0usize;
    let zero = _mm256_setzero_si256();
    while i + 8 <= count {
        // SAFETY: `i + 8 <= count`, so 32 bytes are readable from `c[ch] + i * 4`,
        // and 192 bytes are writable to `dst + i * 24`.
        unsafe {
            let v0 = _mm256_loadu_si256(c[0].add(i * 4).cast::<__m256i>());
            let v1 = _mm256_loadu_si256(c[1].add(i * 4).cast::<__m256i>());
            let v2 = _mm256_loadu_si256(c[2].add(i * 4).cast::<__m256i>());
            let v3 = _mm256_loadu_si256(c[3].add(i * 4).cast::<__m256i>());
            let v4 = _mm256_loadu_si256(c[4].add(i * 4).cast::<__m256i>());
            let v5 = _mm256_loadu_si256(c[5].add(i * 4).cast::<__m256i>());

            let t0 = _mm256_unpacklo_epi32(v0, v1);
            let t1 = _mm256_unpackhi_epi32(v0, v1);
            let t2 = _mm256_unpacklo_epi32(v2, v3);
            let t3 = _mm256_unpackhi_epi32(v2, v3);
            let t4 = _mm256_unpacklo_epi32(v4, v5);
            let t5 = _mm256_unpackhi_epi32(v4, v5);

            let p0 = _mm256_unpacklo_epi64(t0, t2);
            let p1 = _mm256_unpackhi_epi64(t0, t2);
            let p2 = _mm256_unpacklo_epi64(t1, t3);
            let p3 = _mm256_unpackhi_epi64(t1, t3);
            let q0 = _mm256_unpacklo_epi64(t4, zero);
            let q1 = _mm256_unpackhi_epi64(t4, zero);
            let q2 = _mm256_unpacklo_epi64(t5, zero);
            let q3 = _mm256_unpackhi_epi64(t5, zero);

            let out = [
                _mm256_permute2x128_si256::<0x20>(p0, q0),
                _mm256_permute2x128_si256::<0x20>(p1, q1),
                _mm256_permute2x128_si256::<0x20>(p2, q2),
                _mm256_permute2x128_si256::<0x20>(p3, q3),
                _mm256_permute2x128_si256::<0x31>(p0, q0),
                _mm256_permute2x128_si256::<0x31>(p1, q1),
                _mm256_permute2x128_si256::<0x31>(p2, q2),
                _mm256_permute2x128_si256::<0x31>(p3, q3),
            ];
            let base = dst.add(i * 24);
            for (f, row) in out.into_iter().enumerate() {
                let row_ptr = base.add(f * 24);
                _mm_storeu_si128(row_ptr.cast::<__m128i>(), _mm256_castsi256_si128(row));
                _mm_storel_epi64(
                    row_ptr.add(16).cast::<__m128i>(),
                    _mm256_extracti128_si256::<1>(row),
                );
            }
        }
        i += 8;
    }
    while i < count {
        // SAFETY: `i < count`; copies 4 bytes per channel.
        unsafe {
            let out = dst.add(i * 24);
            for (ch, &ptr) in c.iter().enumerate() {
                std::ptr::copy_nonoverlapping(ptr.add(i * 4), out.add(ch * 4), 4);
            }
        }
        i += 1;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[allow(clippy::cast_ptr_alignment)]
unsafe fn interleave_6ch_u16_avx2(c: [*const u8; 6], dst: *mut u8, count: usize) {
    use std::arch::x86_64::{
        __m128i, __m256i, _mm_extract_epi32, _mm_storel_epi64, _mm256_castsi256_si128,
        _mm256_extracti128_si256, _mm256_loadu_si256, _mm256_setzero_si256, _mm256_unpackhi_epi16,
        _mm256_unpackhi_epi32, _mm256_unpackhi_epi64, _mm256_unpacklo_epi16, _mm256_unpacklo_epi32,
        _mm256_unpacklo_epi64,
    };

    let mut i = 0usize;
    let zero = _mm256_setzero_si256();
    while i + 16 <= count {
        // SAFETY: `i + 16 <= count`, so 32 bytes are readable from `c[ch] + i * 2`,
        // and 192 bytes are writable to `dst + i * 12`.
        unsafe {
            let v0 = _mm256_loadu_si256(c[0].add(i * 2).cast::<__m256i>());
            let v1 = _mm256_loadu_si256(c[1].add(i * 2).cast::<__m256i>());
            let v2 = _mm256_loadu_si256(c[2].add(i * 2).cast::<__m256i>());
            let v3 = _mm256_loadu_si256(c[3].add(i * 2).cast::<__m256i>());
            let v4 = _mm256_loadu_si256(c[4].add(i * 2).cast::<__m256i>());
            let v5 = _mm256_loadu_si256(c[5].add(i * 2).cast::<__m256i>());

            let t0 = _mm256_unpacklo_epi16(v0, v1);
            let t1 = _mm256_unpackhi_epi16(v0, v1);
            let t2 = _mm256_unpacklo_epi16(v2, v3);
            let t3 = _mm256_unpackhi_epi16(v2, v3);
            let t4 = _mm256_unpacklo_epi16(v4, v5);
            let t5 = _mm256_unpackhi_epi16(v4, v5);

            let p0 = _mm256_unpacklo_epi32(t0, t2);
            let p1 = _mm256_unpackhi_epi32(t0, t2);
            let p2 = _mm256_unpacklo_epi32(t1, t3);
            let p3 = _mm256_unpackhi_epi32(t1, t3);
            let q0 = _mm256_unpacklo_epi32(t4, zero);
            let q1 = _mm256_unpackhi_epi32(t4, zero);
            let q2 = _mm256_unpacklo_epi32(t5, zero);
            let q3 = _mm256_unpackhi_epi32(t5, zero);

            let w = [
                _mm256_unpacklo_epi64(p0, q0),
                _mm256_unpackhi_epi64(p0, q0),
                _mm256_unpacklo_epi64(p1, q1),
                _mm256_unpackhi_epi64(p1, q1),
                _mm256_unpacklo_epi64(p2, q2),
                _mm256_unpackhi_epi64(p2, q2),
                _mm256_unpacklo_epi64(p3, q3),
                _mm256_unpackhi_epi64(p3, q3),
            ];
            let base = dst.add(i * 12);
            for (f, pair) in w.into_iter().enumerate() {
                let lo = _mm256_castsi256_si128(pair);
                let hi = _mm256_extracti128_si256::<1>(pair);
                let lo_ptr = base.add(f * 12);
                _mm_storel_epi64(lo_ptr.cast::<__m128i>(), lo);
                lo_ptr
                    .add(8)
                    .cast::<i32>()
                    .write_unaligned(_mm_extract_epi32::<2>(lo));
                let hi_ptr = base.add((f + 8) * 12);
                _mm_storel_epi64(hi_ptr.cast::<__m128i>(), hi);
                hi_ptr
                    .add(8)
                    .cast::<i32>()
                    .write_unaligned(_mm_extract_epi32::<2>(hi));
            }
        }
        i += 16;
    }
    while i < count {
        // SAFETY: `i < count`; copies 2 bytes per channel.
        unsafe {
            let out = dst.add(i * 12);
            for (ch, &ptr) in c.iter().enumerate() {
                std::ptr::copy_nonoverlapping(ptr.add(i * 2), out.add(ch * 2), 2);
            }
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

    let start_off = offset * sample_bytes;
    let mut hoisted = [std::ptr::null::<u8>(); 32];
    if channels <= hoisted.len() {
        for (ch, slot) in hoisted.iter_mut().take(channels).enumerate() {
            // SAFETY: `ch < channels` guaranteed by caller contract.
            let p = unsafe { *planes.add(ch) };
            if p.is_null() {
                return;
            }
            // SAFETY: `start_off <= plane_end <= isize::MAX`.
            *slot = unsafe { p.add(start_off) };
        }
        let ch_ptrs = &hoisted[..channels];
        for i in 0..count {
            let frame_src_off = i * sample_bytes;
            let frame_dst_off = i * stride;
            for (ch, &base) in ch_ptrs.iter().enumerate() {
                // SAFETY: `base` points to `count * sample_bytes` readable bytes and `dst`
                // has `count * channels * sample_bytes` writable bytes.
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        base.add(frame_src_off),
                        dst.add(frame_dst_off + ch * sample_bytes),
                        sample_bytes,
                    );
                }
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
        && matches!(channels, 2 | 6 | 8)
        && matches!(sample_bytes, 2 | 4)
        && total_frames
            .checked_mul(sample_bytes)
            .is_some_and(|b| b <= max_offset)
        && std::is_x86_feature_detected!("avx2")
    {
        let start_off = offset * sample_bytes;
        if channels == 2 {
            // SAFETY: AVX2 verified; `planes[0..2]` and `dst` meet caller bounds.
            unsafe {
                let p0 = *planes;
                let p1 = *planes.add(1);
                if p0.is_null() || p1.is_null() {
                    return;
                }
                let l = p0.add(start_off);
                let r = p1.add(start_off);
                if sample_bytes == 4 {
                    interleave_stereo_u32_avx2(l, r, dst, count);
                } else {
                    interleave_stereo_u16_avx2(l, r, dst, count);
                }
            }
            return;
        }
        if channels == 6 {
            // SAFETY: AVX2 verified; `planes[0..6]` and `dst` meet caller bounds.
            unsafe {
                let mut ch = [std::ptr::null::<u8>(); 6];
                for (idx, slot) in ch.iter_mut().enumerate() {
                    let p = *planes.add(idx);
                    if p.is_null() {
                        return;
                    }
                    *slot = p.add(start_off);
                }
                if sample_bytes == 4 {
                    interleave_6ch_u32_avx2(ch, dst, count);
                } else {
                    interleave_6ch_u16_avx2(ch, dst, count);
                }
            }
            return;
        }
        // SAFETY: `channels == 8`; AVX2 verified and `planes[0..8]` + `dst` meet caller bounds.
        unsafe {
            let mut ch = [std::ptr::null::<u8>(); 8];
            for (idx, slot) in ch.iter_mut().enumerate() {
                let p = *planes.add(idx);
                if p.is_null() {
                    return;
                }
                *slot = p.add(start_off);
            }
            if sample_bytes == 4 {
                interleave_8ch_u32_avx2(ch, dst, count);
            } else {
                interleave_8ch_u16_avx2(ch, dst, count);
            }
        }
        return;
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
