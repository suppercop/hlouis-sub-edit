//! Explicit x86-64 SSE2 and runtime-dispatched AVX2 SIMD kernels for bit-exact 256-frame
//! `i16` waveform peak reduction.
//!
//! All `unsafe` code in `audio-peaks` is strictly confined to this module; every `unsafe`
//! block carries a `// SAFETY:` justification.

use crate::waveform::{BASE_BUCKET_FRAMES, PeakBucket, integer_sqrt_u64};

/// Reduces 256 mono `i16` samples to `(min, max, sum_sq)` bit-identically to the scalar `u64` path.
#[inline]
#[must_use]
pub(crate) fn reduce_mono_i16_256(chunk: &[i16; BASE_BUCKET_FRAMES]) -> (i16, i16, u64) {
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: `is_x86_feature_detected!("avx2")` verified AVX2 support at runtime.
            return unsafe { reduce_mono_i16_256_avx2(chunk) };
        }
        // SAFETY: SSE2 is guaranteed by the x86-64 ABI.
        unsafe { reduce_mono_i16_256_sse2(chunk) }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        reduce_mono_i16_256_scalar(chunk)
    }
}

/// Reduces 256 interleaved stereo `i16` frames (512 samples) to `(min, max, sum_sq)`
/// bit-identically to the scalar `u64` path.
#[cfg(test)]
#[inline]
#[must_use]
pub(crate) fn reduce_stereo_i16_256(chunk: &[i16; BASE_BUCKET_FRAMES * 2]) -> (i16, i16, u64) {
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: `is_x86_feature_detected!("avx2")` verified AVX2 support at runtime.
            return unsafe { reduce_stereo_i16_256_avx2(chunk) };
        }
        // SAFETY: SSE2 is guaranteed by the x86-64 ABI.
        unsafe { reduce_stereo_i16_256_sse2(chunk) }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        reduce_stereo_i16_256_scalar(chunk)
    }
}

/// Reduces 256 interleaved 6-channel (5.1) `i16` frames (1,536 samples) to `(min, max, sum_sq)`
/// using equal-weight integer averaging, bit-identically to the scalar `u64` path.
#[cfg(test)]
#[inline]
#[must_use]
pub(crate) fn reduce_6ch_i16_256(chunk: &[i16; BASE_BUCKET_FRAMES * 6]) -> (i16, i16, u64) {
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: `is_x86_feature_detected!("avx2")` verified AVX2 support at runtime.
            return unsafe { reduce_6ch_i16_256_avx2(chunk) };
        }
        // SAFETY: SSE2 is guaranteed by the x86-64 ABI.
        unsafe { reduce_6ch_i16_256_sse2(chunk) }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        reduce_6ch_i16_256_scalar(chunk)
    }
}

/// Batch-fills L0 buckets for mono 256-frame chunks with hoisted AVX2/SSE2 runtime dispatch.
#[inline]
pub(crate) fn fill_mono_l0_buckets(dst: &mut [PeakBucket], chunks: &[[i16; BASE_BUCKET_FRAMES]]) {
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: `is_x86_feature_detected!("avx2")` verified AVX2 support at runtime.
            unsafe {
                fill_mono_l0_buckets_avx2(dst, chunks);
            }
            return;
        }
        for (out, chunk) in dst.iter_mut().zip(chunks) {
            // SAFETY: SSE2 is guaranteed by the x86-64 ABI.
            let (min, max, sum_sq) = unsafe { reduce_mono_i16_256_sse2(chunk) };
            *out = PeakBucket {
                min,
                max,
                rms: integer_sqrt_u64(sum_sq >> 8),
            };
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        for (out, chunk) in dst.iter_mut().zip(chunks) {
            let (min, max, sum_sq) = reduce_mono_i16_256_scalar(chunk);
            *out = PeakBucket {
                min,
                max,
                rms: integer_sqrt_u64(sum_sq >> 8),
            };
        }
    }
}

/// Batch-fills L0 buckets for stereo 256-frame chunks with hoisted AVX2/SSE2 runtime dispatch.
#[inline]
pub(crate) fn fill_stereo_l0_buckets(
    dst: &mut [PeakBucket],
    chunks: &[[i16; BASE_BUCKET_FRAMES * 2]],
) {
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: `is_x86_feature_detected!("avx2")` verified AVX2 support at runtime.
            unsafe {
                fill_stereo_l0_buckets_avx2(dst, chunks);
            }
            return;
        }
        for (out, chunk) in dst.iter_mut().zip(chunks) {
            // SAFETY: SSE2 is guaranteed by the x86-64 ABI.
            let (min, max, sum_sq) = unsafe { reduce_stereo_i16_256_sse2(chunk) };
            *out = PeakBucket {
                min,
                max,
                rms: integer_sqrt_u64(sum_sq >> 8),
            };
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        for (out, chunk) in dst.iter_mut().zip(chunks) {
            let (min, max, sum_sq) = reduce_stereo_i16_256_scalar(chunk);
            *out = PeakBucket {
                min,
                max,
                rms: integer_sqrt_u64(sum_sq >> 8),
            };
        }
    }
}

/// Batch-fills L0 buckets for 6-channel 256-frame chunks with hoisted AVX2/SSE2 runtime dispatch.
#[inline]
pub(crate) fn fill_6ch_l0_buckets(
    dst: &mut [PeakBucket],
    chunks: &[[i16; BASE_BUCKET_FRAMES * 6]],
) {
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: `is_x86_feature_detected!("avx2")` verified AVX2 support at runtime.
            unsafe {
                fill_6ch_l0_buckets_avx2(dst, chunks);
            }
            return;
        }
        for (out, chunk) in dst.iter_mut().zip(chunks) {
            // SAFETY: SSE2 is guaranteed by the x86-64 ABI.
            let (min, max, sum_sq) = unsafe { reduce_6ch_i16_256_sse2(chunk) };
            *out = PeakBucket {
                min,
                max,
                rms: integer_sqrt_u64(sum_sq >> 8),
            };
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        for (out, chunk) in dst.iter_mut().zip(chunks) {
            let (min, max, sum_sq) = reduce_6ch_i16_256_scalar(chunk);
            *out = PeakBucket {
                min,
                max,
                rms: integer_sqrt_u64(sum_sq >> 8),
            };
        }
    }
}

#[cfg(not(target_arch = "x86_64"))]
#[inline]
fn reduce_mono_i16_256_scalar(chunk: &[i16; BASE_BUCKET_FRAMES]) -> (i16, i16, u64) {
    let mut min_v = i16::MAX;
    let mut max_v = i16::MIN;
    let mut sum_sq = 0u64;
    for &sample in chunk {
        min_v = min_v.min(sample);
        max_v = max_v.max(sample);
        let s = i64::from(sample);
        sum_sq += (s * s).cast_unsigned();
    }
    (min_v, max_v, sum_sq)
}

#[cfg(not(target_arch = "x86_64"))]
#[inline]
fn reduce_stereo_i16_256_scalar(chunk: &[i16; BASE_BUCKET_FRAMES * 2]) -> (i16, i16, u64) {
    let mut min_v = i16::MAX;
    let mut max_v = i16::MIN;
    let mut sum_sq = 0u64;
    for pair in chunk.as_chunks::<2>().0 {
        #[allow(clippy::cast_possible_truncation)]
        let m = ((i32::from(pair[0]) + i32::from(pair[1])) >> 1) as i16;
        min_v = min_v.min(m);
        max_v = max_v.max(m);
        let s = i64::from(m);
        sum_sq += (s * s).cast_unsigned();
    }
    (min_v, max_v, sum_sq)
}

#[cfg(not(target_arch = "x86_64"))]
#[inline]
fn reduce_6ch_i16_256_scalar(chunk: &[i16; BASE_BUCKET_FRAMES * 6]) -> (i16, i16, u64) {
    let mut min_v = i16::MAX;
    let mut max_v = i16::MIN;
    let mut sum_sq = 0u64;
    for frame in chunk.as_chunks::<6>().0 {
        let sum = i32::from(frame[0])
            + i32::from(frame[1])
            + i32::from(frame[2])
            + i32::from(frame[3])
            + i32::from(frame[4])
            + i32::from(frame[5]);
        #[allow(clippy::cast_possible_truncation)]
        let m = (sum / 6) as i16;
        min_v = min_v.min(m);
        max_v = max_v.max(m);
        let s = i64::from(m);
        sum_sq += (s * s).cast_unsigned();
    }
    (min_v, max_v, sum_sq)
}

#[cfg(target_arch = "x86_64")]
#[allow(clippy::cast_ptr_alignment)] // Unaligned SIMD loads (`_mm_loadu_si128`, `_mm256_loadu_si256`) require no alignment.
mod x86_64_simd {
    use super::{BASE_BUCKET_FRAMES, PeakBucket, integer_sqrt_u64};
    use std::arch::x86_64::{
        __m128i, __m256i, _mm_add_epi32, _mm_add_epi64, _mm_and_si128, _mm_castps_si128,
        _mm_castsi128_ps, _mm_cvtsi128_si32, _mm_cvtsi128_si64, _mm_loadu_si128, _mm_madd_epi16,
        _mm_max_epi16, _mm_min_epi16, _mm_mul_epu32, _mm_or_si128, _mm_packs_epi32, _mm_set_epi32,
        _mm_set1_epi16, _mm_set1_epi32, _mm_setzero_si128, _mm_shuffle_ps, _mm_srai_epi32,
        _mm_srli_epi64, _mm_srli_si128, _mm_sub_epi32, _mm_unpackhi_epi32, _mm_unpacklo_epi32,
        _mm256_add_epi32, _mm256_add_epi64, _mm256_and_si256, _mm256_castps_si256,
        _mm256_castsi256_ps, _mm256_castsi256_si128, _mm256_extracti128_si256, _mm256_loadu_si256,
        _mm256_madd_epi16, _mm256_max_epi16, _mm256_min_epi16, _mm256_mul_epu32, _mm256_or_si256,
        _mm256_packs_epi32, _mm256_set_epi32, _mm256_set_m128i, _mm256_set1_epi16,
        _mm256_set1_epi32, _mm256_setzero_si256, _mm256_shuffle_ps, _mm256_srai_epi32,
        _mm256_srli_epi64, _mm256_sub_epi32, _mm256_unpackhi_epi32, _mm256_unpacklo_epi32,
    };

    /// Encodes a 4-lane `SHUFPS` immediate: lanes 0..=1 select from `a`, lanes 2..=3 from `b`.
    const fn shuf(b3: i32, b2: i32, a1: i32, a0: i32) -> i32 {
        (b3 << 6) | (b2 << 4) | (a1 << 2) | a0
    }

    /// Reinterprets two `__m128i` vectors as 4x32-bit lanes and shuffles via `SHUFPS`.
    #[inline]
    #[target_feature(enable = "sse2")]
    fn shuf_epi32_128<const IMM8: i32>(a: __m128i, b: __m128i) -> __m128i {
        _mm_castps_si128(_mm_shuffle_ps::<IMM8>(
            _mm_castsi128_ps(a),
            _mm_castsi128_ps(b),
        ))
    }

    /// Reinterprets two `__m256i` vectors as in-lane 4x32-bit lanes and shuffles via `VSHUFPS`.
    #[inline]
    #[target_feature(enable = "avx2")]
    fn shuf_epi32_256<const IMM8: i32>(a: __m256i, b: __m256i) -> __m256i {
        _mm256_castps_si256(_mm256_shuffle_ps::<IMM8>(
            _mm256_castsi256_ps(a),
            _mm256_castsi256_ps(b),
        ))
    }

    /// Horizontally reduces 8x`i16` min/max and 4x`u64` sum-of-squares accumulators.
    #[inline]
    #[target_feature(enable = "sse2")]
    #[allow(clippy::cast_possible_truncation)]
    fn hreduce_sse2(
        vmin: __m128i,
        vmax: __m128i,
        sum_lo: __m128i,
        sum_hi: __m128i,
    ) -> (i16, i16, u64) {
        let mut mn = _mm_min_epi16(vmin, _mm_srli_si128::<8>(vmin));
        mn = _mm_min_epi16(mn, _mm_srli_si128::<4>(mn));
        mn = _mm_min_epi16(mn, _mm_srli_si128::<2>(mn));
        let min_all = _mm_cvtsi128_si32(mn) as i16;

        let mut mx = _mm_max_epi16(vmax, _mm_srli_si128::<8>(vmax));
        mx = _mm_max_epi16(mx, _mm_srli_si128::<4>(mx));
        mx = _mm_max_epi16(mx, _mm_srli_si128::<2>(mx));
        let max_all = _mm_cvtsi128_si32(mx) as i16;

        let sum2 = _mm_add_epi64(sum_lo, sum_hi);
        let sum1 = _mm_add_epi64(sum2, _mm_srli_si128::<8>(sum2));
        let total_sq = _mm_cvtsi128_si64(sum1).cast_unsigned();
        (min_all, max_all, total_sq)
    }

    /// Horizontally reduces 16x`i16` min/max and 8x`u64` sum-of-squares AVX2 accumulators.
    #[inline]
    #[target_feature(enable = "avx2")]
    fn hreduce_avx2(
        vmin: __m256i,
        vmax: __m256i,
        sum_lo: __m256i,
        sum_hi: __m256i,
    ) -> (i16, i16, u64) {
        let min128 = _mm_min_epi16(
            _mm256_castsi256_si128(vmin),
            _mm256_extracti128_si256::<1>(vmin),
        );
        let max128 = _mm_max_epi16(
            _mm256_castsi256_si128(vmax),
            _mm256_extracti128_si256::<1>(vmax),
        );
        let sum256 = _mm256_add_epi64(sum_lo, sum_hi);
        let sum_a = _mm256_castsi256_si128(sum256);
        let sum_b = _mm256_extracti128_si256::<1>(sum256);
        hreduce_sse2(min128, max128, sum_a, sum_b)
    }

    /// Explicit SSE2 256-frame mono reduction (baseline x86-64, no extra target features).
    #[inline]
    #[target_feature(enable = "sse2")]
    pub(crate) fn reduce_mono_i16_256_sse2(chunk: &[i16; BASE_BUCKET_FRAMES]) -> (i16, i16, u64) {
        let ptr = chunk.as_ptr();
        let zero = _mm_setzero_si128();
        let mut vmin0 = _mm_set1_epi16(i16::MAX);
        let mut vmin1 = _mm_set1_epi16(i16::MAX);
        let mut vmax0 = _mm_set1_epi16(i16::MIN);
        let mut vmax1 = _mm_set1_epi16(i16::MIN);
        let mut sum_lo = _mm_setzero_si128();
        let mut sum_hi = _mm_setzero_si128();

        for i in 0..16 {
            // SAFETY: `chunk` has 256 `i16` elements; `i < 16` implies `i * 16 + 16 <= 256`,
            // so both 16-byte unaligned loads stay strictly within `chunk`.
            let (v0, v1) = unsafe {
                (
                    _mm_loadu_si128(ptr.add(i * 16).cast::<__m128i>()),
                    _mm_loadu_si128(ptr.add(i * 16 + 8).cast::<__m128i>()),
                )
            };
            vmin0 = _mm_min_epi16(vmin0, v0);
            vmax0 = _mm_max_epi16(vmax0, v0);
            vmin1 = _mm_min_epi16(vmin1, v1);
            vmax1 = _mm_max_epi16(vmax1, v1);

            // Max of a^2 + b^2 for i16 is 2 * (-32768)^2 = 2^31 = 0x8000_0000:
            // exact as unsigned u32; zero-extending via unpacklo/unpackhi into u64 is exact.
            let sq0 = _mm_madd_epi16(v0, v0);
            let sq1 = _mm_madd_epi16(v1, v1);
            sum_lo = _mm_add_epi64(sum_lo, _mm_unpacklo_epi32(sq0, zero));
            sum_hi = _mm_add_epi64(sum_hi, _mm_unpackhi_epi32(sq0, zero));
            sum_lo = _mm_add_epi64(sum_lo, _mm_unpacklo_epi32(sq1, zero));
            sum_hi = _mm_add_epi64(sum_hi, _mm_unpackhi_epi32(sq1, zero));
        }

        hreduce_sse2(
            _mm_min_epi16(vmin0, vmin1),
            _mm_max_epi16(vmax0, vmax1),
            sum_lo,
            sum_hi,
        )
    }

    /// Explicit AVX2 256-frame mono reduction.
    #[inline]
    #[target_feature(enable = "avx2")]
    pub(crate) unsafe fn reduce_mono_i16_256_avx2(
        chunk: &[i16; BASE_BUCKET_FRAMES],
    ) -> (i16, i16, u64) {
        let ptr = chunk.as_ptr();
        let zero = _mm256_setzero_si256();
        let mut vmin0 = _mm256_set1_epi16(i16::MAX);
        let mut vmin1 = _mm256_set1_epi16(i16::MAX);
        let mut vmax0 = _mm256_set1_epi16(i16::MIN);
        let mut vmax1 = _mm256_set1_epi16(i16::MIN);
        let mut sum_lo = _mm256_setzero_si256();
        let mut sum_hi = _mm256_setzero_si256();

        for i in 0..8 {
            // SAFETY: `chunk` has 256 `i16` elements; `i < 8` implies `i * 32 + 32 <= 256`,
            // so both 32-byte unaligned loads stay strictly within `chunk`.
            let (v0, v1) = unsafe {
                (
                    _mm256_loadu_si256(ptr.add(i * 32).cast::<__m256i>()),
                    _mm256_loadu_si256(ptr.add(i * 32 + 16).cast::<__m256i>()),
                )
            };
            vmin0 = _mm256_min_epi16(vmin0, v0);
            vmax0 = _mm256_max_epi16(vmax0, v0);
            vmin1 = _mm256_min_epi16(vmin1, v1);
            vmax1 = _mm256_max_epi16(vmax1, v1);

            let sq0 = _mm256_madd_epi16(v0, v0);
            let sq1 = _mm256_madd_epi16(v1, v1);
            sum_lo = _mm256_add_epi64(sum_lo, _mm256_unpacklo_epi32(sq0, zero));
            sum_hi = _mm256_add_epi64(sum_hi, _mm256_unpackhi_epi32(sq0, zero));
            sum_lo = _mm256_add_epi64(sum_lo, _mm256_unpacklo_epi32(sq1, zero));
            sum_hi = _mm256_add_epi64(sum_hi, _mm256_unpackhi_epi32(sq1, zero));
        }

        hreduce_avx2(
            _mm256_min_epi16(vmin0, vmin1),
            _mm256_max_epi16(vmax0, vmax1),
            sum_lo,
            sum_hi,
        )
    }

    /// Explicit SSE2 256-frame stereo reduction (in-register downmix + `min/max/sum_sq`).
    #[inline]
    #[target_feature(enable = "sse2")]
    pub(crate) fn reduce_stereo_i16_256_sse2(
        chunk: &[i16; BASE_BUCKET_FRAMES * 2],
    ) -> (i16, i16, u64) {
        let ptr = chunk.as_ptr();
        let zero = _mm_setzero_si128();
        let ones = _mm_set1_epi16(1);
        let mut vmin = _mm_set1_epi16(i16::MAX);
        let mut vmax = _mm_set1_epi16(i16::MIN);
        let mut sum_lo = _mm_setzero_si128();
        let mut sum_hi = _mm_setzero_si128();

        for i in 0..32 {
            // SAFETY: `chunk` has 512 `i16` elements; `i < 32` implies `i * 16 + 16 <= 512`,
            // so both 16-byte unaligned loads stay strictly within `chunk`.
            let (a, b) = unsafe {
                (
                    _mm_loadu_si128(ptr.add(i * 16).cast::<__m128i>()),
                    _mm_loadu_si128(ptr.add(i * 16 + 8).cast::<__m128i>()),
                )
            };
            // `madd_epi16(v, 1)` computes `[L0 + R0, L1 + R1, L2 + R2, L3 + R3]` as exact i32
            // in [-65536, 65534]; arithmetic right shift by 1 matches `(i32::from(l) + i32::from(r)) >> 1`
            // bit-identically and fits in i16 without saturation.
            let m_a = _mm_srai_epi32::<1>(_mm_madd_epi16(a, ones));
            let m_b = _mm_srai_epi32::<1>(_mm_madd_epi16(b, ones));
            let mono = _mm_packs_epi32(m_a, m_b);

            vmin = _mm_min_epi16(vmin, mono);
            vmax = _mm_max_epi16(vmax, mono);
            let sq = _mm_madd_epi16(mono, mono);
            sum_lo = _mm_add_epi64(sum_lo, _mm_unpacklo_epi32(sq, zero));
            sum_hi = _mm_add_epi64(sum_hi, _mm_unpackhi_epi32(sq, zero));
        }

        hreduce_sse2(vmin, vmax, sum_lo, sum_hi)
    }

    /// Explicit AVX2 256-frame stereo reduction (in-register downmix + `min/max/sum_sq`).
    #[inline]
    #[target_feature(enable = "avx2")]
    pub(crate) unsafe fn reduce_stereo_i16_256_avx2(
        chunk: &[i16; BASE_BUCKET_FRAMES * 2],
    ) -> (i16, i16, u64) {
        let ptr = chunk.as_ptr();
        let zero = _mm256_setzero_si256();
        let ones = _mm256_set1_epi16(1);
        let mut vmin = _mm256_set1_epi16(i16::MAX);
        let mut vmax = _mm256_set1_epi16(i16::MIN);
        let mut sum_lo = _mm256_setzero_si256();
        let mut sum_hi = _mm256_setzero_si256();

        for i in 0..16 {
            // SAFETY: `chunk` has 512 `i16` elements; `i < 16` implies `i * 32 + 32 <= 512`,
            // so both 32-byte unaligned loads stay strictly within `chunk`.
            let (a, b) = unsafe {
                (
                    _mm256_loadu_si256(ptr.add(i * 32).cast::<__m256i>()),
                    _mm256_loadu_si256(ptr.add(i * 32 + 16).cast::<__m256i>()),
                )
            };
            let m_a = _mm256_srai_epi32::<1>(_mm256_madd_epi16(a, ones));
            let m_b = _mm256_srai_epi32::<1>(_mm256_madd_epi16(b, ones));
            // `_mm256_packs_epi32` interleaves 128-bit lanes; min, max, and sum_sq are
            // permutation-invariant so no cross-lane unpack/permute is needed.
            let mono = _mm256_packs_epi32(m_a, m_b);

            vmin = _mm256_min_epi16(vmin, mono);
            vmax = _mm256_max_epi16(vmax, mono);
            let sq = _mm256_madd_epi16(mono, mono);
            sum_lo = _mm256_add_epi64(sum_lo, _mm256_unpacklo_epi32(sq, zero));
            sum_hi = _mm256_add_epi64(sum_hi, _mm256_unpackhi_epi32(sq, zero));
        }

        hreduce_avx2(vmin, vmax, sum_lo, sum_hi)
    }

    /// Downmixes 4 interleaved 6-channel frames (24 `i16` samples) into 4 exact `i32`
    /// values equal to `(c0 + c1 + c2 + c3 + c4 + c5) / 6` (truncating toward zero).
    #[inline]
    #[target_feature(enable = "sse2")]
    unsafe fn mix_4x6ch_sse2(
        ptr: *const i16,
        ones: __m128i,
        five: __m128i,
        bias: __m128i,
        magic: __m128i,
        odd_mask: __m128i,
        c32768: __m128i,
    ) -> __m128i {
        // SAFETY: Caller guarantees `ptr` is valid for reading 24 contiguous `i16` samples.
        let (v0, v1, v2) = unsafe {
            (
                _mm_loadu_si128(ptr.cast::<__m128i>()),
                _mm_loadu_si128(ptr.add(8).cast::<__m128i>()),
                _mm_loadu_si128(ptr.add(16).cast::<__m128i>()),
            )
        };
        let p0 = _mm_madd_epi16(v0, ones); // [A0, B0, C0, A1]
        let p1 = _mm_madd_epi16(v1, ones); // [B1, C1, A2, B2]
        let p2 = _mm_madd_epi16(v2, ones); // [C2, A3, B3, C3]

        let a23 = shuf_epi32_128::<{ shuf(1, 1, 2, 2) }>(p1, p2);
        let ch01 = shuf_epi32_128::<{ shuf(2, 0, 3, 0) }>(p0, a23);

        let b01 = shuf_epi32_128::<{ shuf(0, 0, 1, 1) }>(p0, p1);
        let b23 = shuf_epi32_128::<{ shuf(2, 2, 3, 3) }>(p1, p2);
        let ch23 = shuf_epi32_128::<{ shuf(2, 0, 2, 0) }>(b01, b23);

        let tail01 = shuf_epi32_128::<{ shuf(1, 1, 2, 2) }>(p0, p1);
        let ch45 = shuf_epi32_128::<{ shuf(3, 0, 2, 0) }>(tail01, p2);

        let sum = _mm_add_epi32(_mm_add_epi32(ch01, ch23), ch45);
        // Exact truncating division by 6 for `sum in [-196_608, 196_602]`:
        // `biased = sum + (sum < 0 ? 5 : 0) + 196_608` is in `[5, 393_210]`,
        // and `((biased * 0x2AAA_AAAB) >> 32) - 32_768 == sum / 6` for every integer in range.
        let adj = _mm_and_si128(_mm_srai_epi32::<31>(sum), five);
        let biased = _mm_add_epi32(_mm_add_epi32(sum, adj), bias);
        let q_even = _mm_srli_epi64::<32>(_mm_mul_epu32(biased, magic));
        let q_odd = _mm_mul_epu32(_mm_srli_epi64::<32>(biased), magic);
        let quot = _mm_or_si128(q_even, _mm_and_si128(q_odd, odd_mask));
        _mm_sub_epi32(quot, c32768)
    }

    /// Explicit SSE2 256-frame 6-channel (5.1) equal-average reduction.
    #[inline]
    #[target_feature(enable = "sse2")]
    pub(crate) fn reduce_6ch_i16_256_sse2(
        chunk: &[i16; BASE_BUCKET_FRAMES * 6],
    ) -> (i16, i16, u64) {
        let ptr = chunk.as_ptr();
        let zero = _mm_setzero_si128();
        let ones = _mm_set1_epi16(1);
        let five = _mm_set1_epi32(5);
        let bias = _mm_set1_epi32(196_608);
        let magic = _mm_set1_epi32(0x2AAA_AAAB_u32.cast_signed());
        let odd_mask = _mm_set_epi32(-1, 0, -1, 0);
        let c32768 = _mm_set1_epi32(32_768);

        let mut vmin = _mm_set1_epi16(i16::MAX);
        let mut vmax = _mm_set1_epi16(i16::MIN);
        let mut sum_lo = _mm_setzero_si128();
        let mut sum_hi = _mm_setzero_si128();

        for i in 0..32 {
            // SAFETY: `chunk` has 1,536 `i16` elements; `i < 32` implies `i * 48 + 48 <= 1536`,
            // so both 24-sample reads stay strictly within `chunk`.
            let (m_a, m_b) = unsafe {
                (
                    mix_4x6ch_sse2(ptr.add(i * 48), ones, five, bias, magic, odd_mask, c32768),
                    mix_4x6ch_sse2(
                        ptr.add(i * 48 + 24),
                        ones,
                        five,
                        bias,
                        magic,
                        odd_mask,
                        c32768,
                    ),
                )
            };
            let mono = _mm_packs_epi32(m_a, m_b);

            vmin = _mm_min_epi16(vmin, mono);
            vmax = _mm_max_epi16(vmax, mono);
            let sq = _mm_madd_epi16(mono, mono);
            sum_lo = _mm_add_epi64(sum_lo, _mm_unpacklo_epi32(sq, zero));
            sum_hi = _mm_add_epi64(sum_hi, _mm_unpackhi_epi32(sq, zero));
        }

        hreduce_sse2(vmin, vmax, sum_lo, sum_hi)
    }

    /// Downmixes 8 interleaved 6-channel frames (48 `i16` samples) in two 128-bit lanes
    /// into 8 exact `i32` values equal to `(c0 + c1 + c2 + c3 + c4 + c5) / 6`.
    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn mix_8x6ch_avx2(
        ptr: *const i16,
        ones: __m256i,
        five: __m256i,
        bias: __m256i,
        magic: __m256i,
        odd_mask: __m256i,
        c32768: __m256i,
    ) -> __m256i {
        // SAFETY: Caller guarantees `ptr` is valid for reading 48 contiguous `i16` samples.
        let (v0, v1, v2) = unsafe {
            (
                _mm256_set_m128i(
                    _mm_loadu_si128(ptr.add(24).cast::<__m128i>()),
                    _mm_loadu_si128(ptr.cast::<__m128i>()),
                ),
                _mm256_set_m128i(
                    _mm_loadu_si128(ptr.add(32).cast::<__m128i>()),
                    _mm_loadu_si128(ptr.add(8).cast::<__m128i>()),
                ),
                _mm256_set_m128i(
                    _mm_loadu_si128(ptr.add(40).cast::<__m128i>()),
                    _mm_loadu_si128(ptr.add(16).cast::<__m128i>()),
                ),
            )
        };
        let p0 = _mm256_madd_epi16(v0, ones);
        let p1 = _mm256_madd_epi16(v1, ones);
        let p2 = _mm256_madd_epi16(v2, ones);

        let a23 = shuf_epi32_256::<{ shuf(1, 1, 2, 2) }>(p1, p2);
        let ch01 = shuf_epi32_256::<{ shuf(2, 0, 3, 0) }>(p0, a23);

        let b01 = shuf_epi32_256::<{ shuf(0, 0, 1, 1) }>(p0, p1);
        let b23 = shuf_epi32_256::<{ shuf(2, 2, 3, 3) }>(p1, p2);
        let ch23 = shuf_epi32_256::<{ shuf(2, 0, 2, 0) }>(b01, b23);

        let tail01 = shuf_epi32_256::<{ shuf(1, 1, 2, 2) }>(p0, p1);
        let ch45 = shuf_epi32_256::<{ shuf(3, 0, 2, 0) }>(tail01, p2);

        let sum = _mm256_add_epi32(_mm256_add_epi32(ch01, ch23), ch45);
        let adj = _mm256_and_si256(_mm256_srai_epi32::<31>(sum), five);
        let biased = _mm256_add_epi32(_mm256_add_epi32(sum, adj), bias);
        let q_even = _mm256_srli_epi64::<32>(_mm256_mul_epu32(biased, magic));
        let q_odd = _mm256_mul_epu32(_mm256_srli_epi64::<32>(biased), magic);
        let quot = _mm256_or_si256(q_even, _mm256_and_si256(q_odd, odd_mask));
        _mm256_sub_epi32(quot, c32768)
    }

    /// Explicit AVX2 256-frame 6-channel (5.1) equal-average reduction.
    #[inline]
    #[target_feature(enable = "avx2")]
    pub(crate) unsafe fn reduce_6ch_i16_256_avx2(
        chunk: &[i16; BASE_BUCKET_FRAMES * 6],
    ) -> (i16, i16, u64) {
        let ptr = chunk.as_ptr();
        let zero = _mm256_setzero_si256();
        let ones = _mm256_set1_epi16(1);
        let five = _mm256_set1_epi32(5);
        let bias = _mm256_set1_epi32(196_608);
        let magic = _mm256_set1_epi32(0x2AAA_AAAB_u32.cast_signed());
        let odd_mask = _mm256_set_epi32(-1, 0, -1, 0, -1, 0, -1, 0);
        let c32768 = _mm256_set1_epi32(32_768);

        let mut vmin = _mm256_set1_epi16(i16::MAX);
        let mut vmax = _mm256_set1_epi16(i16::MIN);
        let mut sum_lo = _mm256_setzero_si256();
        let mut sum_hi = _mm256_setzero_si256();

        for i in 0..16 {
            // SAFETY: `chunk` has 1,536 `i16` elements; `i < 16` implies `i * 96 + 96 <= 1536`,
            // so both 48-sample reads stay strictly within `chunk`.
            let (m_a, m_b) = unsafe {
                (
                    mix_8x6ch_avx2(ptr.add(i * 96), ones, five, bias, magic, odd_mask, c32768),
                    mix_8x6ch_avx2(
                        ptr.add(i * 96 + 48),
                        ones,
                        five,
                        bias,
                        magic,
                        odd_mask,
                        c32768,
                    ),
                )
            };
            let mono = _mm256_packs_epi32(m_a, m_b);

            vmin = _mm256_min_epi16(vmin, mono);
            vmax = _mm256_max_epi16(vmax, mono);
            let sq = _mm256_madd_epi16(mono, mono);
            sum_lo = _mm256_add_epi64(sum_lo, _mm256_unpacklo_epi32(sq, zero));
            sum_hi = _mm256_add_epi64(sum_hi, _mm256_unpackhi_epi32(sq, zero));
        }

        hreduce_avx2(vmin, vmax, sum_lo, sum_hi)
    }

    /// AVX2 batch loop for mono L0 buckets (hoists runtime dispatch and `vzeroupper`).
    #[target_feature(enable = "avx2")]
    pub(crate) unsafe fn fill_mono_l0_buckets_avx2(
        dst: &mut [PeakBucket],
        chunks: &[[i16; BASE_BUCKET_FRAMES]],
    ) {
        for (out, chunk) in dst.iter_mut().zip(chunks) {
            // SAFETY: This function has `#[target_feature(enable = "avx2")]`.
            let (min, max, sum_sq) = unsafe { reduce_mono_i16_256_avx2(chunk) };
            *out = PeakBucket {
                min,
                max,
                rms: integer_sqrt_u64(sum_sq >> 8),
            };
        }
    }

    /// AVX2 batch loop for stereo L0 buckets (hoists runtime dispatch and `vzeroupper`).
    #[target_feature(enable = "avx2")]
    pub(crate) unsafe fn fill_stereo_l0_buckets_avx2(
        dst: &mut [PeakBucket],
        chunks: &[[i16; BASE_BUCKET_FRAMES * 2]],
    ) {
        for (out, chunk) in dst.iter_mut().zip(chunks) {
            // SAFETY: This function has `#[target_feature(enable = "avx2")]`.
            let (min, max, sum_sq) = unsafe { reduce_stereo_i16_256_avx2(chunk) };
            *out = PeakBucket {
                min,
                max,
                rms: integer_sqrt_u64(sum_sq >> 8),
            };
        }
    }

    /// AVX2 batch loop for 6-channel L0 buckets (hoists runtime dispatch and `vzeroupper`).
    #[target_feature(enable = "avx2")]
    pub(crate) unsafe fn fill_6ch_l0_buckets_avx2(
        dst: &mut [PeakBucket],
        chunks: &[[i16; BASE_BUCKET_FRAMES * 6]],
    ) {
        for (out, chunk) in dst.iter_mut().zip(chunks) {
            // SAFETY: This function has `#[target_feature(enable = "avx2")]`.
            let (min, max, sum_sq) = unsafe { reduce_6ch_i16_256_avx2(chunk) };
            *out = PeakBucket {
                min,
                max,
                rms: integer_sqrt_u64(sum_sq >> 8),
            };
        }
    }
}

#[cfg(target_arch = "x86_64")]
pub(crate) use x86_64_simd::{
    fill_6ch_l0_buckets_avx2, fill_mono_l0_buckets_avx2, fill_stereo_l0_buckets_avx2,
    reduce_6ch_i16_256_sse2, reduce_mono_i16_256_avx2, reduce_mono_i16_256_sse2,
    reduce_stereo_i16_256_sse2,
};
#[cfg(all(test, target_arch = "x86_64"))]
pub(crate) use x86_64_simd::{reduce_6ch_i16_256_avx2, reduce_stereo_i16_256_avx2};

#[cfg(test)]
mod tests {
    use super::*;

    fn scalar_mono_ref(chunk: &[i16; BASE_BUCKET_FRAMES]) -> (i16, i16, u64) {
        let mut min_v = i16::MAX;
        let mut max_v = i16::MIN;
        let mut sum_sq = 0u64;
        for &s in chunk {
            min_v = min_v.min(s);
            max_v = max_v.max(s);
            let v = i64::from(s);
            sum_sq += (v * v).cast_unsigned();
        }
        (min_v, max_v, sum_sq)
    }

    fn scalar_stereo_ref(chunk: &[i16; BASE_BUCKET_FRAMES * 2]) -> (i16, i16, u64) {
        let mut min_v = i16::MAX;
        let mut max_v = i16::MIN;
        let mut sum_sq = 0u64;
        for pair in chunk.as_chunks::<2>().0 {
            #[allow(clippy::cast_possible_truncation)]
            let m = ((i32::from(pair[0]) + i32::from(pair[1])) >> 1) as i16;
            min_v = min_v.min(m);
            max_v = max_v.max(m);
            let v = i64::from(m);
            sum_sq += (v * v).cast_unsigned();
        }
        (min_v, max_v, sum_sq)
    }

    fn scalar_6ch_ref(chunk: &[i16; BASE_BUCKET_FRAMES * 6]) -> (i16, i16, u64) {
        let mut min_v = i16::MAX;
        let mut max_v = i16::MIN;
        let mut sum_sq = 0u64;
        for frame in chunk.as_chunks::<6>().0 {
            let sum = i32::from(frame[0])
                + i32::from(frame[1])
                + i32::from(frame[2])
                + i32::from(frame[3])
                + i32::from(frame[4])
                + i32::from(frame[5]);
            #[allow(clippy::cast_possible_truncation)]
            let m = (sum / 6) as i16;
            min_v = min_v.min(m);
            max_v = max_v.max(m);
            let v = i64::from(m);
            sum_sq += (v * v).cast_unsigned();
        }
        (min_v, max_v, sum_sq)
    }

    #[test]
    fn div_by_6_magic_is_bit_exact_for_all_6ch_sums() {
        for sum in -196_608_i32..=196_602_i32 {
            let adj = (sum >> 31) & 5;
            let u = u64::from((sum + adj + 196_608).cast_unsigned());
            #[allow(clippy::cast_possible_truncation)]
            let q = ((u * 0x2AAA_AAAB_u64) >> 32) as i32 - 32_768;
            assert_eq!(q, sum / 6, "mismatch at sum={sum}");
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn sse2_and_avx2_reducers_match_scalar_bit_identically() {
        let mut seed = 0xDEAD_BEEF_u32;
        let mut next_i16 = || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
            {
                (seed >> 16) as i16
            }
        };

        let has_avx2 = std::arch::is_x86_feature_detected!("avx2");

        // Mono edge cases + random
        let mono_cases: [[i16; BASE_BUCKET_FRAMES]; 5] = [
            std::array::from_fn(|_| next_i16()),
            [i16::MIN; BASE_BUCKET_FRAMES],
            [i16::MAX; BASE_BUCKET_FRAMES],
            std::array::from_fn(|i| if i % 2 == 0 { i16::MIN } else { i16::MAX }),
            std::array::from_fn(|i| if i % 2 == 0 { -1 } else { 0 }),
        ];
        for case in &mono_cases {
            let expected = scalar_mono_ref(case);
            // SAFETY: SSE2 is guaranteed by the x86-64 ABI.
            assert_eq!(unsafe { reduce_mono_i16_256_sse2(case) }, expected);
            if has_avx2 {
                // SAFETY: `has_avx2` checked `is_x86_feature_detected!("avx2")`.
                assert_eq!(unsafe { reduce_mono_i16_256_avx2(case) }, expected);
            }
        }

        // Stereo edge cases + random
        let stereo_cases: [[i16; BASE_BUCKET_FRAMES * 2]; 5] = [
            std::array::from_fn(|_| next_i16()),
            [i16::MIN; BASE_BUCKET_FRAMES * 2],
            [i16::MAX; BASE_BUCKET_FRAMES * 2],
            std::array::from_fn(|i| if i % 2 == 0 { i16::MIN } else { i16::MAX }),
            std::array::from_fn(|i| if i % 2 == 0 { -1 } else { 0 }),
        ];
        for case in &stereo_cases {
            let expected = scalar_stereo_ref(case);
            // SAFETY: SSE2 is guaranteed by the x86-64 ABI.
            assert_eq!(unsafe { reduce_stereo_i16_256_sse2(case) }, expected);
            if has_avx2 {
                // SAFETY: `has_avx2` checked `is_x86_feature_detected!("avx2")`.
                assert_eq!(unsafe { reduce_stereo_i16_256_avx2(case) }, expected);
            }
        }

        // 5.1 (6-channel) edge cases + random
        let ch6_cases: [[i16; BASE_BUCKET_FRAMES * 6]; 5] = [
            std::array::from_fn(|_| next_i16()),
            [i16::MIN; BASE_BUCKET_FRAMES * 6],
            [i16::MAX; BASE_BUCKET_FRAMES * 6],
            std::array::from_fn(|i| if i % 3 == 0 { i16::MIN } else { i16::MAX }),
            std::array::from_fn(|i| if i % 6 == 0 { -1 } else { 0 }),
        ];
        for case in &ch6_cases {
            let expected = scalar_6ch_ref(case);
            // SAFETY: SSE2 is guaranteed by the x86-64 ABI.
            assert_eq!(unsafe { reduce_6ch_i16_256_sse2(case) }, expected);
            if has_avx2 {
                // SAFETY: `has_avx2` checked `is_x86_feature_detected!("avx2")`.
                assert_eq!(unsafe { reduce_6ch_i16_256_avx2(case) }, expected);
            }
        }
    }
}
