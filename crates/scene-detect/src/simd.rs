//! Explicit x86-64 SSE2 / SSSE3 / SSE4.1 / AVX2 SIMD kernels with runtime dispatch and safe
//! scalar fallbacks for non-x86-64 targets.
//!
//! All `unsafe` intrinsics in `scene-detect` are isolated to this single module.

#![allow(unsafe_code)]

#[cfg(target_arch = "x86_64")]
use std::arch::x86_64::{
    __m128i, _mm_add_epi16, _mm_add_epi32, _mm_add_epi64, _mm_cvtsi32_si128, _mm_cvtsi128_si32,
    _mm_cvtsi128_si64, _mm_hadd_epi32, _mm_loadl_epi64, _mm_loadu_si128, _mm_madd_epi16,
    _mm_maddubs_epi16, _mm_min_epu16, _mm_packs_epi32, _mm_packus_epi16, _mm_sad_epu8,
    _mm_set1_epi8, _mm_set1_epi16, _mm_set1_epi32, _mm_setzero_si128, _mm_srl_epi16,
    _mm_srli_epi32, _mm_srli_si128, _mm_storel_epi64, _mm256_add_epi16, _mm256_add_epi32,
    _mm256_add_epi64, _mm256_castsi256_si128, _mm256_extracti128_si256, _mm256_hadd_epi32,
    _mm256_loadu_si256, _mm256_madd_epi16, _mm256_maddubs_epi16, _mm256_min_epu16,
    _mm256_permute4x64_epi64, _mm256_sad_epu8, _mm256_set1_epi8, _mm256_set1_epi16,
    _mm256_set1_epi32, _mm256_setzero_si256, _mm256_srl_epi16, _mm256_srli_epi32,
};

/// Detected SIMD level cached at frame entry (avoids per-row feature checks).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SimdLevel {
    #[cfg(any(not(target_arch = "x86_64"), test))]
    Scalar,
    #[cfg(target_arch = "x86_64")]
    Sse2,
    #[cfg(target_arch = "x86_64")]
    Sse41,
    #[cfg(target_arch = "x86_64")]
    Avx2,
}

#[inline]
pub(crate) fn detect_simd_level() -> SimdLevel {
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx2") {
            return SimdLevel::Avx2;
        }
        if std::arch::is_x86_feature_detected!("sse4.1")
            && std::arch::is_x86_feature_detected!("ssse3")
        {
            return SimdLevel::Sse41;
        }
        SimdLevel::Sse2
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        SimdLevel::Scalar
    }
}

/// Computes `sum(|a[i] - b[i]|)` over `a.len().min(b.len())` bytes using the best available SIMD
/// instruction set (`vpsadbw` on AVX2, `psadbw` on SSE2, scalar fallback elsewhere).
#[inline]
pub(crate) fn row_sad_u8(a: &[u8], b: &[u8], level: SimdLevel) -> u64 {
    let n = a.len().min(b.len());
    #[cfg(target_arch = "x86_64")]
    {
        match level {
            SimdLevel::Avx2 => {
                // SAFETY: `level == SimdLevel::Avx2` guarantees AVX2 is supported on this CPU,
                // and both slices have length >= `n`.
                unsafe { row_sad_u8_avx2(a.as_ptr(), b.as_ptr(), n) }
            }
            SimdLevel::Sse41 | SimdLevel::Sse2 => {
                // SAFETY: SSE2 is guaranteed on all x86_64 CPUs, and both slices have length >= `n`.
                unsafe { row_sad_u8_sse2(a.as_ptr(), b.as_ptr(), n) }
            }
            #[cfg(test)]
            SimdLevel::Scalar => row_sad_u8_scalar(&a[..n], &b[..n]),
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        let _ = level;
        row_sad_u8_scalar(&a[..n], &b[..n])
    }
}

#[cfg(any(not(target_arch = "x86_64"), test))]
#[inline]
fn row_sad_u8_scalar(a: &[u8], b: &[u8]) -> u64 {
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

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
#[inline]
#[allow(clippy::cast_sign_loss)]
unsafe fn hsum_epi64_sse2(v: __m128i) -> u64 {
    let hi = _mm_srli_si128::<8>(v);
    let sum = _mm_add_epi64(v, hi);
    _mm_cvtsi128_si64(sum) as u64
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn row_sad_u8_sse2(a: *const u8, b: *const u8, n: usize) -> u64 {
    let mut acc0 = _mm_setzero_si128();
    let mut acc1 = _mm_setzero_si128();
    let mut i = 0usize;

    while i + 32 <= n {
        // SAFETY: `i + 32 <= n`, so both 16-byte unaligned loads are in bounds.
        unsafe {
            let va0 = _mm_loadu_si128(a.add(i).cast());
            let vb0 = _mm_loadu_si128(b.add(i).cast());
            let va1 = _mm_loadu_si128(a.add(i + 16).cast());
            let vb1 = _mm_loadu_si128(b.add(i + 16).cast());
            acc0 = _mm_add_epi64(acc0, _mm_sad_epu8(va0, vb0));
            acc1 = _mm_add_epi64(acc1, _mm_sad_epu8(va1, vb1));
        }
        i += 32;
    }
    if i + 16 <= n {
        // SAFETY: `i + 16 <= n`.
        unsafe {
            let va = _mm_loadu_si128(a.add(i).cast());
            let vb = _mm_loadu_si128(b.add(i).cast());
            acc0 = _mm_add_epi64(acc0, _mm_sad_epu8(va, vb));
        }
        i += 16;
    }

    let mut total = unsafe { hsum_epi64_sse2(_mm_add_epi64(acc0, acc1)) };
    while i < n {
        // SAFETY: `i < n`.
        unsafe {
            total += u64::from((*a.add(i)).abs_diff(*b.add(i)));
        }
        i += 1;
    }
    total
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn row_sad_u8_avx2(a: *const u8, b: *const u8, n: usize) -> u64 {
    let mut acc0 = _mm256_setzero_si256();
    let mut acc1 = _mm256_setzero_si256();
    let mut i = 0usize;

    while i + 64 <= n {
        // SAFETY: `i + 64 <= n`, so all 32-byte unaligned loads are in bounds.
        unsafe {
            let va0 = _mm256_loadu_si256(a.add(i).cast());
            let vb0 = _mm256_loadu_si256(b.add(i).cast());
            let va1 = _mm256_loadu_si256(a.add(i + 32).cast());
            let vb1 = _mm256_loadu_si256(b.add(i + 32).cast());
            acc0 = _mm256_add_epi64(acc0, _mm256_sad_epu8(va0, vb0));
            acc1 = _mm256_add_epi64(acc1, _mm256_sad_epu8(va1, vb1));
        }
        i += 64;
    }
    if i + 32 <= n {
        // SAFETY: `i + 32 <= n`.
        unsafe {
            let va = _mm256_loadu_si256(a.add(i).cast());
            let vb = _mm256_loadu_si256(b.add(i).cast());
            acc0 = _mm256_add_epi64(acc0, _mm256_sad_epu8(va, vb));
        }
        i += 32;
    }

    let sum256 = _mm256_add_epi64(acc0, acc1);
    let mut sum128 = _mm_add_epi64(
        _mm256_castsi256_si128(sum256),
        _mm256_extracti128_si256::<1>(sum256),
    );
    if i + 16 <= n {
        // SAFETY: `i + 16 <= n`.
        unsafe {
            let va = _mm_loadu_si128(a.add(i).cast());
            let vb = _mm_loadu_si128(b.add(i).cast());
            sum128 = _mm_add_epi64(sum128, _mm_sad_epu8(va, vb));
        }
        i += 16;
    }

    let mut total = unsafe { hsum_epi64_sse2(sum128) };
    while i < n {
        // SAFETY: `i < n`.
        unsafe {
            total += u64::from((*a.add(i)).abs_diff(*b.add(i)));
        }
        i += 1;
    }
    total
}

/// 4×4 box-filter downscale for 4 source `u8` rows (`r0..=r3`, each length `>= out_row.len() * 4`)
/// into `out_row`, computing `((sum_16 + 8) >> 4) as u8` bit-identically to the scalar reference.
#[inline]
pub(crate) fn downscale_4x4_row_u8(
    r0: &[u8],
    r1: &[u8],
    r2: &[u8],
    r3: &[u8],
    out_row: &mut [u8],
    level: SimdLevel,
) {
    let out_len = out_row.len();
    let src_req = out_len * 4;
    debug_assert!(
        r0.len() >= src_req && r1.len() >= src_req && r2.len() >= src_req && r3.len() >= src_req
    );
    if r0.len() < src_req || r1.len() < src_req || r2.len() < src_req || r3.len() < src_req {
        return;
    }

    #[cfg(target_arch = "x86_64")]
    match level {
        SimdLevel::Avx2 => {
            // SAFETY: AVX2 is detected and all input slices have length >= `out_len * 4`.
            unsafe {
                downscale_4x4_row_u8_avx2(
                    r0.as_ptr(),
                    r1.as_ptr(),
                    r2.as_ptr(),
                    r3.as_ptr(),
                    out_row.as_mut_ptr(),
                    out_len,
                );
            }
            return;
        }
        SimdLevel::Sse41 => {
            // SAFETY: SSSE3+SSE4.1 is detected and all input slices have length >= `out_len * 4`.
            unsafe {
                downscale_4x4_row_u8_ssse3(
                    r0.as_ptr(),
                    r1.as_ptr(),
                    r2.as_ptr(),
                    r3.as_ptr(),
                    out_row.as_mut_ptr(),
                    out_len,
                );
            }
            return;
        }
        SimdLevel::Sse2 => {}
        #[cfg(test)]
        SimdLevel::Scalar => {}
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = level;
    downscale_4x4_row_u8_scalar(
        &r0[..src_req],
        &r1[..src_req],
        &r2[..src_req],
        &r3[..src_req],
        out_row,
    );
}

#[inline]
fn downscale_4x4_row_u8_scalar(r0: &[u8], r1: &[u8], r2: &[u8], r3: &[u8], out_row: &mut [u8]) {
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

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "ssse3")]
unsafe fn downscale_4x4_row_u8_ssse3(
    r0: *const u8,
    r1: *const u8,
    r2: *const u8,
    r3: *const u8,
    out: *mut u8,
    out_len: usize,
) {
    let ones_i8 = _mm_set1_epi8(1);
    let ones_i16 = _mm_set1_epi16(1);
    let round8 = _mm_set1_epi32(8);
    let mut dx = 0usize;

    while dx + 8 <= out_len {
        let sx = dx * 4;
        // SAFETY: `dx + 8 <= out_len` => `sx + 32 <= out_len * 4`, all loads/stores in bounds.
        unsafe {
            let a0 = _mm_maddubs_epi16(_mm_loadu_si128(r0.add(sx).cast()), ones_i8);
            let a1 = _mm_maddubs_epi16(_mm_loadu_si128(r1.add(sx).cast()), ones_i8);
            let a2 = _mm_maddubs_epi16(_mm_loadu_si128(r2.add(sx).cast()), ones_i8);
            let a3 = _mm_maddubs_epi16(_mm_loadu_si128(r3.add(sx).cast()), ones_i8);
            let va = _mm_add_epi16(_mm_add_epi16(a0, a1), _mm_add_epi16(a2, a3));
            let sa = _mm_srli_epi32(_mm_add_epi32(_mm_madd_epi16(va, ones_i16), round8), 4);

            let b0 = _mm_maddubs_epi16(_mm_loadu_si128(r0.add(sx + 16).cast()), ones_i8);
            let b1 = _mm_maddubs_epi16(_mm_loadu_si128(r1.add(sx + 16).cast()), ones_i8);
            let b2 = _mm_maddubs_epi16(_mm_loadu_si128(r2.add(sx + 16).cast()), ones_i8);
            let b3 = _mm_maddubs_epi16(_mm_loadu_si128(r3.add(sx + 16).cast()), ones_i8);
            let vb = _mm_add_epi16(_mm_add_epi16(b0, b1), _mm_add_epi16(b2, b3));
            let sb = _mm_srli_epi32(_mm_add_epi32(_mm_madd_epi16(vb, ones_i16), round8), 4);

            let p16 = _mm_packs_epi32(sa, sb);
            let p8 = _mm_packus_epi16(p16, p16);
            _mm_storel_epi64(out.add(dx).cast(), p8);
        }
        dx += 8;
    }

    while dx < out_len {
        let sx = dx * 4;
        // SAFETY: `dx < out_len` => `sx + 4 <= out_len * 4`.
        unsafe {
            let mut sum = 8u16;
            for k in 0..4 {
                sum += u16::from(*r0.add(sx + k))
                    + u16::from(*r1.add(sx + k))
                    + u16::from(*r2.add(sx + k))
                    + u16::from(*r3.add(sx + k));
            }
            #[allow(clippy::cast_possible_truncation)]
            {
                *out.add(dx) = (sum >> 4) as u8;
            }
        }
        dx += 1;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn downscale_4x4_row_u8_avx2(
    r0: *const u8,
    r1: *const u8,
    r2: *const u8,
    r3: *const u8,
    out: *mut u8,
    out_len: usize,
) {
    let ones_i8 = _mm256_set1_epi8(1);
    let ones_i16 = _mm256_set1_epi16(1);
    let round8 = _mm256_set1_epi32(8);
    let mut dx = 0usize;

    while dx + 8 <= out_len {
        let sx = dx * 4;
        // SAFETY: `dx + 8 <= out_len` => `sx + 32 <= out_len * 4`, all loads/stores in bounds.
        unsafe {
            let s0 = _mm256_maddubs_epi16(_mm256_loadu_si256(r0.add(sx).cast()), ones_i8);
            let s1 = _mm256_maddubs_epi16(_mm256_loadu_si256(r1.add(sx).cast()), ones_i8);
            let s2 = _mm256_maddubs_epi16(_mm256_loadu_si256(r2.add(sx).cast()), ones_i8);
            let s3 = _mm256_maddubs_epi16(_mm256_loadu_si256(r3.add(sx).cast()), ones_i8);
            let v = _mm256_add_epi16(_mm256_add_epi16(s0, s1), _mm256_add_epi16(s2, s3));
            let avg =
                _mm256_srli_epi32(_mm256_add_epi32(_mm256_madd_epi16(v, ones_i16), round8), 4);
            let lo = _mm256_castsi256_si128(avg);
            let hi = _mm256_extracti128_si256::<1>(avg);
            let p16 = _mm_packs_epi32(lo, hi);
            let p8 = _mm_packus_epi16(p16, p16);
            _mm_storel_epi64(out.add(dx).cast(), p8);
        }
        dx += 8;
    }

    while dx < out_len {
        let sx = dx * 4;
        // SAFETY: `dx < out_len` => `sx + 4 <= out_len * 4`.
        unsafe {
            let mut sum = 8u16;
            for k in 0..4 {
                sum += u16::from(*r0.add(sx + k))
                    + u16::from(*r1.add(sx + k))
                    + u16::from(*r2.add(sx + k))
                    + u16::from(*r3.add(sx + k));
            }
            #[allow(clippy::cast_possible_truncation)]
            {
                *out.add(dx) = (sum >> 4) as u8;
            }
        }
        dx += 1;
    }
}

/// 4×4 box-filter downscale for 4 source `u16` rows (`r0..=r3`) with `shift` (`0..=8`) and clamp
/// to `255`, bit-identical to the scalar reference.
#[inline]
pub(crate) fn downscale_4x4_row_u16(
    r0: &[u16],
    r1: &[u16],
    r2: &[u16],
    r3: &[u16],
    shift: u8,
    out_row: &mut [u8],
    level: SimdLevel,
) {
    let out_len = out_row.len();
    let src_req = out_len * 4;
    if r0.len() < src_req || r1.len() < src_req || r2.len() < src_req || r3.len() < src_req {
        return;
    }

    #[cfg(target_arch = "x86_64")]
    match level {
        SimdLevel::Avx2 => {
            // SAFETY: AVX2 is detected and all input slices have length >= `out_len * 4`.
            unsafe {
                downscale_4x4_row_u16_avx2(
                    r0.as_ptr(),
                    r1.as_ptr(),
                    r2.as_ptr(),
                    r3.as_ptr(),
                    shift,
                    out_row.as_mut_ptr(),
                    out_len,
                );
            }
            return;
        }
        SimdLevel::Sse41 => {
            // SAFETY: SSE4.1 is detected and all input slices have length >= `out_len * 4`.
            unsafe {
                downscale_4x4_row_u16_sse41(
                    r0.as_ptr(),
                    r1.as_ptr(),
                    r2.as_ptr(),
                    r3.as_ptr(),
                    shift,
                    out_row.as_mut_ptr(),
                    out_len,
                );
            }
            return;
        }
        SimdLevel::Sse2 => {}
        #[cfg(test)]
        SimdLevel::Scalar => {}
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = level;
    downscale_4x4_row_u16_scalar(
        &r0[..src_req],
        &r1[..src_req],
        &r2[..src_req],
        &r3[..src_req],
        shift,
        out_row,
    );
}

#[inline]
fn downscale_4x4_row_u16_scalar(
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

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse4.1")]
unsafe fn downscale_4x4_row_u16_sse41(
    r0: *const u16,
    r1: *const u16,
    r2: *const u16,
    r3: *const u16,
    shift: u8,
    out: *mut u8,
    out_len: usize,
) {
    let shift_v = _mm_cvtsi32_si128(i32::from(shift));
    let max255 = _mm_set1_epi16(255);
    let ones_i16 = _mm_set1_epi16(1);
    let round8 = _mm_set1_epi32(8);
    let mut dx = 0usize;

    while dx + 4 <= out_len {
        let sx = dx * 4;
        // SAFETY: `dx + 4 <= out_len` => `sx + 16 <= out_len * 4`, all loads/stores in bounds.
        unsafe {
            let a0 = _mm_min_epu16(
                _mm_srl_epi16(_mm_loadu_si128(r0.add(sx).cast()), shift_v),
                max255,
            );
            let a1 = _mm_min_epu16(
                _mm_srl_epi16(_mm_loadu_si128(r1.add(sx).cast()), shift_v),
                max255,
            );
            let a2 = _mm_min_epu16(
                _mm_srl_epi16(_mm_loadu_si128(r2.add(sx).cast()), shift_v),
                max255,
            );
            let a3 = _mm_min_epu16(
                _mm_srl_epi16(_mm_loadu_si128(r3.add(sx).cast()), shift_v),
                max255,
            );
            let va = _mm_add_epi16(_mm_add_epi16(a0, a1), _mm_add_epi16(a2, a3));
            let ha = _mm_madd_epi16(va, ones_i16);

            let b0 = _mm_min_epu16(
                _mm_srl_epi16(_mm_loadu_si128(r0.add(sx + 8).cast()), shift_v),
                max255,
            );
            let b1 = _mm_min_epu16(
                _mm_srl_epi16(_mm_loadu_si128(r1.add(sx + 8).cast()), shift_v),
                max255,
            );
            let b2 = _mm_min_epu16(
                _mm_srl_epi16(_mm_loadu_si128(r2.add(sx + 8).cast()), shift_v),
                max255,
            );
            let b3 = _mm_min_epu16(
                _mm_srl_epi16(_mm_loadu_si128(r3.add(sx + 8).cast()), shift_v),
                max255,
            );
            let vb = _mm_add_epi16(_mm_add_epi16(b0, b1), _mm_add_epi16(b2, b3));
            let hb = _mm_madd_epi16(vb, ones_i16);

            let h4 = _mm_hadd_epi32(ha, hb);
            let avg = _mm_srli_epi32(_mm_add_epi32(h4, round8), 4);
            let p16 = _mm_packs_epi32(avg, avg);
            let p8 = _mm_packus_epi16(p16, p16);
            let packed = _mm_cvtsi128_si32(p8).to_ne_bytes();
            std::ptr::copy_nonoverlapping(packed.as_ptr(), out.add(dx), 4);
        }
        dx += 4;
    }

    while dx < out_len {
        let sx = dx * 4;
        // SAFETY: `dx < out_len` => `sx + 4 <= out_len * 4`.
        unsafe {
            let mut sum = 8u16;
            for k in 0..4 {
                sum += (*r0.add(sx + k) >> shift).min(255)
                    + (*r1.add(sx + k) >> shift).min(255)
                    + (*r2.add(sx + k) >> shift).min(255)
                    + (*r3.add(sx + k) >> shift).min(255);
            }
            #[allow(clippy::cast_possible_truncation)]
            {
                *out.add(dx) = (sum >> 4) as u8;
            }
        }
        dx += 1;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn downscale_4x4_row_u16_avx2(
    r0: *const u16,
    r1: *const u16,
    r2: *const u16,
    r3: *const u16,
    shift: u8,
    out: *mut u8,
    out_len: usize,
) {
    let shift_v = _mm_cvtsi32_si128(i32::from(shift));
    let max255 = _mm256_set1_epi16(255);
    let ones_i16 = _mm256_set1_epi16(1);
    let round8 = _mm256_set1_epi32(8);
    let mut dx = 0usize;

    while dx + 8 <= out_len {
        let sx = dx * 4;
        // SAFETY: `dx + 8 <= out_len` => `sx + 32 <= out_len * 4`, all loads/stores in bounds.
        unsafe {
            let a0 = _mm256_min_epu16(
                _mm256_srl_epi16(_mm256_loadu_si256(r0.add(sx).cast()), shift_v),
                max255,
            );
            let a1 = _mm256_min_epu16(
                _mm256_srl_epi16(_mm256_loadu_si256(r1.add(sx).cast()), shift_v),
                max255,
            );
            let a2 = _mm256_min_epu16(
                _mm256_srl_epi16(_mm256_loadu_si256(r2.add(sx).cast()), shift_v),
                max255,
            );
            let a3 = _mm256_min_epu16(
                _mm256_srl_epi16(_mm256_loadu_si256(r3.add(sx).cast()), shift_v),
                max255,
            );
            let va = _mm256_add_epi16(_mm256_add_epi16(a0, a1), _mm256_add_epi16(a2, a3));
            let ha = _mm256_madd_epi16(va, ones_i16);

            let b0 = _mm256_min_epu16(
                _mm256_srl_epi16(_mm256_loadu_si256(r0.add(sx + 16).cast()), shift_v),
                max255,
            );
            let b1 = _mm256_min_epu16(
                _mm256_srl_epi16(_mm256_loadu_si256(r1.add(sx + 16).cast()), shift_v),
                max255,
            );
            let b2 = _mm256_min_epu16(
                _mm256_srl_epi16(_mm256_loadu_si256(r2.add(sx + 16).cast()), shift_v),
                max255,
            );
            let b3 = _mm256_min_epu16(
                _mm256_srl_epi16(_mm256_loadu_si256(r3.add(sx + 16).cast()), shift_v),
                max255,
            );
            let vb = _mm256_add_epi16(_mm256_add_epi16(b0, b1), _mm256_add_epi16(b2, b3));
            let hb = _mm256_madd_epi16(vb, ones_i16);

            let h4 = _mm256_hadd_epi32(ha, hb);
            let ordered = _mm256_permute4x64_epi64::<0xD8>(h4);
            let avg = _mm256_srli_epi32(_mm256_add_epi32(ordered, round8), 4);
            let lo = _mm256_castsi256_si128(avg);
            let hi = _mm256_extracti128_si256::<1>(avg);
            let p16 = _mm_packs_epi32(lo, hi);
            let p8 = _mm_packus_epi16(p16, p16);
            _mm_storel_epi64(out.add(dx).cast(), p8);
        }
        dx += 8;
    }

    while dx < out_len {
        let sx = dx * 4;
        // SAFETY: `dx < out_len` => `sx + 4 <= out_len * 4`.
        unsafe {
            let mut sum = 8u16;
            for k in 0..4 {
                sum += (*r0.add(sx + k) >> shift).min(255)
                    + (*r1.add(sx + k) >> shift).min(255)
                    + (*r2.add(sx + k) >> shift).min(255)
                    + (*r3.add(sx + k) >> shift).min(255);
            }
            #[allow(clippy::cast_possible_truncation)]
            {
                *out.add(dx) = (sum >> 4) as u8;
            }
        }
        dx += 1;
    }
}

/// Computes `SCXvid` 8×8 intra limit (`sum(|p - mean|) + 512`) over a flat 64-byte block.
#[inline]
pub(crate) fn block_intra_limit_8x8(cur_blk: &[u8; 64]) -> u32 {
    #[cfg(target_arch = "x86_64")]
    {
        // SAFETY: SSE2 is guaranteed on x86_64 and `cur_blk` is 64 bytes.
        unsafe { block_intra_limit_8x8_sse2(cur_blk) }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        let mut sum = 0u16;
        for &p in cur_blk {
            sum += u16::from(p);
        }
        #[allow(clippy::cast_possible_truncation)]
        let mean = ((sum + 32) >> 6) as u8;
        let mut intra_dev = 0u16;
        for &p in cur_blk {
            intra_dev += u16::from(p.abs_diff(mean));
        }
        u32::from(intra_dev) + 512
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
#[inline]
#[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
unsafe fn block_intra_limit_8x8_sse2(cur_blk: &[u8; 64]) -> u32 {
    let ptr = cur_blk.as_ptr();
    let zero = _mm_setzero_si128();
    // SAFETY: `cur_blk` has length 64, so offsets 0, 16, 32, 48 are all in bounds.
    let (v0, v1, v2, v3) = unsafe {
        (
            _mm_loadu_si128(ptr.cast()),
            _mm_loadu_si128(ptr.add(16).cast()),
            _mm_loadu_si128(ptr.add(32).cast()),
            _mm_loadu_si128(ptr.add(48).cast()),
        )
    };
    let s01 = _mm_add_epi64(_mm_sad_epu8(v0, zero), _mm_sad_epu8(v1, zero));
    let s23 = _mm_add_epi64(_mm_sad_epu8(v2, zero), _mm_sad_epu8(v3, zero));
    let sum = unsafe { hsum_epi64_sse2(_mm_add_epi64(s01, s23)) } as u32;
    let mean = ((sum + 32) >> 6) as u8;
    let mean_v = _mm_set1_epi8(mean as i8);
    let d01 = _mm_add_epi64(_mm_sad_epu8(v0, mean_v), _mm_sad_epu8(v1, mean_v));
    let d23 = _mm_add_epi64(_mm_sad_epu8(v2, mean_v), _mm_sad_epu8(v3, mean_v));
    let intra_dev = unsafe { hsum_epi64_sse2(_mm_add_epi64(d01, d23)) } as u32;
    intra_dev + 512
}

/// Computes direct 8×8 block SAD between `cur_blk` and `prev` at `(px0, py0)` with stride `w`.
#[inline]
pub(crate) fn block_sad_8x8(
    cur_blk: &[u8; 64],
    prev: &[u8],
    w: usize,
    px0: usize,
    py0: usize,
) -> u32 {
    let last_end = (py0 + 7) * w + px0 + 8;
    debug_assert!(last_end <= prev.len());
    if last_end > prev.len() {
        return u32::MAX;
    }

    #[cfg(target_arch = "x86_64")]
    {
        // SAFETY: SSE2 is guaranteed on x86_64, `cur_blk` is 64 bytes, and `last_end <= prev.len()`.
        unsafe { block_sad_8x8_sse2(cur_blk.as_ptr(), prev.as_ptr().add(py0 * w + px0), w) }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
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
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
#[inline]
#[allow(clippy::cast_sign_loss)]
unsafe fn block_sad_8x8_sse2(cur_ptr: *const u8, mut prev_ptr: *const u8, w: usize) -> u32 {
    let mut acc = _mm_setzero_si128();
    for r in 0..8usize {
        // SAFETY: `r < 8` => `cur_ptr.add(r * 8)` reads 8 bytes of 64-byte `cur_blk`,
        // and caller verified `(py0 + 7) * w + px0 + 8 <= prev.len()`.
        unsafe {
            let vc = _mm_loadl_epi64(cur_ptr.add(r * 8).cast());
            let vp = _mm_loadl_epi64(prev_ptr.cast());
            acc = _mm_add_epi64(acc, _mm_sad_epu8(vc, vp));
            prev_ptr = prev_ptr.add(w);
        }
    }
    _mm_cvtsi128_si32(acc) as u32
}

#[cfg(all(test, target_arch = "x86_64"))]
mod tests {
    use super::*;

    #[test]
    fn all_simd_tiers_match_scalar_bit_exactly() {
        let mut levels = vec![SimdLevel::Scalar, SimdLevel::Sse2];
        if std::arch::is_x86_feature_detected!("sse4.1")
            && std::arch::is_x86_feature_detected!("ssse3")
        {
            levels.push(SimdLevel::Sse41);
        }
        if std::arch::is_x86_feature_detected!("avx2") {
            levels.push(SimdLevel::Avx2);
        }

        // Test row_sad_u8 across odd and vector-aligned lengths.
        for len in [0usize, 1, 7, 15, 16, 17, 31, 32, 33, 63, 64, 65, 137] {
            #[allow(clippy::cast_possible_truncation)]
            let a: Vec<u8> = (0..len)
                .map(|i| (i.wrapping_mul(37) & 0xFF) as u8)
                .collect();
            #[allow(clippy::cast_possible_truncation)]
            let b: Vec<u8> = (0..len)
                .map(|i| (i.wrapping_mul(83).wrapping_add(19) & 0xFF) as u8)
                .collect();
            let want = row_sad_u8(&a, &b, SimdLevel::Scalar);
            for &lvl in &levels {
                assert_eq!(
                    row_sad_u8(&a, &b, lvl),
                    want,
                    "sad mismatch len={len} lvl={lvl:?}"
                );
            }
        }

        // Test downscale_4x4_row_u8 and downscale_4x4_row_u16 across multiple widths & shifts.
        for out_len in [1usize, 3, 4, 7, 8, 9, 15, 16, 19] {
            let src_len = out_len * 4;
            #[allow(clippy::cast_possible_truncation)]
            let r0: Vec<u8> = (0..src_len)
                .map(|i| (i.wrapping_mul(13) & 0xFF) as u8)
                .collect();
            #[allow(clippy::cast_possible_truncation)]
            let r1: Vec<u8> = (0..src_len)
                .map(|i| (i.wrapping_mul(29) & 0xFF) as u8)
                .collect();
            #[allow(clippy::cast_possible_truncation)]
            let r2: Vec<u8> = (0..src_len)
                .map(|i| (i.wrapping_mul(47) & 0xFF) as u8)
                .collect();
            #[allow(clippy::cast_possible_truncation)]
            let r3: Vec<u8> = (0..src_len)
                .map(|i| (i.wrapping_mul(71) & 0xFF) as u8)
                .collect();
            let mut want_u8 = vec![0u8; out_len];
            downscale_4x4_row_u8(&r0, &r1, &r2, &r3, &mut want_u8, SimdLevel::Scalar);
            for &lvl in &levels {
                let mut got = vec![0u8; out_len];
                downscale_4x4_row_u8(&r0, &r1, &r2, &r3, &mut got, lvl);
                assert_eq!(
                    got, want_u8,
                    "u8 downscale mismatch out_len={out_len} lvl={lvl:?}"
                );
            }

            #[allow(clippy::cast_possible_truncation)]
            let u0: Vec<u16> = (0..src_len)
                .map(|i| (i.wrapping_mul(53) & 0xFFF) as u16)
                .collect();
            #[allow(clippy::cast_possible_truncation)]
            let u1: Vec<u16> = (0..src_len)
                .map(|i| (i.wrapping_mul(97) & 0xFFF) as u16)
                .collect();
            #[allow(clippy::cast_possible_truncation)]
            let u2: Vec<u16> = (0..src_len)
                .map(|i| (i.wrapping_mul(131) & 0xFFF) as u16)
                .collect();
            #[allow(clippy::cast_possible_truncation)]
            let u3: Vec<u16> = (0..src_len)
                .map(|i| (i.wrapping_mul(193) & 0xFFF) as u16)
                .collect();
            for shift in [0u8, 2, 4, 8] {
                let mut want_u16 = vec![0u8; out_len];
                downscale_4x4_row_u16(&u0, &u1, &u2, &u3, shift, &mut want_u16, SimdLevel::Scalar);
                for &lvl in &levels {
                    let mut got = vec![0u8; out_len];
                    downscale_4x4_row_u16(&u0, &u1, &u2, &u3, shift, &mut got, lvl);
                    assert_eq!(
                        got, want_u16,
                        "u16 downscale mismatch out_len={out_len} shift={shift} lvl={lvl:?}"
                    );
                }
            }
        }
    }
}
