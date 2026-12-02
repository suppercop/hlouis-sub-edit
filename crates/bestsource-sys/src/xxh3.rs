//! Streaming `XXH3_64bits` implementation with runtime AVX2 dispatch and scalar fallback.
//!
//! Produces output byte-identical to `xxHash` `XXH3_64bits_update` / `XXH3_64bits_digest`
//! (default secret, seed 0) without requiring the crate to be compiled with `-C target-feature=+avx2`.

#![allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]

const PRIME32_1: u64 = 0x9E37_79B1;
const PRIME32_2: u64 = 0x85EB_CA77;
const PRIME32_3: u64 = 0xC2B2_AE3D;

const PRIME64_1: u64 = 0x9E37_79B1_85EB_CA87;
const PRIME64_2: u64 = 0xC2B2_AE3D_27D4_EB4F;
const PRIME64_3: u64 = 0x1656_67B1_9E37_79F9;
const PRIME64_4: u64 = 0x85EB_CA77_C2B2_AE63;
const PRIME64_5: u64 = 0x27D4_EB2F_1656_67C5;

const PRIME_MX1: u64 = 0x1656_6791_9E37_79F9;
const PRIME_MX2: u64 = 0x9FB2_1C65_1E98_DF25;

const STRIPE_LEN: usize = 64;
const SECRET_CONSUME_RATE: usize = 8;
const SECRET_DEFAULT_SIZE: usize = 192;
const NB_STRIPES_PER_BLOCK: usize = (SECRET_DEFAULT_SIZE - STRIPE_LEN) / SECRET_CONSUME_RATE;
const BLOCK_LEN: usize = STRIPE_LEN * NB_STRIPES_PER_BLOCK;
const INTERNAL_BUFFER_SIZE: usize = 256;
const SECRET_LASTACC_START: usize = 7;
const SECRET_MERGEACCS_START: usize = 11;
const MIDSIZE_MAX: usize = 240;
const MIDSIZE_STARTOFFSET: usize = 3;
const MIDSIZE_LASTOFFSET: usize = 17;

#[repr(align(64))]
struct AlignedSecret([u8; SECRET_DEFAULT_SIZE]);

static DEFAULT_SECRET: AlignedSecret = AlignedSecret([
    0xb8, 0xfe, 0x6c, 0x39, 0x23, 0xa4, 0x4b, 0xbe, 0x7c, 0x01, 0x81, 0x2c, 0xf7, 0x21, 0xad, 0x1c,
    0xde, 0xd4, 0x6d, 0xe9, 0x83, 0x90, 0x97, 0xdb, 0x72, 0x40, 0xa4, 0xa4, 0xb7, 0xb3, 0x67, 0x1f,
    0xcb, 0x79, 0xe6, 0x4e, 0xcc, 0xc0, 0xe5, 0x78, 0x82, 0x5a, 0xd0, 0x7d, 0xcc, 0xff, 0x72, 0x21,
    0xb8, 0x08, 0x46, 0x74, 0xf7, 0x43, 0x24, 0x8e, 0xe0, 0x35, 0x90, 0xe6, 0x81, 0x3a, 0x26, 0x4c,
    0x3c, 0x28, 0x52, 0xbb, 0x91, 0xc3, 0x00, 0xcb, 0x88, 0xd0, 0x65, 0x8b, 0x1b, 0x53, 0x2e, 0xa3,
    0x71, 0x64, 0x48, 0x97, 0xa2, 0x0d, 0xf9, 0x4e, 0x38, 0x19, 0xef, 0x46, 0xa9, 0xde, 0xac, 0xd8,
    0xa8, 0xfa, 0x76, 0x3f, 0xe3, 0x9c, 0x34, 0x3f, 0xf9, 0xdc, 0xbb, 0xc7, 0xc7, 0x0b, 0x4f, 0x1d,
    0x8a, 0x51, 0xe0, 0x4b, 0xcd, 0xb4, 0x59, 0x31, 0xc8, 0x9f, 0x7e, 0xc9, 0xd9, 0x78, 0x73, 0x64,
    0xea, 0xc5, 0xac, 0x83, 0x34, 0xd3, 0xeb, 0xc3, 0xc5, 0x81, 0xa0, 0xff, 0xfa, 0x13, 0x63, 0xeb,
    0x17, 0x0d, 0xdd, 0x51, 0xb7, 0xf0, 0xda, 0x49, 0xd3, 0x16, 0x55, 0x26, 0x29, 0xd4, 0x68, 0x9e,
    0x2b, 0x16, 0xbe, 0x58, 0x7d, 0x47, 0xa1, 0xfc, 0x8f, 0xf8, 0xb8, 0xd1, 0x7a, 0xd0, 0x31, 0xce,
    0x45, 0xcb, 0x3a, 0x8f, 0x95, 0x16, 0x04, 0x28, 0xaf, 0xd7, 0xfb, 0xca, 0xbb, 0x4b, 0x40, 0x7e,
]);

const INIT_ACC: [u64; 8] = [
    PRIME32_3, PRIME64_1, PRIME64_2, PRIME64_3, PRIME64_4, PRIME32_2, PRIME64_5, PRIME32_1,
];

#[inline]
fn read_le32(slice: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        slice[offset],
        slice[offset + 1],
        slice[offset + 2],
        slice[offset + 3],
    ])
}

#[inline]
fn read_le64(slice: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes([
        slice[offset],
        slice[offset + 1],
        slice[offset + 2],
        slice[offset + 3],
        slice[offset + 4],
        slice[offset + 5],
        slice[offset + 6],
        slice[offset + 7],
    ])
}

#[inline]
const fn xorshift64(v: u64, shift: u32) -> u64 {
    v ^ (v >> shift)
}

#[inline]
const fn rrmxmx(mut h: u64, len: u64) -> u64 {
    h ^= h.rotate_left(49) ^ h.rotate_left(24);
    h = h.wrapping_mul(PRIME_MX2);
    h ^= (h >> 35).wrapping_add(len);
    h = h.wrapping_mul(PRIME_MX2);
    xorshift64(h, 28)
}

#[inline]
const fn avalanche(mut h: u64) -> u64 {
    h = xorshift64(h, 37);
    h = h.wrapping_mul(PRIME_MX1);
    xorshift64(h, 32)
}

#[inline]
const fn avalanche_xxh64(mut h: u64) -> u64 {
    h ^= h >> 33;
    h = h.wrapping_mul(PRIME64_2);
    h ^= h >> 29;
    h = h.wrapping_mul(PRIME64_3);
    h ^ (h >> 32)
}

#[inline]
const fn mul128_fold64(lhs: u64, rhs: u64) -> u64 {
    let prod = (lhs as u128).wrapping_mul(rhs as u128);
    (prod as u64) ^ ((prod >> 64) as u64)
}

#[inline]
fn mix16b(input: &[u8], secret: &[u8]) -> u64 {
    let lo = read_le64(input, 0);
    let hi = read_le64(input, 8);
    mul128_fold64(lo ^ read_le64(secret, 0), hi ^ read_le64(secret, 8))
}

#[inline]
fn hash_len_1to3(input: &[u8], secret: &[u8]) -> u64 {
    let len = input.len();
    let c1 = input[0];
    let c2 = input[len >> 1];
    let c3 = input[len - 1];
    let combined = u32::from(c1) << 16 | u32::from(c2) << 24 | u32::from(c3) | (len as u32) << 8;
    let bitflip = u64::from(read_le32(secret, 0) ^ read_le32(secret, 4));
    avalanche_xxh64(u64::from(combined) ^ bitflip)
}

#[inline]
fn hash_len_4to8(input: &[u8], secret: &[u8]) -> u64 {
    let len = input.len();
    let input1 = read_le32(input, 0);
    let input2 = read_le32(input, len - 4);
    let bitflip = read_le64(secret, 8) ^ read_le64(secret, 16);
    let input64 = u64::from(input2).wrapping_add(u64::from(input1) << 32);
    let keyed = input64 ^ bitflip;
    rrmxmx(keyed, len as u64)
}

#[inline]
fn hash_len_9to16(input: &[u8], secret: &[u8]) -> u64 {
    let len = input.len();
    let bitflip1 = read_le64(secret, 24) ^ read_le64(secret, 32);
    let bitflip2 = read_le64(secret, 40) ^ read_le64(secret, 48);
    let input_lo = read_le64(input, 0) ^ bitflip1;
    let input_hi = read_le64(input, len - 8) ^ bitflip2;
    let acc = (len as u64)
        .wrapping_add(input_lo.swap_bytes())
        .wrapping_add(input_hi)
        .wrapping_add(mul128_fold64(input_lo, input_hi));
    avalanche(acc)
}

#[inline]
fn hash_len_0to16(input: &[u8], secret: &[u8]) -> u64 {
    let len = input.len();
    if len > 8 {
        hash_len_9to16(input, secret)
    } else if len >= 4 {
        hash_len_4to8(input, secret)
    } else if len > 0 {
        hash_len_1to3(input, secret)
    } else {
        avalanche_xxh64(read_le64(secret, 56) ^ read_le64(secret, 64))
    }
}

#[inline]
fn hash_len_17to128(input: &[u8], secret: &[u8]) -> u64 {
    let len = input.len();
    let mut acc = (len as u64).wrapping_mul(PRIME64_1);
    if len > 32 {
        if len > 64 {
            if len > 96 {
                acc = acc.wrapping_add(mix16b(&input[48..], &secret[96..]));
                acc = acc.wrapping_add(mix16b(&input[len - 64..], &secret[112..]));
            }
            acc = acc.wrapping_add(mix16b(&input[32..], &secret[64..]));
            acc = acc.wrapping_add(mix16b(&input[len - 48..], &secret[80..]));
        }
        acc = acc.wrapping_add(mix16b(&input[16..], &secret[32..]));
        acc = acc.wrapping_add(mix16b(&input[len - 32..], &secret[48..]));
    }
    acc = acc.wrapping_add(mix16b(input, secret));
    acc = acc.wrapping_add(mix16b(&input[len - 16..], &secret[16..]));
    avalanche(acc)
}

#[inline]
fn hash_len_129to240(input: &[u8], secret: &[u8]) -> u64 {
    let len = input.len();
    let mut acc = (len as u64).wrapping_mul(PRIME64_1);
    let nb_rounds = len / 16;
    for i in 0..8 {
        acc = acc.wrapping_add(mix16b(&input[16 * i..], &secret[16 * i..]));
    }
    acc = avalanche(acc);
    for i in 8..nb_rounds {
        acc = acc.wrapping_add(mix16b(
            &input[16 * i..],
            &secret[16 * (i - 8) + MIDSIZE_STARTOFFSET..],
        ));
    }
    acc = acc.wrapping_add(mix16b(
        &input[len - 16..],
        &secret[136 - MIDSIZE_LASTOFFSET..],
    ));
    avalanche(acc)
}

#[inline]
fn xxh3_64bits_short(input: &[u8]) -> u64 {
    let secret = &DEFAULT_SECRET.0;
    let len = input.len();
    if len <= 16 {
        hash_len_0to16(input, secret)
    } else if len <= 128 {
        hash_len_17to128(input, secret)
    } else {
        hash_len_129to240(input, secret)
    }
}

#[inline]
fn accumulate_512_scalar(acc: &mut [u64; 8], input: &[u8], secret: &[u8]) {
    for i in 0..8 {
        let data_val = read_le64(input, i * 8);
        let data_key = data_val ^ read_le64(secret, i * 8);
        acc[i ^ 1] = acc[i ^ 1].wrapping_add(data_val);
        let lo = data_key & 0xFFFF_FFFF;
        let hi = data_key >> 32;
        acc[i] = acc[i].wrapping_add(lo.wrapping_mul(hi));
    }
}

#[inline]
fn scramble_acc_scalar(acc: &mut [u64; 8], secret: &[u8]) {
    for (i, slot) in acc.iter_mut().enumerate() {
        let key = read_le64(secret, i * 8);
        let mut v = *slot;
        v = xorshift64(v, 47);
        v ^= key;
        v = v.wrapping_mul(PRIME32_1);
        *slot = v;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
#[allow(clippy::cast_ptr_alignment)]
unsafe fn accumulate_512_regs_avx2(
    acc0: &mut std::arch::x86_64::__m256i,
    acc1: &mut std::arch::x86_64::__m256i,
    input: *const u8,
    secret: *const u8,
) {
    use std::arch::x86_64::{
        __m256i, _mm256_add_epi64, _mm256_loadu_si256, _mm256_mul_epu32, _mm256_shuffle_epi32,
        _mm256_xor_si256,
    };

    // SAFETY: `input` and `secret` each have at least 64 readable bytes; unaligned loads handle any alignment.
    unsafe {
        let d0 = _mm256_loadu_si256(input.cast::<__m256i>());
        let k0 = _mm256_loadu_si256(secret.cast::<__m256i>());
        let dk0 = _mm256_xor_si256(d0, k0);
        let dk0_lo = _mm256_shuffle_epi32::<0x31>(dk0);
        let prod0 = _mm256_mul_epu32(dk0, dk0_lo);
        let swap0 = _mm256_shuffle_epi32::<0x4E>(d0);
        *acc0 = _mm256_add_epi64(prod0, _mm256_add_epi64(*acc0, swap0));

        let d1 = _mm256_loadu_si256(input.add(32).cast::<__m256i>());
        let k1 = _mm256_loadu_si256(secret.add(32).cast::<__m256i>());
        let dk1 = _mm256_xor_si256(d1, k1);
        let dk1_lo = _mm256_shuffle_epi32::<0x31>(dk1);
        let prod1 = _mm256_mul_epu32(dk1, dk1_lo);
        let swap1 = _mm256_shuffle_epi32::<0x4E>(d1);
        *acc1 = _mm256_add_epi64(prod1, _mm256_add_epi64(*acc1, swap1));
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
#[allow(clippy::cast_ptr_alignment)]
unsafe fn scramble_regs_avx2(
    acc0: &mut std::arch::x86_64::__m256i,
    acc1: &mut std::arch::x86_64::__m256i,
    secret_end: *const u8,
) {
    use std::arch::x86_64::{
        __m256i, _mm256_add_epi64, _mm256_loadu_si256, _mm256_mul_epu32, _mm256_set1_epi32,
        _mm256_shuffle_epi32, _mm256_slli_epi64, _mm256_srli_epi64, _mm256_xor_si256,
    };

    let prime32 = _mm256_set1_epi32(PRIME32_1 as i32);
    // SAFETY: `secret_end` points to the last 64 bytes of `DEFAULT_SECRET`.
    unsafe {
        let d0 = _mm256_xor_si256(*acc0, _mm256_srli_epi64::<47>(*acc0));
        let dk0 = _mm256_xor_si256(d0, _mm256_loadu_si256(secret_end.cast::<__m256i>()));
        let dk0_hi = _mm256_shuffle_epi32::<0x31>(dk0);
        *acc0 = _mm256_add_epi64(
            _mm256_mul_epu32(dk0, prime32),
            _mm256_slli_epi64::<32>(_mm256_mul_epu32(dk0_hi, prime32)),
        );

        let d1 = _mm256_xor_si256(*acc1, _mm256_srli_epi64::<47>(*acc1));
        let dk1 = _mm256_xor_si256(d1, _mm256_loadu_si256(secret_end.add(32).cast::<__m256i>()));
        let dk1_hi = _mm256_shuffle_epi32::<0x31>(dk1);
        *acc1 = _mm256_add_epi64(
            _mm256_mul_epu32(dk1, prime32),
            _mm256_slli_epi64::<32>(_mm256_mul_epu32(dk1_hi, prime32)),
        );
    }
}

/// Accumulates `len / 64` full stripes into live YMM accumulators without touching memory for `acc`.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
unsafe fn accumulate_stripes_regs_avx2(
    acc0: &mut std::arch::x86_64::__m256i,
    acc1: &mut std::arch::x86_64::__m256i,
    nb_stripes_so_far: &mut usize,
    mut ptr: *const u8,
    mut len: usize,
) {
    let secret = DEFAULT_SECRET.0.as_ptr();
    // SAFETY: `SECRET_DEFAULT_SIZE - STRIPE_LEN == 128 < 192`.
    let secret_end = unsafe { secret.add(SECRET_DEFAULT_SIZE - STRIPE_LEN) };

    if *nb_stripes_so_far > 0 && len >= STRIPE_LEN {
        let nb_stripes = len / STRIPE_LEN;
        let to_end = NB_STRIPES_PER_BLOCK - *nb_stripes_so_far;
        if nb_stripes >= to_end {
            for s in 0..to_end {
                let sec_off = (*nb_stripes_so_far + s) * SECRET_CONSUME_RATE;
                // SAFETY: `to_end * 64 <= len` and `sec_off + 64 <= 192`.
                unsafe {
                    accumulate_512_regs_avx2(
                        acc0,
                        acc1,
                        ptr.add(s * STRIPE_LEN),
                        secret.add(sec_off),
                    );
                }
            }
            // SAFETY: `secret_end` has 64 readable bytes.
            unsafe { scramble_regs_avx2(acc0, acc1, secret_end) };
            *nb_stripes_so_far = 0;
            // SAFETY: `to_end * 64 <= len`.
            ptr = unsafe { ptr.add(to_end * STRIPE_LEN) };
            len -= to_end * STRIPE_LEN;
        } else {
            for s in 0..nb_stripes {
                let sec_off = (*nb_stripes_so_far + s) * SECRET_CONSUME_RATE;
                // SAFETY: `nb_stripes * 64 <= len` and `sec_off + 64 <= 192`.
                unsafe {
                    accumulate_512_regs_avx2(
                        acc0,
                        acc1,
                        ptr.add(s * STRIPE_LEN),
                        secret.add(sec_off),
                    );
                }
            }
            *nb_stripes_so_far += nb_stripes;
            return;
        }
    }

    while len >= BLOCK_LEN {
        for s in 0..NB_STRIPES_PER_BLOCK {
            // SAFETY: `len >= BLOCK_LEN == 16 * 64` and `s * 8 + 64 <= 192`.
            unsafe {
                accumulate_512_regs_avx2(
                    acc0,
                    acc1,
                    ptr.add(s * STRIPE_LEN),
                    secret.add(s * SECRET_CONSUME_RATE),
                );
            }
        }
        // SAFETY: `secret_end` has 64 readable bytes.
        unsafe { scramble_regs_avx2(acc0, acc1, secret_end) };
        // SAFETY: `len >= BLOCK_LEN`.
        ptr = unsafe { ptr.add(BLOCK_LEN) };
        len -= BLOCK_LEN;
    }

    let rem_stripes = len / STRIPE_LEN;
    for s in 0..rem_stripes {
        // SAFETY: `rem_stripes < 16` and `rem_stripes * 64 <= len`.
        unsafe {
            accumulate_512_regs_avx2(
                acc0,
                acc1,
                ptr.add(s * STRIPE_LEN),
                secret.add(s * SECRET_CONSUME_RATE),
            );
        }
    }
    *nb_stripes_so_far += rem_stripes;
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[allow(clippy::cast_ptr_alignment)]
unsafe fn accumulate_512_avx2(acc: &mut [u64; 8], input: *const u8, secret: *const u8) {
    use std::arch::x86_64::{__m256i, _mm256_loadu_si256, _mm256_storeu_si256};

    let acc_ptr = acc.as_mut_ptr().cast::<__m256i>();
    // SAFETY: `acc` holds 64 bytes; `input` and `secret` hold at least 64 readable bytes.
    unsafe {
        let mut acc0 = _mm256_loadu_si256(acc_ptr);
        let mut acc1 = _mm256_loadu_si256(acc_ptr.add(1));
        accumulate_512_regs_avx2(&mut acc0, &mut acc1, input, secret);
        _mm256_storeu_si256(acc_ptr, acc0);
        _mm256_storeu_si256(acc_ptr.add(1), acc1);
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
#[allow(clippy::cast_ptr_alignment)]
unsafe fn accumulate_stripes_avx2(
    acc: &mut [u64; 8],
    nb_stripes_so_far: &mut usize,
    ptr: *const u8,
    len: usize,
) {
    use std::arch::x86_64::{__m256i, _mm256_loadu_si256, _mm256_storeu_si256};

    let acc_ptr = acc.as_mut_ptr().cast::<__m256i>();
    // SAFETY: `acc` holds 8 `u64` (64 bytes).
    unsafe {
        let mut acc0 = _mm256_loadu_si256(acc_ptr);
        let mut acc1 = _mm256_loadu_si256(acc_ptr.add(1));
        accumulate_stripes_regs_avx2(&mut acc0, &mut acc1, nb_stripes_so_far, ptr, len);
        _mm256_storeu_si256(acc_ptr, acc0);
        _mm256_storeu_si256(acc_ptr.add(1), acc1);
    }
}

fn accumulate_stripes_scalar(acc: &mut [u64; 8], nb_stripes_so_far: &mut usize, mut input: &[u8]) {
    let secret = &DEFAULT_SECRET.0;
    let secret_end = &secret[SECRET_DEFAULT_SIZE - STRIPE_LEN..];

    while input.len() >= STRIPE_LEN {
        let nb_stripes = input.len() / STRIPE_LEN;
        let to_end = NB_STRIPES_PER_BLOCK - *nb_stripes_so_far;
        if nb_stripes >= to_end {
            for s in 0..to_end {
                let sec_off = (*nb_stripes_so_far + s) * SECRET_CONSUME_RATE;
                accumulate_512_scalar(acc, &input[s * STRIPE_LEN..], &secret[sec_off..]);
            }
            scramble_acc_scalar(acc, secret_end);
            *nb_stripes_so_far = 0;
            input = &input[to_end * STRIPE_LEN..];
        } else {
            for s in 0..nb_stripes {
                let sec_off = (*nb_stripes_so_far + s) * SECRET_CONSUME_RATE;
                accumulate_512_scalar(acc, &input[s * STRIPE_LEN..], &secret[sec_off..]);
            }
            *nb_stripes_so_far += nb_stripes;
            break;
        }
    }
}

#[inline]
fn merge_accs(acc: &[u64; 8], secret: &[u8], start: u64) -> u64 {
    let mut result = start;
    for i in 0..4 {
        let lhs = acc[2 * i] ^ read_le64(secret, 16 * i);
        let rhs = acc[2 * i + 1] ^ read_le64(secret, 16 * i + 8);
        result = result.wrapping_add(mul128_fold64(lhs, rhs));
    }
    avalanche(result)
}

/// Streaming `XXH3_64bits` state (seed 0, default secret).
#[repr(align(64))]
pub(crate) struct Xxh3State {
    acc: [u64; 8],
    buffer: [u8; INTERNAL_BUFFER_SIZE],
    buffered_size: usize,
    nb_stripes_so_far: usize,
    total_len: u64,
    use_avx2: bool,
}

impl Xxh3State {
    /// Creates a new `XXH3_64bits` state using runtime AVX2 detection when available.
    #[must_use]
    pub(crate) fn new() -> Self {
        #[cfg(target_arch = "x86_64")]
        let use_avx2 = std::is_x86_feature_detected!("avx2");
        #[cfg(not(target_arch = "x86_64"))]
        let use_avx2 = false;
        Self::with_avx2(use_avx2)
    }

    /// Creates a new `XXH3_64bits` state with explicit AVX2 selection (used by scalar fallback tests).
    #[must_use]
    pub(crate) fn with_avx2(use_avx2: bool) -> Self {
        #[cfg(target_arch = "x86_64")]
        let allowed = use_avx2 && std::arch::is_x86_feature_detected!("avx2");
        #[cfg(not(target_arch = "x86_64"))]
        let allowed = {
            let _ = use_avx2;
            false
        };
        Self {
            acc: INIT_ACC,
            buffer: [0; INTERNAL_BUFFER_SIZE],
            buffered_size: 0,
            nb_stripes_so_far: 0,
            total_len: 0,
            use_avx2: allowed,
        }
    }

    #[inline]
    fn consume_stripes_slice(
        acc: &mut [u64; 8],
        nb_stripes_so_far: &mut usize,
        use_avx2: bool,
        data: &[u8],
    ) {
        #[cfg(target_arch = "x86_64")]
        if use_avx2 {
            // SAFETY: `use_avx2` is only true when `is_x86_feature_detected!("avx2")` succeeded.
            unsafe {
                accumulate_stripes_avx2(acc, nb_stripes_so_far, data.as_ptr(), data.len());
            }
            return;
        }
        let _ = use_avx2;
        accumulate_stripes_scalar(acc, nb_stripes_so_far, data);
    }

    /// Streams an entire strided 2D video plane directly into YMM accumulators when `row_bytes`
    /// is a multiple of 64, avoiding per-row buffer copies and accumulator reloads.
    ///
    /// # Safety
    /// - Caller must ensure CPU AVX2 support is active.
    /// - `data` must point to `rows` readable rows of `row_bytes` bytes at byte stride `stride`.
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    #[allow(clippy::cast_ptr_alignment)]
    pub(crate) unsafe fn update_plane_avx2(
        &mut self,
        data: *const u8,
        stride: isize,
        row_bytes: usize,
        rows: usize,
    ) {
        use std::arch::x86_64::{__m256i, _mm256_loadu_si256, _mm256_storeu_si256};

        if row_bytes == 0 || rows == 0 {
            return;
        }
        let Some(total_bytes) = row_bytes.checked_mul(rows) else {
            return;
        };
        if stride > 0 && stride.cast_unsigned() == row_bytes {
            // SAFETY: Contiguous plane with `total_bytes` readable bytes; AVX2 is active.
            let slice = unsafe { std::slice::from_raw_parts(data, total_bytes) };
            unsafe { self.update_avx2(slice) };
            return;
        }

        // Fast path: stripe-aligned rows (e.g. 720p/1080p/1440p/4K Y, U, V) in the long XXH3 path.
        if (self.buffered_size == 0 || self.buffered_size == STRIPE_LEN)
            && row_bytes >= STRIPE_LEN
            && row_bytes.is_multiple_of(STRIPE_LEN)
            && self.total_len.saturating_add(total_bytes as u64) > MIDSIZE_MAX as u64
        {
            self.total_len = self.total_len.wrapping_add(total_bytes as u64);
            let acc_ptr = self.acc.as_mut_ptr().cast::<__m256i>();
            // SAFETY: `self.acc` holds 64 bytes; all row slices lie within the caller's plane.
            unsafe {
                let mut acc0 = _mm256_loadu_si256(acc_ptr);
                let mut acc1 = _mm256_loadu_si256(acc_ptr.add(1));

                if self.buffered_size == STRIPE_LEN {
                    accumulate_stripes_regs_avx2(
                        &mut acc0,
                        &mut acc1,
                        &mut self.nb_stripes_so_far,
                        self.buffer.as_ptr(),
                        STRIPE_LEN,
                    );
                }

                for y in 0..rows - 1 {
                    accumulate_stripes_regs_avx2(
                        &mut acc0,
                        &mut acc1,
                        &mut self.nb_stripes_so_far,
                        data.offset(y.cast_signed() * stride),
                        row_bytes,
                    );
                }

                let last_row = data.offset((rows - 1).cast_signed() * stride);
                if row_bytes > STRIPE_LEN {
                    accumulate_stripes_regs_avx2(
                        &mut acc0,
                        &mut acc1,
                        &mut self.nb_stripes_so_far,
                        last_row,
                        row_bytes - STRIPE_LEN,
                    );
                }
                std::ptr::copy_nonoverlapping(
                    last_row.add(row_bytes - STRIPE_LEN),
                    self.buffer.as_mut_ptr(),
                    STRIPE_LEN,
                );
                self.buffered_size = STRIPE_LEN;

                _mm256_storeu_si256(acc_ptr, acc0);
                _mm256_storeu_si256(acc_ptr.add(1), acc1);
            }
            return;
        }

        for y in 0..rows {
            // SAFETY: Each row `y < rows` has `row_bytes` readable bytes at `y * stride`.
            let row = unsafe {
                std::slice::from_raw_parts(data.offset(y.cast_signed() * stride), row_bytes)
            };
            // SAFETY: AVX2 is active in this function.
            unsafe { self.update_avx2(row) };
        }
    }

    /// AVX2-targeted streaming update for callers already executing inside `#[target_feature(enable = "avx2")]`.
    ///
    /// # Safety
    /// Caller must ensure CPU AVX2 support is active.
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    #[inline]
    #[allow(clippy::cast_ptr_alignment)]
    pub(crate) unsafe fn update_avx2(&mut self, mut input: &[u8]) {
        use std::arch::x86_64::{__m256i, _mm256_loadu_si256, _mm256_storeu_si256};

        if input.is_empty() {
            return;
        }
        self.total_len = self.total_len.wrapping_add(input.len() as u64);

        if self.buffered_size + input.len() <= INTERNAL_BUFFER_SIZE {
            self.buffer[self.buffered_size..self.buffered_size + input.len()]
                .copy_from_slice(input);
            self.buffered_size += input.len();
            return;
        }

        // Fast path: buffered state holds an exact 64-byte stripe and `input` is a multiple of 64.
        if (self.buffered_size == 0 || self.buffered_size == STRIPE_LEN)
            && input.len() >= STRIPE_LEN
            && input.len().is_multiple_of(STRIPE_LEN)
            && self.total_len > MIDSIZE_MAX as u64
        {
            let acc_ptr = self.acc.as_mut_ptr().cast::<__m256i>();
            // SAFETY: `self.acc` holds 64 bytes; `input` has at least 64 readable bytes.
            unsafe {
                let mut acc0 = _mm256_loadu_si256(acc_ptr);
                let mut acc1 = _mm256_loadu_si256(acc_ptr.add(1));
                if self.buffered_size == STRIPE_LEN {
                    accumulate_stripes_regs_avx2(
                        &mut acc0,
                        &mut acc1,
                        &mut self.nb_stripes_so_far,
                        self.buffer.as_ptr(),
                        STRIPE_LEN,
                    );
                }
                let head = input.len() - STRIPE_LEN;
                if head > 0 {
                    accumulate_stripes_regs_avx2(
                        &mut acc0,
                        &mut acc1,
                        &mut self.nb_stripes_so_far,
                        input.as_ptr(),
                        head,
                    );
                }
                _mm256_storeu_si256(acc_ptr, acc0);
                _mm256_storeu_si256(acc_ptr.add(1), acc1);
            }
            self.buffer[..STRIPE_LEN].copy_from_slice(&input[input.len() - STRIPE_LEN..]);
            self.buffered_size = STRIPE_LEN;
            return;
        }

        let acc_ptr = self.acc.as_mut_ptr().cast::<__m256i>();
        // SAFETY: `self.acc` holds 64 bytes; load once across both buffer flush and input stripes.
        unsafe {
            let mut acc0 = _mm256_loadu_si256(acc_ptr);
            let mut acc1 = _mm256_loadu_si256(acc_ptr.add(1));

            if self.buffered_size > 0 {
                let load_size = INTERNAL_BUFFER_SIZE - self.buffered_size;
                self.buffer[self.buffered_size..INTERNAL_BUFFER_SIZE]
                    .copy_from_slice(&input[..load_size]);
                input = &input[load_size..];
                accumulate_stripes_regs_avx2(
                    &mut acc0,
                    &mut acc1,
                    &mut self.nb_stripes_so_far,
                    self.buffer.as_ptr(),
                    INTERNAL_BUFFER_SIZE,
                );
                self.buffered_size = 0;
            }

            if input.len() > INTERNAL_BUFFER_SIZE {
                let nb_full_stripes = (input.len() - 1) / STRIPE_LEN;
                let full_bytes = nb_full_stripes * STRIPE_LEN;
                accumulate_stripes_regs_avx2(
                    &mut acc0,
                    &mut acc1,
                    &mut self.nb_stripes_so_far,
                    input.as_ptr(),
                    full_bytes,
                );
                let rem = input.len() - full_bytes;
                if rem < STRIPE_LEN {
                    self.buffer[INTERNAL_BUFFER_SIZE - STRIPE_LEN..]
                        .copy_from_slice(&input[full_bytes - STRIPE_LEN..full_bytes]);
                }
                input = &input[full_bytes..];
            }

            _mm256_storeu_si256(acc_ptr, acc0);
            _mm256_storeu_si256(acc_ptr.add(1), acc1);
        }

        self.buffer[..input.len()].copy_from_slice(input);
        self.buffered_size = input.len();
    }

    /// Feeds `input` bytes into the streaming hash state.
    pub(crate) fn update(&mut self, mut input: &[u8]) {
        if input.is_empty() {
            return;
        }
        self.total_len = self.total_len.wrapping_add(input.len() as u64);

        if self.buffered_size + input.len() <= INTERNAL_BUFFER_SIZE {
            self.buffer[self.buffered_size..self.buffered_size + input.len()]
                .copy_from_slice(input);
            self.buffered_size += input.len();
            return;
        }

        if self.buffered_size > 0 {
            let load_size = INTERNAL_BUFFER_SIZE - self.buffered_size;
            self.buffer[self.buffered_size..INTERNAL_BUFFER_SIZE]
                .copy_from_slice(&input[..load_size]);
            input = &input[load_size..];
            Self::consume_stripes_slice(
                &mut self.acc,
                &mut self.nb_stripes_so_far,
                self.use_avx2,
                &self.buffer,
            );
            self.buffered_size = 0;
        }

        if input.len() > INTERNAL_BUFFER_SIZE {
            let nb_full_stripes = (input.len() - 1) / STRIPE_LEN;
            let full_bytes = nb_full_stripes * STRIPE_LEN;
            Self::consume_stripes_slice(
                &mut self.acc,
                &mut self.nb_stripes_so_far,
                self.use_avx2,
                &input[..full_bytes],
            );
            self.buffer[INTERNAL_BUFFER_SIZE - STRIPE_LEN..]
                .copy_from_slice(&input[full_bytes - STRIPE_LEN..full_bytes]);
            input = &input[full_bytes..];
        }

        self.buffer[..input.len()].copy_from_slice(input);
        self.buffered_size = input.len();
    }

    /// Finalizes and returns the 64-bit `XXH3` digest without mutating the state.
    #[must_use]
    pub(crate) fn digest(&self) -> u64 {
        if self.total_len <= MIDSIZE_MAX as u64 {
            return xxh3_64bits_short(&self.buffer[..self.total_len as usize]);
        }

        let mut acc = self.acc;
        let mut nb_stripes_so_far = self.nb_stripes_so_far;
        let secret = &DEFAULT_SECRET.0;

        if self.buffered_size >= STRIPE_LEN {
            let nb_stripes = (self.buffered_size - 1) / STRIPE_LEN;
            let full_bytes = nb_stripes * STRIPE_LEN;
            Self::consume_stripes_slice(
                &mut acc,
                &mut nb_stripes_so_far,
                self.use_avx2,
                &self.buffer[..full_bytes],
            );

            let last_stripe = &self.buffer[self.buffered_size - STRIPE_LEN..self.buffered_size];
            let last_secret = &secret[SECRET_DEFAULT_SIZE - STRIPE_LEN - SECRET_LASTACC_START..];
            #[cfg(target_arch = "x86_64")]
            if self.use_avx2 {
                // SAFETY: `last_stripe` and `last_secret` each have at least 64 bytes.
                unsafe {
                    accumulate_512_avx2(&mut acc, last_stripe.as_ptr(), last_secret.as_ptr());
                }
            } else {
                accumulate_512_scalar(&mut acc, last_stripe, last_secret);
            }
            #[cfg(not(target_arch = "x86_64"))]
            accumulate_512_scalar(&mut acc, last_stripe, last_secret);
        } else {
            let mut last_stripe = [0u8; STRIPE_LEN];
            let catchup = STRIPE_LEN - self.buffered_size;
            last_stripe[..catchup].copy_from_slice(
                &self.buffer[INTERNAL_BUFFER_SIZE - catchup..INTERNAL_BUFFER_SIZE],
            );
            last_stripe[catchup..].copy_from_slice(&self.buffer[..self.buffered_size]);
            let last_secret = &secret[SECRET_DEFAULT_SIZE - STRIPE_LEN - SECRET_LASTACC_START..];
            #[cfg(target_arch = "x86_64")]
            if self.use_avx2 {
                // SAFETY: `last_stripe` and `last_secret` each have at least 64 bytes.
                unsafe {
                    accumulate_512_avx2(&mut acc, last_stripe.as_ptr(), last_secret.as_ptr());
                }
            } else {
                accumulate_512_scalar(&mut acc, &last_stripe, last_secret);
            }
            #[cfg(not(target_arch = "x86_64"))]
            accumulate_512_scalar(&mut acc, &last_stripe, last_secret);
        }

        merge_accs(
            &acc,
            &secret[SECRET_MERGEACCS_START..],
            self.total_len.wrapping_mul(PRIME64_1),
        )
    }
}

/// One-shot `XXH3_64bits` helper (seed 0, default secret).
#[cfg(test)]
pub(crate) fn xxh3_64bits(input: &[u8]) -> u64 {
    let mut state = Xxh3State::new();
    state.update(input);
    state.digest()
}
