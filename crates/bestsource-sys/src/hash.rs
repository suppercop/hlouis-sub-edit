//! Zero-copy video frame hashing (planar and D3D11VA semiplanar NV12/P010LE).
//!
//! Plane order and visible row sizes follow `BestSource`'s `GetHash` (canonical Y, then U, then V).
//! Uses runtime AVX2 feature detection with unaligned loads/stores and a scalar fallback.

#![allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]

use crate::xxh3::Xxh3State;
use std::cell::RefCell;
use std::os::raw::c_int;

struct SemiplanarScratch {
    u_plane: Vec<u8>,
    v_plane: Vec<u8>,
}

impl SemiplanarScratch {
    const fn new() -> Self {
        Self {
            u_plane: Vec::new(),
            v_plane: Vec::new(),
        }
    }
}

thread_local! {
    static HASH_SCRATCH: RefCell<SemiplanarScratch> = const { RefCell::new(SemiplanarScratch::new()) };
}

fn with_scratch<R>(f: impl FnOnce(&mut SemiplanarScratch) -> R) -> R {
    HASH_SCRATCH.with(|cell| {
        if let Ok(mut guard) = cell.try_borrow_mut() {
            f(&mut guard)
        } else {
            let mut local = SemiplanarScratch::new();
            f(&mut local)
        }
    })
}

/// Validates that `rows` rows of `row_bytes` bytes at signed byte stride `stride` will not
/// overflow `isize` pointer arithmetic.
#[inline]
fn valid_strided_plane(stride: isize, row_bytes: usize, rows: usize) -> bool {
    if row_bytes == 0 || rows == 0 {
        return false;
    }
    let max_offset = isize::MAX.cast_unsigned();
    if row_bytes > max_offset {
        return false;
    }
    let Some(span) = (rows - 1).checked_mul(stride.unsigned_abs()) else {
        return false;
    };
    span <= max_offset
        && (stride >= 0 || span <= isize::MIN.unsigned_abs())
        && row_bytes
            .checked_mul(rows)
            .is_some_and(|total| total <= max_offset)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[allow(clippy::too_many_arguments)]
unsafe fn hash_video_planes_avx2(
    planes: *const *const u8,
    strides: *const c_int,
    sample_sizes: *const c_int,
    num_planes: usize,
    width: u32,
    height: u32,
    cw: u32,
    ch: u32,
) -> u64 {
    let mut state = Xxh3State::with_avx2(true);
    for p in 0..num_planes {
        let chroma = p == 1 || p == 2;
        // SAFETY: `p < num_planes`, guaranteed valid by caller contract.
        let sample_size = unsafe { *sample_sizes.add(p) };
        // SAFETY: `p < num_planes`, guaranteed valid by caller contract.
        let stride = unsafe { *strides.add(p) } as isize;
        // SAFETY: `p < num_planes`, guaranteed valid by caller contract.
        let data = unsafe { *planes.add(p) };
        if data.is_null() || sample_size <= 0 {
            continue;
        }
        let plane_w = width.checked_shr(if chroma { cw } else { 0 }).unwrap_or(0) as usize;
        let Some(row_bytes) = plane_w.checked_mul(sample_size as usize) else {
            continue;
        };
        let plane_h = height.checked_shr(if chroma { ch } else { 0 }).unwrap_or(0) as usize;
        if !valid_strided_plane(stride, row_bytes, plane_h) {
            continue;
        }
        // SAFETY: Plane `p` has `plane_h` readable rows of `row_bytes` at `stride`; AVX2 is active.
        unsafe {
            state.update_plane_avx2(data, stride, row_bytes, plane_h);
        }
    }
    state.digest()
}

/// Hashes decoded planar video frame data in `BestSource`'s canonical plane order.
///
/// # Safety
/// - `planes`, `strides`, and `sample_sizes` must point to at least `num_planes` valid entries.
/// - Each `planes[p]` must point to a valid plane buffer of at least `plane_height` rows with
///   byte stride `strides[p]` and visible row width `plane_width * sample_sizes[p]`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bs_rust_hash_video_planes(
    planes: *const *const u8,
    strides: *const c_int,
    sample_sizes: *const c_int,
    num_planes: c_int,
    width: c_int,
    height: c_int,
    chroma_w: c_int,
    chroma_h: c_int,
) -> u64 {
    if planes.is_null()
        || strides.is_null()
        || sample_sizes.is_null()
        || num_planes <= 0
        || width <= 0
        || height <= 0
    {
        return Xxh3State::new().digest();
    }

    let n_planes = num_planes as usize;
    let cw = chroma_w.max(0) as u32;
    let ch = chroma_h.max(0) as u32;

    #[cfg(target_arch = "x86_64")]
    if std::is_x86_feature_detected!("avx2") {
        // SAFETY: AVX2 support verified above; caller upholds pointer and dimension invariants.
        return unsafe {
            hash_video_planes_avx2(
                planes,
                strides,
                sample_sizes,
                n_planes,
                width as u32,
                height as u32,
                cw,
                ch,
            )
        };
    }

    let mut state = Xxh3State::with_avx2(false);
    for p in 0..n_planes {
        let chroma = p == 1 || p == 2;
        // SAFETY: `p < n_planes`, guaranteed valid by caller contract.
        let sample_size = unsafe { *sample_sizes.add(p) };
        // SAFETY: `p < n_planes`, guaranteed valid by caller contract.
        let stride = unsafe { *strides.add(p) } as isize;
        // SAFETY: `p < n_planes`, guaranteed valid by caller contract.
        let data = unsafe { *planes.add(p) };
        if data.is_null() || sample_size <= 0 {
            continue;
        }
        let plane_w = (width as u32)
            .checked_shr(if chroma { cw } else { 0 })
            .unwrap_or(0) as usize;
        let Some(row_bytes) = plane_w.checked_mul(sample_size as usize) else {
            continue;
        };
        let plane_h = (height as u32)
            .checked_shr(if chroma { ch } else { 0 })
            .unwrap_or(0) as usize;
        if !valid_strided_plane(stride, row_bytes, plane_h) {
            continue;
        }
        let Some(total_bytes) = row_bytes.checked_mul(plane_h) else {
            continue;
        };
        if stride > 0 && (stride as usize) == row_bytes {
            // SAFETY: Contiguous plane with `total_bytes` valid readable bytes.
            let slice = unsafe { std::slice::from_raw_parts(data, total_bytes) };
            state.update(slice);
        } else {
            for y in 0..plane_h {
                // SAFETY: Each row `y < plane_h` lies within the plane buffer at `y * stride`.
                let row = unsafe {
                    std::slice::from_raw_parts(data.offset(y.cast_signed() * stride), row_bytes)
                };
                state.update(row);
            }
        }
    }

    state.digest()
}

/// Scalar NV12 (8-bit semiplanar 4:2:0) hash in canonical planar Y, U, V order.
///
/// # Safety
/// `y_plane` and `uv_plane` must be valid readable buffers for `width x height` NV12 pixels
/// with byte strides `y_stride` and `uv_stride`.
pub(crate) unsafe fn hash_nv12_scalar(
    y_plane: *const u8,
    y_stride: isize,
    uv_plane: *const u8,
    uv_stride: isize,
    width: usize,
    height: usize,
) -> u64 {
    if y_plane.is_null() || !valid_strided_plane(y_stride, width, height) {
        return Xxh3State::with_avx2(false).digest();
    }
    with_scratch(|SemiplanarScratch { u_plane, v_plane }| {
        let mut state = Xxh3State::with_avx2(false);
        let chroma_w = width / 2;
        let chroma_h = height / 2;

        if y_stride > 0 && (y_stride as usize) == width {
            // SAFETY: Contiguous Y plane of `width * height` bytes (validated above).
            let slice = unsafe { std::slice::from_raw_parts(y_plane, width * height) };
            state.update(slice);
        } else {
            for y in 0..height {
                // SAFETY: Row `y` of Y plane has `width` readable bytes.
                let y_row = unsafe {
                    std::slice::from_raw_parts(y_plane.offset(y.cast_signed() * y_stride), width)
                };
                state.update(y_row);
            }
        }

        let Some(uv_row_bytes) = chroma_w.checked_mul(2) else {
            return state.digest();
        };
        let Some(v_len) = chroma_w.checked_mul(chroma_h) else {
            return state.digest();
        };
        if v_len == 0
            || uv_plane.is_null()
            || !valid_strided_plane(uv_stride, uv_row_bytes, chroma_h)
        {
            return state.digest();
        }

        u_plane.resize(chroma_w, 0);
        v_plane.resize(v_len, 0);

        for y in 0..chroma_h {
            // SAFETY: Row `y` of UV plane has `uv_row_bytes` readable bytes.
            let uv = unsafe {
                std::slice::from_raw_parts(
                    uv_plane.offset(y.cast_signed() * uv_stride),
                    uv_row_bytes,
                )
            };
            let v_row = &mut v_plane[y * chroma_w..(y + 1) * chroma_w];
            for x in 0..chroma_w {
                u_plane[x] = uv[2 * x];
                v_row[x] = uv[2 * x + 1];
            }
            state.update(&u_plane[..chroma_w]);
        }
        state.update(&v_plane[..v_len]);
        state.digest()
    })
}

/// Scalar P010LE (10-bit-in-16-bit shifted semiplanar 4:2:0) hash in canonical planar Y, U, V order.
///
/// # Safety
/// `y_plane` and `uv_plane` must be valid readable buffers for `width x height` P010LE pixels
/// with byte strides `y_stride` and `uv_stride`.
pub(crate) unsafe fn hash_p010_scalar(
    y_plane: *const u8,
    y_stride: isize,
    uv_plane: *const u8,
    uv_stride: isize,
    width: usize,
    height: usize,
) -> u64 {
    let Some(y_row_bytes) = width.checked_mul(2) else {
        return Xxh3State::with_avx2(false).digest();
    };
    if y_plane.is_null() || !valid_strided_plane(y_stride, y_row_bytes, height) {
        return Xxh3State::with_avx2(false).digest();
    }
    with_scratch(|SemiplanarScratch { u_plane, v_plane }| {
        let mut state = Xxh3State::with_avx2(false);
        let chroma_w = width / 2;
        let chroma_h = height / 2;

        u_plane.resize(y_row_bytes, 0);
        for y in 0..height {
            // SAFETY: Row `y` of Y plane has `y_row_bytes` readable bytes.
            let y_bytes = unsafe {
                std::slice::from_raw_parts(y_plane.offset(y.cast_signed() * y_stride), y_row_bytes)
            };
            for x in 0..width {
                let val = u16::from_le_bytes([y_bytes[2 * x], y_bytes[2 * x + 1]]) >> 6;
                let le = val.to_le_bytes();
                u_plane[2 * x] = le[0];
                u_plane[2 * x + 1] = le[1];
            }
            state.update(&u_plane[..y_row_bytes]);
        }

        let Some(uv_row_bytes) = chroma_w.checked_mul(4) else {
            return state.digest();
        };
        let Some(v_plane_row_len) = chroma_w.checked_mul(2) else {
            return state.digest();
        };
        let Some(v_len) = v_plane_row_len.checked_mul(chroma_h) else {
            return state.digest();
        };
        if v_len == 0
            || uv_plane.is_null()
            || !valid_strided_plane(uv_stride, uv_row_bytes, chroma_h)
        {
            return state.digest();
        }

        v_plane.resize(v_len, 0);
        for y in 0..chroma_h {
            // SAFETY: Row `y` of UV plane has `uv_row_bytes` readable bytes.
            let chroma_src = unsafe {
                std::slice::from_raw_parts(
                    uv_plane.offset(y.cast_signed() * uv_stride),
                    uv_row_bytes,
                )
            };
            let v_row = &mut v_plane[y * v_plane_row_len..(y + 1) * v_plane_row_len];
            for x in 0..chroma_w {
                let u = u16::from_le_bytes([chroma_src[4 * x], chroma_src[4 * x + 1]]) >> 6;
                let v = u16::from_le_bytes([chroma_src[4 * x + 2], chroma_src[4 * x + 3]]) >> 6;
                let u_le = u.to_le_bytes();
                let v_le = v.to_le_bytes();
                u_plane[2 * x] = u_le[0];
                u_plane[2 * x + 1] = u_le[1];
                v_row[2 * x] = v_le[0];
                v_row[2 * x + 1] = v_le[1];
            }
            state.update(&u_plane[..v_plane_row_len]);
        }
        state.update(&v_plane[..v_len]);
        state.digest()
    })
}

/// Deinterleaves `count` NV12 chroma byte pairs `[U0, V0, U1, V1, ...]` into planar `dst_u` and `dst_v`.
///
/// # Safety
/// - Caller must verify `is_x86_feature_detected!("avx2")`.
/// - `src_uv` must hold `count * 2` readable bytes; `dst_u` and `dst_v` must hold `count` writable bytes.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[allow(clippy::cast_ptr_alignment)]
unsafe fn deinterleave_nv12_uv_avx2(
    src_uv: *const u8,
    dst_u: *mut u8,
    dst_v: *mut u8,
    count: usize,
) {
    use std::arch::x86_64::{
        __m128i, __m256i, _mm_setr_epi8, _mm_storeu_si128, _mm256_add_epi8,
        _mm256_broadcastsi128_si256, _mm256_castsi256_si128, _mm256_loadu_si256,
        _mm256_permute2x128_si256, _mm256_permute4x64_epi64, _mm256_set1_epi8, _mm256_shuffle_epi8,
        _mm256_storeu_si256,
    };

    let u_mask = _mm256_broadcastsi128_si256(_mm_setr_epi8(
        0, 2, 4, 6, 8, 10, 12, 14, -1, -1, -1, -1, -1, -1, -1, -1,
    ));
    let v_mask = _mm256_add_epi8(u_mask, _mm256_set1_epi8(1));

    let mut x = 0usize;
    while x + 32 <= count {
        // SAFETY: `2 * (x + 32) <= 2 * count`; unaligned ops handle arbitrary pointer alignment.
        unsafe {
            let p0 = _mm256_loadu_si256(src_uv.add(2 * x).cast::<__m256i>());
            let p1 = _mm256_loadu_si256(src_uv.add(2 * x + 32).cast::<__m256i>());
            let u0 = _mm256_permute4x64_epi64::<0xD8>(_mm256_shuffle_epi8(p0, u_mask));
            let u1 = _mm256_permute4x64_epi64::<0xD8>(_mm256_shuffle_epi8(p1, u_mask));
            let v0 = _mm256_permute4x64_epi64::<0xD8>(_mm256_shuffle_epi8(p0, v_mask));
            let v1 = _mm256_permute4x64_epi64::<0xD8>(_mm256_shuffle_epi8(p1, v_mask));
            _mm256_storeu_si256(
                dst_u.add(x).cast::<__m256i>(),
                _mm256_permute2x128_si256::<0x20>(u0, u1),
            );
            _mm256_storeu_si256(
                dst_v.add(x).cast::<__m256i>(),
                _mm256_permute2x128_si256::<0x20>(v0, v1),
            );
        }
        x += 32;
    }
    while x + 16 <= count {
        // SAFETY: `2 * (x + 16) <= 2 * count`.
        unsafe {
            let pixels = _mm256_loadu_si256(src_uv.add(2 * x).cast::<__m256i>());
            let u = _mm256_permute4x64_epi64::<0xD8>(_mm256_shuffle_epi8(pixels, u_mask));
            let v = _mm256_permute4x64_epi64::<0xD8>(_mm256_shuffle_epi8(pixels, v_mask));
            _mm_storeu_si128(dst_u.add(x).cast::<__m128i>(), _mm256_castsi256_si128(u));
            _mm_storeu_si128(dst_v.add(x).cast::<__m128i>(), _mm256_castsi256_si128(v));
        }
        x += 16;
    }
    while x < count {
        // SAFETY: `2 * x + 1 < 2 * count` and `x < count`.
        unsafe {
            *dst_u.add(x) = *src_uv.add(2 * x);
            *dst_v.add(x) = *src_uv.add(2 * x + 1);
        }
        x += 1;
    }
}

/// AVX2 NV12 semiplanar hash in canonical planar Y, U, V order.
///
/// # Safety
/// - Caller must verify `is_x86_feature_detected!("avx2")`.
/// - `y_plane` and `uv_plane` must be valid readable buffers for `width x height` NV12 pixels.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[allow(clippy::cast_ptr_alignment)]
unsafe fn hash_nv12_avx2(
    y_plane: *const u8,
    y_stride: isize,
    uv_plane: *const u8,
    uv_stride: isize,
    width: usize,
    height: usize,
) -> u64 {
    if y_plane.is_null() || !valid_strided_plane(y_stride, width, height) {
        return Xxh3State::with_avx2(true).digest();
    }

    with_scratch(|SemiplanarScratch { u_plane, v_plane }| {
        let mut state = Xxh3State::with_avx2(true);
        let chroma_w = width / 2;
        let chroma_h = height / 2;

        // SAFETY: Y plane has `height` readable rows of `width` bytes at `y_stride`; AVX2 is active.
        unsafe {
            state.update_plane_avx2(y_plane, y_stride, width, height);
        }

        let Some(uv_row_bytes) = chroma_w.checked_mul(2) else {
            return state.digest();
        };
        let Some(v_len) = chroma_w.checked_mul(chroma_h) else {
            return state.digest();
        };
        if v_len == 0
            || uv_plane.is_null()
            || !valid_strided_plane(uv_stride, uv_row_bytes, chroma_h)
        {
            return state.digest();
        }

        u_plane.resize(v_len, 0);
        v_plane.resize(v_len, 0);

        if uv_stride > 0 && uv_stride.cast_unsigned() == uv_row_bytes {
            // SAFETY: Tightly packed UV plane holds `v_len` UV pairs contiguously; AVX2 is active.
            unsafe {
                deinterleave_nv12_uv_avx2(
                    uv_plane,
                    u_plane.as_mut_ptr(),
                    v_plane.as_mut_ptr(),
                    v_len,
                );
            }
        } else {
            for y in 0..chroma_h {
                // SAFETY: Row `y` has `uv_row_bytes` readable bytes and plane slices hold `chroma_w`.
                unsafe {
                    let src_uv = uv_plane.offset(y.cast_signed() * uv_stride);
                    deinterleave_nv12_uv_avx2(
                        src_uv,
                        u_plane.as_mut_ptr().add(y * chroma_w),
                        v_plane.as_mut_ptr().add(y * chroma_w),
                        chroma_w,
                    );
                }
            }
        }
        // SAFETY: AVX2 is active; hashing full contiguous U and V planes eliminates per-row flushes.
        unsafe {
            state.update_avx2(&u_plane[..v_len]);
            state.update_avx2(&v_plane[..v_len]);
        }
        state.digest()
    })
}

/// Deinterleaves and right-shifts `count` P010LE `(u16, u16)` chroma pairs by 6 into planar U and V.
///
/// # Safety
/// - Caller must verify `is_x86_feature_detected!("avx2")`.
/// - `src_uv` must hold `count * 4` readable bytes; `dst_u` and `dst_v` must hold `count * 2` writable bytes.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[allow(clippy::cast_ptr_alignment)]
unsafe fn deinterleave_p010_uv_avx2(
    src_uv: *const u8,
    dst_u: *mut u8,
    dst_v: *mut u8,
    count: usize,
) {
    use std::arch::x86_64::{
        __m128i, __m256i, _mm_setr_epi8, _mm_storeu_si128, _mm256_add_epi8,
        _mm256_broadcastsi128_si256, _mm256_castsi256_si128, _mm256_loadu_si256,
        _mm256_permute2x128_si256, _mm256_permute4x64_epi64, _mm256_set1_epi8, _mm256_shuffle_epi8,
        _mm256_srli_epi16, _mm256_storeu_si256,
    };

    let u_mask = _mm256_broadcastsi128_si256(_mm_setr_epi8(
        0, 1, 4, 5, 8, 9, 12, 13, -1, -1, -1, -1, -1, -1, -1, -1,
    ));
    let v_mask = _mm256_add_epi8(u_mask, _mm256_set1_epi8(2));

    let mut x = 0usize;
    while x + 16 <= count {
        // SAFETY: `4 * (x + 16) <= 4 * count` and `2 * (x + 16) <= 2 * count`.
        unsafe {
            let p0 =
                _mm256_srli_epi16::<6>(_mm256_loadu_si256(src_uv.add(4 * x).cast::<__m256i>()));
            let p1 = _mm256_srli_epi16::<6>(_mm256_loadu_si256(
                src_uv.add(4 * x + 32).cast::<__m256i>(),
            ));
            let u0 = _mm256_permute4x64_epi64::<0xD8>(_mm256_shuffle_epi8(p0, u_mask));
            let u1 = _mm256_permute4x64_epi64::<0xD8>(_mm256_shuffle_epi8(p1, u_mask));
            let v0 = _mm256_permute4x64_epi64::<0xD8>(_mm256_shuffle_epi8(p0, v_mask));
            let v1 = _mm256_permute4x64_epi64::<0xD8>(_mm256_shuffle_epi8(p1, v_mask));
            _mm256_storeu_si256(
                dst_u.add(2 * x).cast::<__m256i>(),
                _mm256_permute2x128_si256::<0x20>(u0, u1),
            );
            _mm256_storeu_si256(
                dst_v.add(2 * x).cast::<__m256i>(),
                _mm256_permute2x128_si256::<0x20>(v0, v1),
            );
        }
        x += 16;
    }
    while x + 8 <= count {
        // SAFETY: `4 * (x + 8) <= 4 * count` and `2 * (x + 8) <= 2 * count`.
        unsafe {
            let pixels =
                _mm256_srli_epi16::<6>(_mm256_loadu_si256(src_uv.add(4 * x).cast::<__m256i>()));
            let u = _mm256_permute4x64_epi64::<0xD8>(_mm256_shuffle_epi8(pixels, u_mask));
            let v = _mm256_permute4x64_epi64::<0xD8>(_mm256_shuffle_epi8(pixels, v_mask));
            _mm_storeu_si128(
                dst_u.add(2 * x).cast::<__m128i>(),
                _mm256_castsi256_si128(u),
            );
            _mm_storeu_si128(
                dst_v.add(2 * x).cast::<__m128i>(),
                _mm256_castsi256_si128(v),
            );
        }
        x += 8;
    }
    while x < count {
        // SAFETY: `4 * x + 3 < 4 * count` and `2 * x + 1 < 2 * count`.
        unsafe {
            let u = u16::from_le_bytes([*src_uv.add(4 * x), *src_uv.add(4 * x + 1)]) >> 6;
            let v = u16::from_le_bytes([*src_uv.add(4 * x + 2), *src_uv.add(4 * x + 3)]) >> 6;
            let u_le = u.to_le_bytes();
            let v_le = v.to_le_bytes();
            *dst_u.add(2 * x) = u_le[0];
            *dst_u.add(2 * x + 1) = u_le[1];
            *dst_v.add(2 * x) = v_le[0];
            *dst_v.add(2 * x + 1) = v_le[1];
        }
        x += 1;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[allow(clippy::cast_ptr_alignment)]
unsafe fn shift_p010_y_row_avx2(y_ptr: *const u8, out_ptr: *mut u8, width: usize) {
    use std::arch::x86_64::{__m256i, _mm256_loadu_si256, _mm256_srli_epi16, _mm256_storeu_si256};

    let mut x = 0usize;
    while x + 64 <= width {
        // SAFETY: `2 * (x + 64) <= width * 2`; unaligned loads/stores handle any alignment.
        unsafe {
            let p0 = _mm256_loadu_si256(y_ptr.add(2 * x).cast::<__m256i>());
            let p1 = _mm256_loadu_si256(y_ptr.add(2 * (x + 16)).cast::<__m256i>());
            let p2 = _mm256_loadu_si256(y_ptr.add(2 * (x + 32)).cast::<__m256i>());
            let p3 = _mm256_loadu_si256(y_ptr.add(2 * (x + 48)).cast::<__m256i>());
            _mm256_storeu_si256(
                out_ptr.add(2 * x).cast::<__m256i>(),
                _mm256_srli_epi16::<6>(p0),
            );
            _mm256_storeu_si256(
                out_ptr.add(2 * (x + 16)).cast::<__m256i>(),
                _mm256_srli_epi16::<6>(p1),
            );
            _mm256_storeu_si256(
                out_ptr.add(2 * (x + 32)).cast::<__m256i>(),
                _mm256_srli_epi16::<6>(p2),
            );
            _mm256_storeu_si256(
                out_ptr.add(2 * (x + 48)).cast::<__m256i>(),
                _mm256_srli_epi16::<6>(p3),
            );
        }
        x += 64;
    }
    while x + 16 <= width {
        // SAFETY: `2 * (x + 16) <= width * 2`; unaligned load/store.
        unsafe {
            let pixels = _mm256_loadu_si256(y_ptr.add(2 * x).cast::<__m256i>());
            _mm256_storeu_si256(
                out_ptr.add(2 * x).cast::<__m256i>(),
                _mm256_srli_epi16::<6>(pixels),
            );
        }
        x += 16;
    }
    while x < width {
        // SAFETY: `2 * x + 1 < width * 2`.
        unsafe {
            let val = u16::from_le_bytes([*y_ptr.add(2 * x), *y_ptr.add(2 * x + 1)]) >> 6;
            let le = val.to_le_bytes();
            *out_ptr.add(2 * x) = le[0];
            *out_ptr.add(2 * x + 1) = le[1];
        }
        x += 1;
    }
}

/// AVX2 P010LE semiplanar hash in canonical planar Y, U, V order.
///
/// # Safety
/// - Caller must verify `is_x86_feature_detected!("avx2")`.
/// - `y_plane` and `uv_plane` must be valid readable buffers for `width x height` P010LE pixels.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[allow(clippy::cast_ptr_alignment)]
unsafe fn hash_p010_avx2(
    y_plane: *const u8,
    y_stride: isize,
    uv_plane: *const u8,
    uv_stride: isize,
    width: usize,
    height: usize,
) -> u64 {
    let Some(y_row_bytes) = width.checked_mul(2) else {
        return Xxh3State::with_avx2(true).digest();
    };
    if y_plane.is_null() || !valid_strided_plane(y_stride, y_row_bytes, height) {
        return Xxh3State::with_avx2(true).digest();
    }

    with_scratch(|SemiplanarScratch { u_plane, v_plane }| {
        let mut state = Xxh3State::with_avx2(true);
        let chroma_w = width / 2;
        let chroma_h = height / 2;

        // Batch Y-plane shifts into L2-sized chunks so XXH3 runs on full stripes rather than
        // flushing its internal accumulator between every scanline.
        let batch_rows = (256 * 1024 / y_row_bytes).clamp(1, height);
        u_plane.resize(batch_rows * y_row_bytes, 0);
        let y_contiguous = y_stride > 0 && y_stride.cast_unsigned() == y_row_bytes;
        let mut y = 0usize;
        while y < height {
            let rows_in_chunk = (height - y).min(batch_rows);
            let chunk_bytes = rows_in_chunk * y_row_bytes;
            if y_contiguous {
                // SAFETY: Tightly packed Y chunk holds `rows_in_chunk * width` P010 pixels.
                unsafe {
                    let y_ptr = y_plane.add(y * y_row_bytes);
                    shift_p010_y_row_avx2(y_ptr, u_plane.as_mut_ptr(), rows_in_chunk * width);
                }
            } else {
                for dy in 0..rows_in_chunk {
                    // SAFETY: Row `y + dy` has `y_row_bytes` readable bytes.
                    unsafe {
                        let y_ptr = y_plane.offset((y + dy).cast_signed() * y_stride);
                        shift_p010_y_row_avx2(
                            y_ptr,
                            u_plane.as_mut_ptr().add(dy * y_row_bytes),
                            width,
                        );
                    }
                }
            }
            // SAFETY: AVX2 is active.
            unsafe { state.update_avx2(&u_plane[..chunk_bytes]) };
            y += rows_in_chunk;
        }

        let Some(uv_row_bytes) = chroma_w.checked_mul(4) else {
            return state.digest();
        };
        let Some(v_plane_row_len) = chroma_w.checked_mul(2) else {
            return state.digest();
        };
        let Some(v_len) = v_plane_row_len.checked_mul(chroma_h) else {
            return state.digest();
        };
        if v_len == 0
            || uv_plane.is_null()
            || !valid_strided_plane(uv_stride, uv_row_bytes, chroma_h)
        {
            return state.digest();
        }

        u_plane.resize(v_len, 0);
        v_plane.resize(v_len, 0);
        if uv_stride > 0 && uv_stride.cast_unsigned() == uv_row_bytes {
            // SAFETY: Tightly packed UV plane holds `chroma_w * chroma_h` P010 pairs contiguously.
            unsafe {
                deinterleave_p010_uv_avx2(
                    uv_plane,
                    u_plane.as_mut_ptr(),
                    v_plane.as_mut_ptr(),
                    chroma_w * chroma_h,
                );
            }
        } else {
            for row_idx in 0..chroma_h {
                // SAFETY: Row `row_idx` has `uv_row_bytes` readable bytes.
                unsafe {
                    let src_uv = uv_plane.offset(row_idx.cast_signed() * uv_stride);
                    deinterleave_p010_uv_avx2(
                        src_uv,
                        u_plane.as_mut_ptr().add(row_idx * v_plane_row_len),
                        v_plane.as_mut_ptr().add(row_idx * v_plane_row_len),
                        chroma_w,
                    );
                }
            }
        }
        // SAFETY: AVX2 is active; hashing full contiguous U and V planes eliminates per-row flushes.
        unsafe {
            state.update_avx2(&u_plane[..v_len]);
            state.update_avx2(&v_plane[..v_len]);
        }
        state.digest()
    })
}

/// Hashes a D3D11VA readback display frame (NV12 or P010LE) in canonical planar Y, U, V order
/// using runtime AVX2 dispatch with a scalar fallback.
///
/// # Safety
/// `y_plane` and `uv_plane` must point to valid readable buffers for a `width x height`
/// NV12 (`is_p010 == 0`) or P010LE (`is_p010 != 0`) frame with byte strides `y_stride`/`uv_stride`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bs_rust_hash_display_planes(
    y_plane: *const u8,
    y_stride: c_int,
    uv_plane: *const u8,
    uv_stride: c_int,
    width: c_int,
    height: c_int,
    is_p010: c_int,
) -> u64 {
    if y_plane.is_null() || width <= 0 || height <= 0 {
        return Xxh3State::new().digest();
    }
    let w = width as usize;
    let h = height as usize;
    if (w / 2) > 0 && (h / 2) > 0 && uv_plane.is_null() {
        return Xxh3State::new().digest();
    }
    let ys = y_stride as isize;
    let uvs = uv_stride as isize;

    #[cfg(target_arch = "x86_64")]
    if std::is_x86_feature_detected!("avx2") {
        // SAFETY: AVX2 is verified above; plane pointers and bounds are guaranteed by caller.
        return unsafe {
            if is_p010 != 0 {
                hash_p010_avx2(y_plane, ys, uv_plane, uvs, w, h)
            } else {
                hash_nv12_avx2(y_plane, ys, uv_plane, uvs, w, h)
            }
        };
    }

    // SAFETY: Plane pointers and bounds are guaranteed by caller.
    unsafe {
        if is_p010 != 0 {
            hash_p010_scalar(y_plane, ys, uv_plane, uvs, w, h)
        } else {
            hash_nv12_scalar(y_plane, ys, uv_plane, uvs, w, h)
        }
    }
}
