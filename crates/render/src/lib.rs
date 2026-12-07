//! Safe `libass` subtitle rendering and RGBA compositing.

#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use std::path::Path;
use std::sync::{Arc, Weak};
use thiserror::Error;

/// Errors returned by the subtitle renderer.
#[derive(Debug, Error)]
pub enum RenderError {
    #[error("failed to initialize libass library")]
    LibraryInitFailed,
    #[error("failed to initialize libass renderer")]
    RendererInitFailed,
    #[error("failed to parse ASS subtitle track")]
    TrackLoadFailed,
    #[error("subtitle text contains an interior NUL byte")]
    InteriorNul(#[from] std::ffi::NulError),
    #[error("failed to read subtitle file: {0}")]
    Io(#[from] std::io::Error),
    #[error("RGBA frame buffer length mismatch: expected {expected} bytes, got {actual}")]
    FrameSizeMismatch { expected: usize, actual: usize },
}

/// Statistics for a single subtitle render/blend pass.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RenderStats {
    /// Number of non-empty `ASS_Image` glyphs/bitmaps blended.
    pub bitmap_count: usize,
    /// `libass` change flag (`detect_change != 0`).
    pub changed: bool,
}

/// Borrowed descriptor for a single rasterized `ASS_Image` alpha mask.
pub struct AssBitmap<'a> {
    pub dst_x: i32,
    pub dst_y: i32,
    pub width: u32,
    pub height: u32,
    pub stride: usize,
    /// Packed `0xRRGGBBAA` where `AA` is inverted transparency (`0x00` = opaque).
    pub color: u32,
    pub data: &'a [u8],
}

mod ffi {
    use super::{
        AssBitmap, RenderError, RenderStats, blend_rgb_swar, extract_loaded_header, fast_div_255,
        find_events_section_header, find_format_line,
    };
    use libass_sys::{
        ASS_FONTPROVIDER_AUTODETECT, ASS_HINTING_NONE, ASS_Image, ASS_Library, ASS_Renderer,
        ASS_SHAPING_COMPLEX, ASS_Track, ass_add_font, ass_clear_fonts, ass_free_track,
        ass_library_done, ass_library_init, ass_library_version, ass_process_data, ass_read_memory,
        ass_render_frame, ass_renderer_done, ass_renderer_init, ass_set_cache_limits,
        ass_set_extract_fonts, ass_set_fonts, ass_set_fonts_dir, ass_set_frame_size,
        ass_set_hinting, ass_set_message_cb, ass_set_pixel_aspect, ass_set_shaper,
        ass_set_storage_size,
    };
    use std::ffi::CString;
    use std::marker::PhantomData;
    use std::os::raw::{c_char, c_int, c_longlong, c_void};
    use std::ptr::{self, NonNull};

    unsafe extern "C" {
        fn ass_flush_events(track: *mut ASS_Track);
    }

    // SAFETY: Invoked only by `libass` with valid C format pointers (unused here).
    unsafe extern "C" fn silent_log_cb(
        _level: c_int,
        _fmt: *const c_char,
        _args: *mut c_void,
        _data: *mut c_void,
    ) {
    }

    pub(crate) struct RawAssContext {
        library: NonNull<ASS_Library>,
        renderer: Option<NonNull<ASS_Renderer>>,
        track: Option<NonNull<ASS_Track>>,
        parse_buf: Vec<u8>,
        frame_size: (c_int, c_int),
        storage_size: (c_int, c_int),
        par: f64,
        loaded_script: Option<String>,
        loaded_header: Option<String>,
    }

    // SAFETY: `RawAssContext` owns its `ASS_Library`, `ASS_Renderer`, and `ASS_Track`
    // pointers exclusively and only accesses them through `&mut self`.
    unsafe impl Send for RawAssContext {}

    impl RawAssContext {
        fn configure_renderer(
            renderer: NonNull<ASS_Renderer>,
            frame_size: (c_int, c_int),
            storage_size: (c_int, c_int),
            par: f64,
        ) {
            // SAFETY: `renderer` is live and `c"sans-serif"` is a static NUL-terminated C string.
            unsafe {
                ass_set_frame_size(renderer.as_ptr(), frame_size.0, frame_size.1);
                ass_set_storage_size(renderer.as_ptr(), storage_size.0, storage_size.1);
                ass_set_pixel_aspect(renderer.as_ptr(), par);
                ass_set_hinting(renderer.as_ptr(), ASS_HINTING_NONE);
                ass_set_shaper(renderer.as_ptr(), ASS_SHAPING_COMPLEX);
                ass_set_cache_limits(renderer.as_ptr(), 4096, 32);
                ass_set_fonts(
                    renderer.as_ptr(),
                    ptr::null(),
                    c"sans-serif".as_ptr(),
                    ASS_FONTPROVIDER_AUTODETECT,
                    ptr::null(),
                    1,
                );
            }
        }

        pub(crate) fn new(width: u32, height: u32) -> Result<Self, RenderError> {
            // SAFETY: `ass_library_init` has no preconditions and returns either NULL or a valid handle.
            let lib_ptr = unsafe { ass_library_init() };
            let library = NonNull::new(lib_ptr).ok_or(RenderError::LibraryInitFailed)?;

            // SAFETY: `library` is a valid, newly initialized `ASS_Library` handle.
            unsafe {
                ass_set_message_cb(library.as_ptr(), Some(silent_log_cb), ptr::null_mut());
                ass_set_extract_fonts(library.as_ptr(), 1);
            }

            // SAFETY: `library` is valid; `ass_renderer_init` returns NULL on allocation failure.
            let ren_ptr = unsafe { ass_renderer_init(library.as_ptr()) };
            let Some(renderer) = NonNull::new(ren_ptr) else {
                // SAFETY: `library` is valid and must be freed on early error return.
                unsafe { ass_library_done(library.as_ptr()) };
                return Err(RenderError::RendererInitFailed);
            };

            let w = c_int::try_from(width.max(1)).unwrap_or(c_int::MAX);
            let h = c_int::try_from(height.max(1)).unwrap_or(c_int::MAX);
            Self::configure_renderer(renderer, (w, h), (w, h), 1.0);

            Ok(Self {
                library,
                renderer: Some(renderer),
                track: None,
                parse_buf: Vec::new(),
                frame_size: (w, h),
                storage_size: (w, h),
                par: 1.0,
                loaded_script: None,
                loaded_header: None,
            })
        }

        pub(crate) fn version() -> i32 {
            // SAFETY: `ass_library_version` is a stateless C function returning a version integer.
            unsafe { ass_library_version() }
        }

        pub(crate) fn resize(&mut self, width: u32, height: u32) {
            let w = c_int::try_from(width.max(1)).unwrap_or(c_int::MAX);
            let h = c_int::try_from(height.max(1)).unwrap_or(c_int::MAX);
            self.frame_size = (w, h);
            self.storage_size = (w, h);
            let Some(renderer) = self.renderer else {
                return;
            };
            // SAFETY: `renderer` is valid for the lifetime of `self`.
            unsafe {
                ass_set_frame_size(renderer.as_ptr(), w, h);
                ass_set_storage_size(renderer.as_ptr(), w, h);
            }
        }

        pub(crate) fn set_storage_size(&mut self, width: u32, height: u32) {
            let w = c_int::try_from(width.max(1)).unwrap_or(c_int::MAX);
            let h = c_int::try_from(height.max(1)).unwrap_or(c_int::MAX);
            self.storage_size = (w, h);
            let Some(renderer) = self.renderer else {
                return;
            };
            // SAFETY: `renderer` is valid for the lifetime of `self`.
            unsafe {
                ass_set_storage_size(renderer.as_ptr(), w, h);
            }
        }

        pub(crate) fn set_pixel_aspect(&mut self, par: f64) {
            let clamped = if par.is_finite() && par > 0.0 {
                par
            } else {
                1.0
            };
            self.par = clamped;
            let Some(renderer) = self.renderer else {
                return;
            };
            // SAFETY: `renderer` is valid for the lifetime of `self`.
            unsafe {
                ass_set_pixel_aspect(renderer.as_ptr(), clamped);
            }
        }

        pub(crate) fn add_font(&mut self, name: &str, data: &[u8]) -> Result<(), RenderError> {
            let c_name = CString::new(name)?;
            let data_size = c_int::try_from(data.len()).unwrap_or(c_int::MAX);
            // SAFETY: `self.library` is valid, `c_name` is NUL-terminated, and `data` has at least
            // `data_size` readable bytes (libass copies the font buffer internally).
            unsafe {
                ass_add_font(
                    self.library.as_ptr(),
                    c_name.as_ptr(),
                    data.as_ptr().cast::<c_char>(),
                    data_size,
                );
            }
            Ok(())
        }

        pub(crate) fn clear_fonts(&mut self) {
            // Tear down `track` and `renderer` BEFORE `ass_clear_fonts`: libass renderer caches
            // retain raw references into font buffers freed by `ass_clear_fonts`.
            if let Some(old_track) = self.track.take() {
                // SAFETY: `old_track` was owned by `self` and is freed before renderer teardown.
                unsafe { ass_free_track(old_track.as_ptr()) };
            }
            if let Some(renderer) = self.renderer.take() {
                // SAFETY: `renderer` is uniquely owned and freed before `ass_clear_fonts`.
                unsafe { ass_renderer_done(renderer.as_ptr()) };
            }
            // SAFETY: `self.library` is valid and no active renderer/track references cleared fonts.
            unsafe {
                ass_clear_fonts(self.library.as_ptr());
            }
            // SAFETY: `self.library` remains valid; rebuild renderer and re-apply track if loaded.
            if let Some(renderer) =
                NonNull::new(unsafe { ass_renderer_init(self.library.as_ptr()) })
            {
                Self::configure_renderer(renderer, self.frame_size, self.storage_size, self.par);
                self.renderer = Some(renderer);
                if let Some(script) = self.loaded_script.clone() {
                    let _ = self.load_ass_memory(&script);
                }
            }
        }

        pub(crate) fn set_fonts_dir(&mut self, dir: &str) -> Result<(), RenderError> {
            let c_dir = CString::new(dir)?;
            // SAFETY: `self.library` is valid and `c_dir` is NUL-terminated.
            unsafe {
                ass_set_fonts_dir(self.library.as_ptr(), c_dir.as_ptr());
            }
            Ok(())
        }

        pub(crate) fn load_ass_memory(&mut self, content: &str) -> Result<(), RenderError> {
            self.parse_buf.clear();
            self.parse_buf.extend_from_slice(content.as_bytes());
            let buf_len = self.parse_buf.len();

            // SAFETY: `self.library` is valid; `self.parse_buf` is a mutable buffer of length `buf_len`
            // (libass allows temporary modification during parsing and does not retain the pointer),
            // and `c"UTF-8"` is a static NUL-terminated C string.
            let track_ptr = unsafe {
                ass_read_memory(
                    self.library.as_ptr(),
                    self.parse_buf.as_mut_ptr().cast::<c_char>(),
                    buf_len,
                    c"UTF-8".as_ptr(),
                )
            };
            let track = NonNull::new(track_ptr).ok_or(RenderError::TrackLoadFailed)?;
            if let Some(old_track) = self.track.replace(track) {
                // SAFETY: `old_track` was owned by `self` and is no longer referenced.
                unsafe { ass_free_track(old_track.as_ptr()) };
            }
            self.loaded_script = Some(content.to_owned());
            self.loaded_header = Some(extract_loaded_header(content));
            Ok(())
        }

        pub(crate) fn replace_events_raw(&mut self, events: &str) -> Result<(), RenderError> {
            let Some(track) = self.track else {
                return Err(RenderError::TrackLoadFailed);
            };
            let Some(len) = c_int::try_from(events.len()).ok() else {
                return Err(RenderError::TrackLoadFailed);
            };
            // SAFETY: `track` is valid; `ass_flush_events` clears prior events while keeping parsed
            // styles/headers, and `ass_process_data` copies only `events[..len]`.
            unsafe {
                ass_flush_events(track.as_ptr());
                ass_process_data(track.as_ptr(), events.as_ptr().cast::<c_char>(), len);
            }
            if let Some(header) = &mut self.loaded_header {
                let events_hdr = find_events_section_header(events);
                let events_fmt = find_format_line(events);
                let mut combined = String::with_capacity(header.len() + events.len() + 2);
                if let Some((ev_line_start, ev_line_end)) = events_hdr {
                    if events_fmt.is_some() {
                        let prefix_end =
                            find_events_section_header(header).map_or(header.len(), |(s, _)| s);
                        combined.push_str(&header[..prefix_end]);
                        combined.push_str(events);
                        *header = extract_loaded_header(&combined);
                    } else {
                        combined.push_str(header);
                        if !combined.is_empty() && !combined.ends_with('\n') {
                            combined.push('\n');
                        }
                        combined.push_str(&events[..ev_line_start]);
                        combined.push_str(&events[ev_line_end..]);
                    }
                } else if let Some((_, fmt_end)) = events_fmt {
                    let prefix_end =
                        find_events_section_header(header).map_or(header.len(), |(s, _)| s);
                    combined.push_str(&header[..prefix_end]);
                    if !combined.is_empty() && !combined.ends_with('\n') {
                        combined.push('\n');
                    }
                    combined.push_str("[Events]\n");
                    combined.push_str(events);
                    let mut updated_hdr = String::with_capacity(prefix_end + 10 + fmt_end + 1);
                    updated_hdr.push_str(&header[..prefix_end]);
                    if !updated_hdr.is_empty() && !updated_hdr.ends_with('\n') {
                        updated_hdr.push('\n');
                    }
                    updated_hdr.push_str("[Events]\n");
                    updated_hdr.push_str(events[..fmt_end].trim_end_matches(['\r', '\n']));
                    updated_hdr.push('\n');
                    *header = updated_hdr;
                } else {
                    combined.push_str(header);
                    if !combined.is_empty() && !combined.ends_with('\n') {
                        combined.push('\n');
                    }
                    combined.push_str(events);
                }
                self.loaded_script = Some(combined);
            }
            Ok(())
        }

        pub(crate) fn render_images(
            &mut self,
            time_ms: i64,
            on_bitmap: impl FnMut(AssBitmap<'_>),
        ) -> RenderStats {
            let images = self.images(time_ms);
            RenderStats {
                bitmap_count: images.for_each(on_bitmap),
                changed: images.changed,
            }
        }

        pub(crate) fn images(&mut self, time_ms: i64) -> Images<'_> {
            let mut detect_change: c_int = 0;
            let now = c_longlong::from(time_ms);
            let first = match (self.renderer, self.track) {
                (Some(renderer), Some(track)) => {
                    // SAFETY: Both renderer and track are live and initialized.
                    unsafe {
                        ass_render_frame(
                            renderer.as_ptr(),
                            track.as_ptr(),
                            now,
                            &raw mut detect_change,
                        )
                    }
                }
                _ => ptr::null_mut(),
            };
            Images {
                first,
                changed: detect_change != 0,
                context: PhantomData,
            }
        }
    }

    pub(crate) struct Images<'a> {
        first: *mut ASS_Image,
        pub(crate) changed: bool,
        context: PhantomData<&'a RawAssContext>,
    }

    impl Images<'_> {
        pub(crate) fn any_nonempty(&self) -> bool {
            let mut img = self.first;
            while !img.is_null() {
                // SAFETY: `img` is a valid non-null node in `ass_render_frame`'s linked list.
                let node = unsafe { &*img };
                if node.w > 0 && node.h > 0 && node.stride >= node.w && !node.bitmap.is_null() {
                    return true;
                }
                img = node.next;
            }
            false
        }

        pub(crate) fn for_each(&self, mut on_bitmap: impl FnMut(AssBitmap<'_>)) -> usize {
            let mut img = self.first;
            let mut bitmap_count = 0usize;
            while !img.is_null() {
                // SAFETY: `img` is a valid non-null node in the linked list returned by `ass_render_frame`,
                // valid until the next `ass_render_frame` or teardown call.
                let node = unsafe { &*img };
                if node.w > 0 && node.h > 0 && node.stride >= node.w && !node.bitmap.is_null() {
                    let w = node.w.cast_unsigned();
                    let h = node.h.cast_unsigned();
                    if let Ok(stride) = usize::try_from(node.stride)
                        && let Some(len) = stride
                            .checked_mul(h as usize - 1)
                            .and_then(|n| n.checked_add(w as usize))
                        && len <= isize::MAX.cast_unsigned()
                    {
                        // SAFETY: Per libass `ass.h`, `bitmap` has at least `stride * (h - 1) + w <= isize::MAX` readable bytes.
                        let data = unsafe { std::slice::from_raw_parts(node.bitmap, len) };
                        on_bitmap(AssBitmap {
                            dst_x: node.dst_x,
                            dst_y: node.dst_y,
                            width: w,
                            height: h,
                            stride,
                            color: node.color,
                            data,
                        });
                        bitmap_count += 1;
                    }
                }
                img = node.next;
            }

            bitmap_count
        }
    }

    impl Drop for RawAssContext {
        fn drop(&mut self) {
            if let Some(track) = self.track.take() {
                // SAFETY: `track` is uniquely owned by `self` and freed before library/renderer.
                unsafe { ass_free_track(track.as_ptr()) };
            }
            if let Some(renderer) = self.renderer.take() {
                // SAFETY: `renderer` is uniquely owned and freed before `self.library`.
                unsafe { ass_renderer_done(renderer.as_ptr()) };
            }
            // SAFETY: `self.library` is uniquely owned and freed last.
            unsafe { ass_library_done(self.library.as_ptr()) };
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[allow(clippy::cast_possible_truncation)]
    fn blend_row_tail<const TRANSPARENT: bool, const OPAQUE_SRC: bool>(
        src_rem: &[u8],
        dst_rem: &mut [[u8; 4]],
        src_r: u32,
        src_g: u32,
        src_b: u32,
        src_a: u32,
    ) {
        let opaque_px = [src_r as u8, src_g as u8, src_b as u8, 255];
        let src_rgb = u64::from(src_r) | (u64::from(src_g) << 16) | (u64::from(src_b) << 32);
        for (&cov, px) in src_rem.iter().zip(dst_rem.iter_mut()) {
            if cov == 0 {
                continue;
            }
            let alpha = if OPAQUE_SRC {
                u32::from(cov)
            } else {
                fast_div_255(src_a * u32::from(cov))
            };
            if !OPAQUE_SRC && alpha == 0 {
                continue;
            }
            if OPAQUE_SRC && alpha == 255 {
                *px = opaque_px;
            } else {
                let (r, g, b) = blend_rgb_swar(src_rgb, px[0], px[1], px[2], alpha);
                px[0] = r;
                px[1] = g;
                px[2] = b;
                px[3] = if TRANSPARENT {
                    (alpha + fast_div_255(u32::from(px[3]) * (255 - alpha))) as u8
                } else {
                    255
                };
            }
        }
    }

    /// AVX2 8-pixel-at-a-time RGBA alpha blender over all clipped rows, hoisting the
    /// feature dispatch and constant vector setup out of the row loop.
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_possible_wrap,
        clippy::too_many_arguments
    )]
    pub(crate) unsafe fn blend_rows_avx2<const TRANSPARENT: bool, const OPAQUE_SRC: bool>(
        bitmap: &AssBitmap<'_>,
        frame_rgba: &mut [u8],
        top_clip: i64,
        bottom_clip: i64,
        y_start: i64,
        start_src_x: usize,
        cols: usize,
        frame_stride: usize,
        dst_x_start: usize,
        src_r: u32,
        src_g: u32,
        src_b: u32,
        src_a: u32,
    ) {
        use std::arch::x86_64::{
            __m256i, _mm_add_epi16, _mm_cvtepu8_epi16, _mm_cvtsi64_si128, _mm_mullo_epi16,
            _mm_srli_epi16, _mm_srli_si128, _mm_testz_si128, _mm256_add_epi16, _mm256_blendv_epi8,
            _mm256_broadcastq_epi64, _mm256_castsi256_si128, _mm256_cmpgt_epi16,
            _mm256_cvtepu8_epi16, _mm256_extracti128_si256, _mm256_loadu_si256, _mm256_mullo_epi16,
            _mm256_or_si256, _mm256_packs_epi16, _mm256_packus_epi16, _mm256_permute4x64_epi64,
            _mm256_set1_epi16, _mm256_set1_epi32, _mm256_setr_epi8, _mm256_setr_epi16,
            _mm256_setzero_si256, _mm256_shuffle_epi8, _mm256_srli_epi16, _mm256_storeu_si256,
            _mm256_sub_epi16,
        };

        let opaque_u32 = src_r | (src_g << 8) | (src_b << 16) | (255u32 << 24);
        let opaque_v = _mm256_set1_epi32(opaque_u32 as i32);
        let (r, g, b) = (src_r as i16, src_g as i16, src_b as i16);
        let v_src_rgba = _mm256_setr_epi16(r, g, b, 255, r, g, b, 255, r, g, b, 255, r, g, b, 255);
        let v_src_a = _mm256_set1_epi16(src_a as i16);
        let v_128 = _mm256_set1_epi16(128);
        let v_255 = _mm256_set1_epi16(255);
        let v_zero = _mm256_setzero_si256();
        let v_alpha_mask = _mm256_set1_epi32((0xFFu32 << 24) as i32);
        let v_shuffle_alpha = _mm256_setr_epi8(
            0, 1, 0, 1, 0, 1, 0, 1, 2, 3, 2, 3, 2, 3, 2, 3, 4, 5, 4, 5, 4, 5, 4, 5, 6, 7, 6, 7, 6,
            7, 6, 7,
        );

        for dst_y in top_clip..bottom_clip {
            let src_y = usize::try_from(dst_y - y_start).unwrap_or(0);
            let src_row_start = src_y * bitmap.stride + start_src_x;
            let src_row = &bitmap.data[src_row_start..src_row_start + cols];

            let dst_row_start = usize::try_from(dst_y).unwrap_or(0) * frame_stride + dst_x_start;
            let dst_row = &mut frame_rgba[dst_row_start..dst_row_start + cols * 4];
            let (dst_pixels, _) = dst_row.as_chunks_mut::<4>();

            let (src_chunks, src_rem) = src_row.as_chunks::<8>();
            let (dst_chunks, dst_rem) = dst_pixels.as_chunks_mut::<8>();

            for (sc, dc) in src_chunks.iter().zip(dst_chunks.iter_mut()) {
                let cov_u64 = u64::from_ne_bytes(*sc);
                if cov_u64 == 0 {
                    continue;
                }
                if OPAQUE_SRC && cov_u64 == u64::MAX {
                    // `storeu` does not require alignment; libass bitmaps have arbitrary stride/position.
                    #[allow(clippy::cast_ptr_alignment)]
                    let dst_ptr = dc.as_mut_ptr().cast::<__m256i>();
                    // SAFETY: `dc` is `[ [u8; 4]; 8 ]` = 32 contiguous writable bytes.
                    unsafe { _mm256_storeu_si256(dst_ptr, opaque_v) };
                    continue;
                }
                let cov_vec = _mm_cvtsi64_si128(cov_u64 as i64);
                let cov_lanes = _mm_cvtepu8_epi16(cov_vec);
                let alpha_16 = if OPAQUE_SRC {
                    cov_lanes
                } else {
                    let prod = _mm_mullo_epi16(cov_lanes, _mm256_castsi256_si128(v_src_a));
                    let t = _mm_add_epi16(prod, _mm256_castsi256_si128(v_128));
                    _mm_srli_epi16(_mm_add_epi16(t, _mm_srli_epi16(t, 8)), 8)
                };
                if !OPAQUE_SRC && _mm_testz_si128(alpha_16, alpha_16) != 0 {
                    continue;
                }

                // `loadu`/`storeu` do not require alignment; libass bitmaps have arbitrary stride/position.
                #[allow(clippy::cast_ptr_alignment)]
                let dst_ptr = dc.as_mut_ptr().cast::<__m256i>();
                // SAFETY: `dc` is 32 contiguous readable and writable bytes.
                let dst_vec = unsafe { _mm256_loadu_si256(dst_ptr) };

                let dst_lo = _mm256_cvtepu8_epi16(_mm256_castsi256_si128(dst_vec));
                let dst_hi = _mm256_cvtepu8_epi16(_mm256_extracti128_si256(dst_vec, 1));

                let a_lo_exp =
                    _mm256_shuffle_epi8(_mm256_broadcastq_epi64(alpha_16), v_shuffle_alpha);
                let a_hi_exp = _mm256_shuffle_epi8(
                    _mm256_broadcastq_epi64(_mm_srli_si128(alpha_16, 8)),
                    v_shuffle_alpha,
                );

                let inv_lo = _mm256_sub_epi16(v_255, a_lo_exp);
                let inv_hi = _mm256_sub_epi16(v_255, a_hi_exp);

                let t_lo = _mm256_add_epi16(
                    _mm256_add_epi16(
                        _mm256_mullo_epi16(v_src_rgba, a_lo_exp),
                        _mm256_mullo_epi16(dst_lo, inv_lo),
                    ),
                    v_128,
                );
                let res_lo =
                    _mm256_srli_epi16(_mm256_add_epi16(t_lo, _mm256_srli_epi16(t_lo, 8)), 8);

                let t_hi = _mm256_add_epi16(
                    _mm256_add_epi16(
                        _mm256_mullo_epi16(v_src_rgba, a_hi_exp),
                        _mm256_mullo_epi16(dst_hi, inv_hi),
                    ),
                    v_128,
                );
                let res_hi =
                    _mm256_srli_epi16(_mm256_add_epi16(t_hi, _mm256_srli_epi16(t_hi, 8)), 8);

                let packed = _mm256_permute4x64_epi64(_mm256_packus_epi16(res_lo, res_hi), 0xD8);
                let nz_lo = _mm256_cmpgt_epi16(a_lo_exp, v_zero);
                let nz_hi = _mm256_cmpgt_epi16(a_hi_exp, v_zero);
                let nz_mask = _mm256_permute4x64_epi64(_mm256_packs_epi16(nz_lo, nz_hi), 0xD8);

                let blended = if TRANSPARENT {
                    _mm256_blendv_epi8(dst_vec, packed, nz_mask)
                } else {
                    _mm256_blendv_epi8(dst_vec, _mm256_or_si256(packed, v_alpha_mask), nz_mask)
                };
                // SAFETY: `dc` is 32 contiguous writable bytes.
                unsafe { _mm256_storeu_si256(dst_ptr, blended) };
            }

            blend_row_tail::<TRANSPARENT, OPAQUE_SRC>(src_rem, dst_rem, src_r, src_g, src_b, src_a);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn try_blend_rows_avx2<const TRANSPARENT: bool, const OPAQUE_SRC: bool>(
        bitmap: &AssBitmap<'_>,
        frame_rgba: &mut [u8],
        top_clip: i64,
        bottom_clip: i64,
        y_start: i64,
        start_src_x: usize,
        cols: usize,
        frame_stride: usize,
        dst_x_start: usize,
        src_r: u32,
        src_g: u32,
        src_b: u32,
        src_a: u32,
    ) -> bool {
        #[cfg(target_arch = "x86_64")]
        {
            if std::is_x86_feature_detected!("avx2") {
                // SAFETY: AVX2 availability was verified at runtime above.
                unsafe {
                    blend_rows_avx2::<TRANSPARENT, OPAQUE_SRC>(
                        bitmap,
                        frame_rgba,
                        top_clip,
                        bottom_clip,
                        y_start,
                        start_src_x,
                        cols,
                        frame_stride,
                        dst_x_start,
                        src_r,
                        src_g,
                        src_b,
                        src_a,
                    );
                }
                return true;
            }
        }
        false
    }
}

/// Bounds of a tightly packed premultiplied subtitle overlay, in video pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OverlayRect {
    pub x: u32,
    pub y: u32,
    pub right: u32,
    pub bottom: u32,
}

impl OverlayRect {
    fn bitmap(bitmap: &AssBitmap<'_>, width: u32, height: u32) -> Option<Self> {
        let clip =
            |value: i64, limit: u32| u32::try_from(value.clamp(0, i64::from(limit))).unwrap_or(0);
        let x = i64::from(bitmap.dst_x);
        let y = i64::from(bitmap.dst_y);
        let rect = Self {
            x: clip(x, width),
            y: clip(y, height),
            right: clip(x + i64::from(bitmap.width), width),
            bottom: clip(y + i64::from(bitmap.height), height),
        };
        (rect.x < rect.right && rect.y < rect.bottom && bitmap.color & 0xff != 0xff).then_some(rect)
    }

    fn union(self, other: Self) -> Self {
        Self {
            x: self.x.min(other.x),
            y: self.y.min(other.y),
            right: self.right.max(other.right),
            bottom: self.bottom.max(other.bottom),
        }
    }

    #[must_use]
    pub fn width(self) -> u32 {
        self.right.saturating_sub(self.x)
    }

    #[must_use]
    pub fn height(self) -> u32 {
        self.bottom.saturating_sub(self.y)
    }
}

/// One immutable overlay snapshot, shared by all video frames with the same subtitles.
#[derive(Default)]
pub struct SubtitleOverlay {
    rect: OverlayRect,
    rgba: Vec<u8>,
    previous: Weak<Self>,
    dirty: Option<OverlayRect>,
}

impl SubtitleOverlay {
    #[must_use]
    pub fn rect(&self) -> OverlayRect {
        self.rect
    }

    #[must_use]
    pub fn rgba(&self) -> &[u8] {
        &self.rgba
    }
}

#[cfg(feature = "gpu-video")]
impl SubtitleOverlay {
    fn dirty_since(&self, previous: Option<&Arc<Self>>) -> Option<OverlayRect> {
        if previous
            .is_some_and(|previous| std::ptr::eq(Arc::as_ptr(previous), self.previous.as_ptr()))
        {
            self.dirty
        } else {
            Some(self.rect)
        }
    }
}

fn checked_rgba_bytes(width: u32, height: u32) -> Option<usize> {
    (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
}

fn changed_pixels(previous: &SubtitleOverlay, current: &SubtitleOverlay) -> Option<OverlayRect> {
    let rect = current.rect();
    let stride = (rect.width() as usize).checked_mul(4)?;
    if stride == 0 || previous.rgba().len() != current.rgba().len() {
        return (rect.x < rect.right && rect.y < rect.bottom).then_some(rect);
    }
    let mut dirty = None;
    for (row, (before, after)) in previous
        .rgba()
        .chunks_exact(stride)
        .zip(current.rgba().chunks_exact(stride))
        .enumerate()
    {
        if before == after {
            continue;
        }
        let different = || {
            before
                .as_chunks::<4>()
                .0
                .iter()
                .zip(after.as_chunks::<4>().0)
                .map(|(a, b)| a != b)
        };
        let left = u32::try_from(different().position(|diff| diff)?).ok()?;
        let right = u32::try_from(different().rposition(|diff| diff)?).ok()?;
        let y = rect.y + u32::try_from(row).ok()?;
        let row = OverlayRect {
            x: rect.x + left,
            right: rect.x + right + 1,
            y,
            bottom: y + 1,
        };
        dirty = Some(dirty.map_or(row, |bounds: OverlayRect| bounds.union(row)));
    }
    dirty
}

/// High-level safe ASS subtitle renderer backed by `libass`.
pub struct AssSubRenderer {
    ctx: ffi::RawAssContext,
    width: u32,
    height: u32,
    overlay: Option<Arc<SubtitleOverlay>>,
    overlay_valid: bool,
}

impl AssSubRenderer {
    /// Returns the runtime `libass` version integer (`LIBASS_VERSION`).
    #[must_use]
    pub fn libass_version() -> i32 {
        ffi::RawAssContext::version()
    }

    /// Creates a new `libass` renderer configured for the given video dimensions.
    pub fn new(width: u32, height: u32) -> Result<Self, RenderError> {
        let w = width.max(1);
        let h = height.max(1);
        let ctx = ffi::RawAssContext::new(w, h)?;
        Ok(Self {
            ctx,
            width: w,
            height: h,
            overlay: None,
            overlay_valid: false,
        })
    }

    /// Updates the target video frame dimensions.
    pub fn resize(&mut self, width: u32, height: u32) {
        let w = width.max(1);
        let h = height.max(1);
        if self.width != w || self.height != h {
            self.width = w;
            self.height = h;
            self.ctx.resize(w, h);
            self.overlay_valid = false;
        }
    }

    /// Sets the video storage size independently of the output frame size (Aegisub parity for
    /// anamorphic / SAR-scaled video).
    pub fn set_storage_size(&mut self, width: u32, height: u32) {
        self.ctx.set_storage_size(width, height);
        self.overlay_valid = false;
    }

    /// Sets the pixel aspect ratio (`sar_num / sar_den`) used by `libass` (Aegisub parity).
    pub fn set_pixel_aspect(&mut self, par: f64) {
        self.ctx.set_pixel_aspect(par);
        self.overlay_valid = false;
    }

    /// Registers an in-memory font attachment (e.g. MKV embedded TTF/OTF) with `libass`.
    pub fn add_font(&mut self, name: &str, data: &[u8]) -> Result<(), RenderError> {
        self.ctx.add_font(name, data)?;
        self.overlay_valid = false;
        Ok(())
    }

    /// Clears all in-memory font attachments previously added via [`Self::add_font`].
    pub fn clear_fonts(&mut self) {
        self.ctx.clear_fonts();
        self.overlay_valid = false;
    }

    /// Sets an additional directory for `libass` to search for font files.
    pub fn set_fonts_dir(&mut self, dir: &str) -> Result<(), RenderError> {
        self.ctx.set_fonts_dir(dir)?;
        self.overlay_valid = false;
        Ok(())
    }

    /// Loads an ASS script from UTF-8 text in memory.
    pub fn load_ass_memory(&mut self, script: &str) -> Result<(), RenderError> {
        let normalized = script.strip_prefix('\u{FEFF}').unwrap_or(script);
        self.ctx.load_ass_memory(normalized)?;
        self.overlay_valid = false;
        Ok(())
    }

    /// Flushes all existing events on the active `libass` track and feeds new event lines (e.g.
    /// `[Events]\nFormat: ...\nDialogue: ...` or `Dialogue: ...`) directly via `ass_process_data`
    /// without re-parsing `[Script Info]`, `[V4+ Styles]`, or rebuilding fonts.
    pub fn replace_events_raw(&mut self, events: &str) -> Result<(), RenderError> {
        self.ctx.replace_events_raw(events)?;
        self.overlay_valid = false;
        Ok(())
    }

    /// Returns whether `libass` rasterizes at least one non-empty bitmap at `time_ms`,
    /// without allocating or blending an RGBA canvas.
    pub fn has_bitmaps_at(&mut self, time_ms: i64) -> bool {
        let images = self.ctx.images(time_ms);
        if images.changed {
            self.overlay_valid = false;
        }
        images.any_nonempty()
    }

    /// Loads an ASS script file from disk (UTF-8 or UTF-8 with BOM).
    pub fn load_ass_file(&mut self, path: &Path) -> Result<(), RenderError> {
        let bytes = std::fs::read(path)?;
        let text = String::from_utf8_lossy(&bytes);
        self.load_ass_memory(&text)
    }

    /// Rasterizes libass into a premultiplied overlay. Keep the buffer empty when there
    /// are no images, so the caller skips the overlay upload.
    pub fn render_overlay(&mut self, time_ms: i64, rgba: &mut Vec<u8>, width: u32, height: u32) {
        self.resize(width, height);
        self.overlay_valid = false;
        rgba.clear();
        let Some(size) = checked_rgba_bytes(width, height) else {
            return;
        };
        self.ctx.render_images(time_ms, |bitmap| {
            if rgba.is_empty() {
                rgba.resize(size, 0);
            }
            blend_bitmap::<true>(&bitmap, rgba, width, height);
        });
    }

    /// Returns a cropped premultiplied overlay. Reuses the existing snapshot when
    /// libass reports no change since the previous render.
    pub fn subtitle_overlay(
        &mut self,
        time_ms: i64,
        width: u32,
        height: u32,
    ) -> Option<Arc<SubtitleOverlay>> {
        self.resize(width, height);
        let images = self.ctx.images(time_ms);
        if self.overlay_valid && !images.changed {
            return self.overlay.clone();
        }
        self.overlay_valid = true;

        let mut bounds: Option<OverlayRect> = None;
        images.for_each(|bitmap| {
            if let Some(rect) = OverlayRect::bitmap(&bitmap, width, height) {
                bounds = Some(bounds.map_or(rect, |prior| prior.union(rect)));
            }
        });
        let previous = self.overlay.take();
        let rect = bounds?;
        let size = checked_rgba_bytes(rect.width(), rect.height())?;
        let (mut overlay, previous) = match previous.map(Arc::try_unwrap) {
            Some(Ok(buffer)) => (buffer, None),
            Some(Err(shared)) => (SubtitleOverlay::default(), Some(shared)),
            None => (SubtitleOverlay::default(), None),
        };
        overlay.rect = rect;
        overlay.rgba.clear();
        overlay.rgba.resize(size, 0);
        let x = i32::try_from(rect.x).unwrap_or(i32::MAX);
        let y = i32::try_from(rect.y).unwrap_or(i32::MAX);
        images.for_each(|mut bitmap| {
            bitmap.dst_x = bitmap.dst_x.saturating_sub(x);
            bitmap.dst_y = bitmap.dst_y.saturating_sub(y);
            blend_bitmap::<true>(&bitmap, &mut overlay.rgba, rect.width(), rect.height());
        });
        overlay.previous = previous.as_ref().map_or_else(Weak::new, Arc::downgrade);
        overlay.dirty = previous
            .as_ref()
            .filter(|old| old.rect == rect)
            .map_or(Some(rect), |old| changed_pixels(old, &overlay));
        let overlay = Arc::new(overlay);
        self.overlay = Some(Arc::clone(&overlay));
        Some(overlay)
    }

    /// Renders subtitles at `time_ms` and alpha-blends them onto `frame_rgba` (`width * height * 4`).
    pub fn render_and_blend_rgba(
        &mut self,
        time_ms: i64,
        frame_rgba: &mut [u8],
        width: u32,
        height: u32,
    ) -> Result<RenderStats, RenderError> {
        let expected = checked_rgba_bytes(width, height).ok_or(RenderError::FrameSizeMismatch {
            expected: usize::MAX,
            actual: frame_rgba.len(),
        })?;
        if frame_rgba.len() != expected {
            return Err(RenderError::FrameSizeMismatch {
                expected,
                actual: frame_rgba.len(),
            });
        }
        self.resize(width, height);
        self.overlay_valid = false;
        let stats = self.ctx.render_images(time_ms, |bitmap| {
            blend_bitmap_into_rgba(&bitmap, frame_rgba, width, height);
        });
        Ok(stats)
    }
}

fn find_events_section_header(content: &str) -> Option<(usize, usize)> {
    let mut offset = 0usize;
    for line in content.split_inclusive('\n') {
        let end = offset + line.len();
        if line.trim().eq_ignore_ascii_case("[Events]") {
            return Some((offset, end));
        }
        offset = end;
    }
    None
}

fn find_format_line(content: &str) -> Option<(usize, usize)> {
    let mut offset = 0usize;
    for line in content.split_inclusive('\n') {
        let end = offset + line.len();
        if line
            .trim_start()
            .get(..7)
            .is_some_and(|p| p.eq_ignore_ascii_case("format:"))
        {
            return Some((offset, end));
        }
        offset = end;
    }
    None
}

fn extract_loaded_header(content: &str) -> String {
    if let Some((ev_start, ev_end)) = find_events_section_header(content) {
        let before = &content[..ev_start];
        let mut out = String::with_capacity(ev_start + 128);
        out.push_str(before);
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str("[Events]\n");
        if let Some(next_line) = content[ev_end..].split_inclusive('\n').next()
            && next_line
                .trim_start()
                .get(..7)
                .is_some_and(|p| p.eq_ignore_ascii_case("format:"))
        {
            out.push_str(next_line.trim_end_matches(['\r', '\n']));
            out.push('\n');
        }
        out
    } else {
        let mut out = String::with_capacity(content.len() + 10);
        out.push_str(content);
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str("[Events]\n");
        out
    }
}

/// Alpha-blends a single 8-bit coverage `bitmap` onto tightly packed `frame_rgba`.
pub fn blend_rgba_mask(
    bitmap: &AssBitmap<'_>,
    frame_rgba: &mut [u8],
    frame_width: u32,
    frame_height: u32,
) -> Result<(), RenderError> {
    let expected =
        checked_rgba_bytes(frame_width, frame_height).ok_or(RenderError::FrameSizeMismatch {
            expected: usize::MAX,
            actual: frame_rgba.len(),
        })?;
    if frame_rgba.len() != expected {
        return Err(RenderError::FrameSizeMismatch {
            expected,
            actual: frame_rgba.len(),
        });
    }
    if bitmap.width == 0 || bitmap.height == 0 || bitmap.stride < bitmap.width as usize {
        return Ok(());
    }
    let Some(needed_mask) = bitmap
        .stride
        .checked_mul(bitmap.height as usize - 1)
        .and_then(|n| n.checked_add(bitmap.width as usize))
    else {
        return Ok(());
    };
    if bitmap.data.len() < needed_mask {
        return Ok(());
    }
    blend_bitmap_into_rgba(bitmap, frame_rgba, frame_width, frame_height);
    Ok(())
}

/// Alpha-blends a single 8-bit coverage `bitmap` onto a premultiplied transparent overlay
/// (`frame_rgba`, `frame_width * frame_height * 4` bytes).
pub fn blend_rgba_mask_overlay(
    bitmap: &AssBitmap<'_>,
    frame_rgba: &mut [u8],
    frame_width: u32,
    frame_height: u32,
) -> Result<(), RenderError> {
    let expected =
        checked_rgba_bytes(frame_width, frame_height).ok_or(RenderError::FrameSizeMismatch {
            expected: usize::MAX,
            actual: frame_rgba.len(),
        })?;
    if frame_rgba.len() != expected {
        return Err(RenderError::FrameSizeMismatch {
            expected,
            actual: frame_rgba.len(),
        });
    }
    if bitmap.width == 0 || bitmap.height == 0 || bitmap.stride < bitmap.width as usize {
        return Ok(());
    }
    let Some(needed_mask) = bitmap
        .stride
        .checked_mul(bitmap.height as usize - 1)
        .and_then(|n| n.checked_add(bitmap.width as usize))
    else {
        return Ok(());
    };
    if bitmap.data.len() < needed_mask {
        return Ok(());
    }
    blend_bitmap::<true>(bitmap, frame_rgba, frame_width, frame_height);
    Ok(())
}

pub mod color;
pub mod deinterlace;

pub use color::{ColorSpaceMatrix, DeinterlaceField, HdrOutputMode, VideoColorConfig};

#[cfg(feature = "gpu-video")]
pub mod yuv;

pub(crate) fn blend_bitmap_into_rgba(
    bitmap: &AssBitmap<'_>,
    frame: &mut [u8],
    width: u32,
    height: u32,
) {
    blend_bitmap::<false>(bitmap, frame, width, height);
}

fn blend_bitmap<const TRANSPARENT: bool>(
    bitmap: &AssBitmap<'_>,
    frame_rgba: &mut [u8],
    frame_width: u32,
    frame_height: u32,
) {
    let fw = i64::from(frame_width);
    let fh = i64::from(frame_height);

    let x_start = i64::from(bitmap.dst_x);
    let y_start = i64::from(bitmap.dst_y);
    let x_end = x_start + i64::from(bitmap.width);
    let y_end = y_start + i64::from(bitmap.height);

    let left_clip = x_start.max(0);
    let top_clip = y_start.max(0);
    let right_clip = x_end.min(fw);
    let bottom_clip = y_end.min(fh);
    if left_clip >= right_clip || top_clip >= bottom_clip {
        return;
    }

    let src_r = (bitmap.color >> 24) & 0xFF;
    let src_g = (bitmap.color >> 16) & 0xFF;
    let src_b = (bitmap.color >> 8) & 0xFF;
    let src_a = 255 - (bitmap.color & 0xFF);
    if src_a == 0 {
        return;
    }

    let Some(frame_stride) = (frame_width as usize).checked_mul(4) else {
        return;
    };
    let start_src_x = usize::try_from(left_clip - x_start).unwrap_or(0);
    let cols = usize::try_from(right_clip - left_clip).unwrap_or(0);
    let Some(dst_x_start) = usize::try_from(left_clip)
        .ok()
        .and_then(|x| x.checked_mul(4))
    else {
        return;
    };

    if src_a == 255 {
        blend_rows::<TRANSPARENT, true>(
            bitmap,
            frame_rgba,
            top_clip,
            bottom_clip,
            y_start,
            start_src_x,
            cols,
            frame_stride,
            dst_x_start,
            src_r,
            src_g,
            src_b,
            255,
        );
    } else {
        blend_rows::<TRANSPARENT, false>(
            bitmap,
            frame_rgba,
            top_clip,
            bottom_clip,
            y_start,
            start_src_x,
            cols,
            frame_stride,
            dst_x_start,
            src_r,
            src_g,
            src_b,
            src_a,
        );
    }
}

/// Blends 3 RGB channels in parallel in one `u64` (16-bit lanes: `[R, G, B]`), producing results
/// bit-for-bit identical to three `fast_div_255(src_c * alpha + dst_c * inv)` calls.
#[inline]
const fn blend_rgb_swar(src_rgb: u64, dst_r: u8, dst_g: u8, dst_b: u8, alpha: u32) -> (u8, u8, u8) {
    const BIAS_128: u64 = 0x0080_0080_0080;
    const MASK_LO8: u64 = 0x00FF_00FF_00FF;
    let a = alpha as u64;
    let inv = (255 - alpha) as u64;
    let dst_rgb = (dst_r as u64) | ((dst_g as u64) << 16) | ((dst_b as u64) << 32);
    let t = src_rgb * a + dst_rgb * inv + BIAS_128;
    let res = (t + ((t >> 8) & MASK_LO8)) >> 8;
    #[allow(clippy::cast_possible_truncation)]
    (res as u8, (res >> 16) as u8, (res >> 32) as u8)
}

#[allow(clippy::too_many_arguments)]
#[inline]
fn blend_rows<const TRANSPARENT: bool, const OPAQUE_SRC: bool>(
    bitmap: &AssBitmap<'_>,
    frame_rgba: &mut [u8],
    top_clip: i64,
    bottom_clip: i64,
    y_start: i64,
    start_src_x: usize,
    cols: usize,
    frame_stride: usize,
    dst_x_start: usize,
    src_r: u32,
    src_g: u32,
    src_b: u32,
    src_a: u32,
) {
    if ffi::try_blend_rows_avx2::<TRANSPARENT, OPAQUE_SRC>(
        bitmap,
        frame_rgba,
        top_clip,
        bottom_clip,
        y_start,
        start_src_x,
        cols,
        frame_stride,
        dst_x_start,
        src_r,
        src_g,
        src_b,
        src_a,
    ) {
        return;
    }

    #[allow(clippy::cast_possible_truncation)]
    let opaque_px = [src_r as u8, src_g as u8, src_b as u8, 255];
    let src_rgb = u64::from(src_r) | (u64::from(src_g) << 16) | (u64::from(src_b) << 32);

    for dst_y in top_clip..bottom_clip {
        let src_y = usize::try_from(dst_y - y_start).unwrap_or(0);
        let src_row_start = src_y * bitmap.stride + start_src_x;
        let src_row = &bitmap.data[src_row_start..src_row_start + cols];

        let dst_row_start = usize::try_from(dst_y).unwrap_or(0) * frame_stride + dst_x_start;
        let dst_row = &mut frame_rgba[dst_row_start..dst_row_start + cols * 4];
        let (dst_pixels, _) = dst_row.as_chunks_mut::<4>();

        let (src_chunks, src_rem) = src_row.as_chunks::<8>();
        let (dst_chunks, dst_rem) = dst_pixels.as_chunks_mut::<8>();
        for (sc, dc) in src_chunks.iter().zip(dst_chunks.iter_mut()) {
            let word = u64::from_ne_bytes(*sc);
            if word == 0 {
                continue;
            }
            if OPAQUE_SRC && word == u64::MAX {
                dc.fill(opaque_px);
                continue;
            }
            for (&cov, px) in sc.iter().zip(dc.iter_mut()) {
                if cov == 0 {
                    continue;
                }
                let alpha = if OPAQUE_SRC {
                    u32::from(cov)
                } else {
                    fast_div_255(src_a * u32::from(cov))
                };
                if !OPAQUE_SRC && alpha == 0 {
                    continue;
                }
                if OPAQUE_SRC && alpha == 255 {
                    *px = opaque_px;
                } else {
                    let (r, g, b) = blend_rgb_swar(src_rgb, px[0], px[1], px[2], alpha);
                    px[0] = r;
                    px[1] = g;
                    px[2] = b;
                    #[allow(clippy::cast_possible_truncation)]
                    {
                        px[3] = if TRANSPARENT {
                            (alpha + fast_div_255(u32::from(px[3]) * (255 - alpha))) as u8
                        } else {
                            255
                        };
                    }
                }
            }
        }
        for (&cov, px) in src_rem.iter().zip(dst_rem.iter_mut()) {
            if cov == 0 {
                continue;
            }
            let alpha = if OPAQUE_SRC {
                u32::from(cov)
            } else {
                fast_div_255(src_a * u32::from(cov))
            };
            if !OPAQUE_SRC && alpha == 0 {
                continue;
            }
            if OPAQUE_SRC && alpha == 255 {
                *px = opaque_px;
            } else {
                let (r, g, b) = blend_rgb_swar(src_rgb, px[0], px[1], px[2], alpha);
                px[0] = r;
                px[1] = g;
                px[2] = b;
                #[allow(clippy::cast_possible_truncation)]
                {
                    px[3] = if TRANSPARENT {
                        (alpha + fast_div_255(u32::from(px[3]) * (255 - alpha))) as u8
                    } else {
                        255
                    };
                }
            }
        }
    }
}

/// Exact rounded division by 255 (`(x + 127) / 255`) for all `0 <= x <= 65025` without hardware div.
#[inline]
const fn fast_div_255(x: u32) -> u32 {
    let t = x + 128;
    (t + (t >> 8)) >> 8
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blend_reference(
        bitmap: &AssBitmap<'_>,
        frame_rgba: &mut [u8],
        frame_width: u32,
        frame_height: u32,
        transparent: bool,
    ) {
        let fw = i64::from(frame_width);
        let fh = i64::from(frame_height);
        let x_start = i64::from(bitmap.dst_x);
        let y_start = i64::from(bitmap.dst_y);
        let left_clip = x_start.max(0);
        let top_clip = y_start.max(0);
        let right_clip = (x_start + i64::from(bitmap.width)).min(fw);
        let bottom_clip = (y_start + i64::from(bitmap.height)).min(fh);
        if left_clip >= right_clip || top_clip >= bottom_clip {
            return;
        }
        let src_r = (bitmap.color >> 24) & 0xFF;
        let src_g = (bitmap.color >> 16) & 0xFF;
        let src_b = (bitmap.color >> 8) & 0xFF;
        let src_a = 255 - (bitmap.color & 0xFF);
        if src_a == 0 {
            return;
        }
        let frame_stride = (frame_width as usize) * 4;
        let start_src_x = usize::try_from(left_clip - x_start).unwrap_or(0);
        let cols = usize::try_from(right_clip - left_clip).unwrap_or(0);
        let dst_x_start = usize::try_from(left_clip).unwrap_or(0) * 4;
        for dst_y in top_clip..bottom_clip {
            let src_y = usize::try_from(dst_y - y_start).unwrap_or(0);
            let src_row = &bitmap.data
                [src_y * bitmap.stride + start_src_x..src_y * bitmap.stride + start_src_x + cols];
            let dst_row_start = usize::try_from(dst_y).unwrap_or(0) * frame_stride + dst_x_start;
            let dst_row = &mut frame_rgba[dst_row_start..dst_row_start + cols * 4];
            for (i, &cov) in src_row.iter().enumerate() {
                if cov == 0 {
                    continue;
                }
                let alpha = if src_a == 255 {
                    u32::from(cov)
                } else {
                    fast_div_255(src_a * u32::from(cov))
                };
                if alpha == 0 {
                    continue;
                }
                let px = &mut dst_row[i * 4..i * 4 + 4];
                if alpha == 255 {
                    #[allow(clippy::cast_possible_truncation)]
                    {
                        px[0] = src_r as u8;
                        px[1] = src_g as u8;
                        px[2] = src_b as u8;
                    }
                    px[3] = 255;
                } else {
                    let inv = 255 - alpha;
                    let prev_a = px[3];
                    #[allow(clippy::cast_possible_truncation)]
                    {
                        px[0] = fast_div_255(src_r * alpha + u32::from(px[0]) * inv) as u8;
                        px[1] = fast_div_255(src_g * alpha + u32::from(px[1]) * inv) as u8;
                        px[2] = fast_div_255(src_b * alpha + u32::from(px[2]) * inv) as u8;
                        px[3] = if transparent {
                            (alpha + fast_div_255(u32::from(prev_a) * inv)) as u8
                        } else {
                            255
                        };
                    }
                }
            }
        }
    }

    #[test]
    fn alpha_blend_handles_opaque_semi_and_clipping() {
        let mut frame = vec![0u8; 4 * 4 * 4];
        // Opaque red (`0xFF000000`: AA=0x00 means fully opaque in libass)
        let data = [255u8, 128, 0, 255];
        let bmp = AssBitmap {
            dst_x: -1,
            dst_y: 1,
            width: 2,
            height: 2,
            stride: 2,
            color: 0xFF00_0000,
            data: &data,
        };
        blend_bitmap_into_rgba(&bmp, &mut frame, 4, 4);

        // Pixel (0, 1) corresponds to src (1, 0) with cov=128 -> ~50% red
        let p01 = &frame[4 * 4..4 * 4 + 4];
        assert!(p01[0] > 120 && p01[0] < 135, "red={}", p01[0]);
        assert_eq!(p01[1], 0);
        assert_eq!(p01[3], 255);

        // Pixel (0, 2) corresponds to src (1, 1) with cov=255 -> full red
        let p02 = &frame[8 * 4..8 * 4 + 4];
        assert_eq!(p02, &[255, 0, 0, 255]);
    }

    #[test]
    fn blend_rgba_mask_accepts_libass_unpadded_last_row() {
        // stride=4, width=2, height=2 -> valid libass slice length is stride*(h-1)+w = 6 (not 8).
        let data = [255u8, 255, 0, 0, 255, 255];
        let bmp = AssBitmap {
            dst_x: 0,
            dst_y: 0,
            width: 2,
            height: 2,
            stride: 4,
            color: 0x00FF_0000,
            data: &data,
        };
        let mut frame = vec![0u8; 2 * 2 * 4];
        blend_rgba_mask(&bmp, &mut frame, 2, 2).expect("blend unpadded tail");
        for px in frame.as_chunks::<4>().0 {
            assert_eq!(px, &[0, 255, 0, 255]);
        }
    }

    #[test]
    fn blend_rgba_mask_rejects_overflowing_frame_dimensions() {
        let data = [255u8; 4];
        let bmp = AssBitmap {
            dst_x: 0,
            dst_y: 0,
            width: 2,
            height: 2,
            stride: usize::MAX,
            color: 0xFFFF_FF00,
            data: &data,
        };
        let mut frame = vec![0u8; 16];
        // Huge bitmap stride does not panic on overflow.
        blend_rgba_mask(&bmp, &mut frame, 2, 2).expect("overflowing stride skipped");
        blend_rgba_mask_overlay(&bmp, &mut frame, 2, 2).expect("overflowing stride skipped");
        assert!(matches!(
            blend_rgba_mask(&bmp, &mut frame, u32::MAX, u32::MAX),
            Err(RenderError::FrameSizeMismatch { .. })
        ));
    }

    #[test]
    fn blend_bitmap_matches_scalar_reference_for_opaque_transparent_and_dirty_rect() {
        let mut seed = 0xDEAD_BEEF_CAFE_BABEu64;
        let mut next_u32 = || {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            (seed >> 32) as u32
        };
        for case in 0..200 {
            let fw = 1 + (next_u32() % 32);
            let fh = 1 + (next_u32() % 24);
            let bw = next_u32() % 28;
            let bh = next_u32() % 20;
            let stride = bw as usize + (next_u32() % 5) as usize;
            let dst_x = (next_u32() % 48).cast_signed() - 12;
            let dst_y = (next_u32() % 36).cast_signed() - 8;
            let aa = match case % 5 {
                0 => 0x00,
                1 => 0xFF,
                2 => 0xFE,
                3 => 0x20,
                _ => (next_u32() & 0xFF) as u8,
            };
            let color = ((next_u32() & 0xFF) << 24)
                | ((next_u32() & 0xFF) << 16)
                | ((next_u32() & 0xFF) << 8)
                | u32::from(aa);
            let mut mask = vec![0u8; stride * bh as usize];
            for b in &mut mask {
                *b = match next_u32() % 6 {
                    0 => 0,
                    1 => 255,
                    2 => 1,
                    _ => (next_u32() & 0xFF) as u8,
                };
            }
            let bmp = AssBitmap {
                dst_x,
                dst_y,
                width: bw,
                height: bh,
                stride,
                color,
                data: &mask,
            };
            let init: Vec<u8> = (0..(fw as usize * fh as usize * 4))
                .map(|_| (next_u32() & 0xFF) as u8)
                .collect();

            let mut ref_opaque = init.clone();
            let mut fast_opaque = init.clone();
            blend_reference(&bmp, &mut ref_opaque, fw, fh, false);
            blend_bitmap::<false>(&bmp, &mut fast_opaque, fw, fh);
            assert_eq!(fast_opaque, ref_opaque, "opaque mismatch at case {case}");

            let mut ref_trans = init.clone();
            let mut fast_trans = init.clone();
            blend_reference(&bmp, &mut ref_trans, fw, fh, true);
            blend_bitmap::<true>(&bmp, &mut fast_trans, fw, fh);
            assert_eq!(fast_trans, ref_trans, "transparent mismatch at case {case}");

            let rect = OverlayRect {
                x: 0,
                y: 0,
                right: fw,
                bottom: fh,
            };
            let prev = SubtitleOverlay {
                rect,
                rgba: init,
                previous: Weak::new(),
                dirty: None,
            };
            let cur_ref = SubtitleOverlay {
                rect,
                rgba: ref_trans,
                previous: Weak::new(),
                dirty: None,
            };
            let cur_fast = SubtitleOverlay {
                rect,
                rgba: fast_trans,
                previous: Weak::new(),
                dirty: None,
            };
            assert_eq!(
                changed_pixels(&prev, &cur_fast),
                changed_pixels(&prev, &cur_ref),
                "dirty rect mismatch at case {case}"
            );
        }
    }

    #[test]
    fn libass_renders_sample_dialogue() {
        assert!(AssSubRenderer::libass_version() > 0);
        let mut renderer = AssSubRenderer::new(640, 360).expect("create libass renderer");
        let ass = "\
[Script Info]
ScriptType: v4.00+
PlayResX: 640
PlayResY: 360

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Segoe UI,40,&H00FFFFFF,&H000000FF,&H00000000,&H80000000,0,0,0,0,100,100,0,0,1,2,1,2,10,10,20,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:00.50,0:00:02.00,Default,,0,0,0,,Hello Tiếng Việt
";
        renderer.load_ass_memory(ass).expect("load ASS");

        let mut frame = vec![0u8; 640 * 360 * 4];
        let stats_active = renderer
            .render_and_blend_rgba(1000, &mut frame, 640, 360)
            .expect("render active frame");
        assert!(
            stats_active.bitmap_count > 0,
            "expected subtitle bitmaps at t=1000ms"
        );
        assert!(
            frame
                .as_chunks::<4>()
                .0
                .iter()
                .any(|px| px[0] > 0 || px[1] > 0 || px[2] > 0)
        );

        let mut empty_frame = vec![0u8; 640 * 360 * 4];
        let stats_inactive = renderer
            .render_and_blend_rgba(5000, &mut empty_frame, 640, 360)
            .expect("render inactive frame");
        assert_eq!(stats_inactive.bitmap_count, 0);
    }

    #[test]
    fn a07_negative_time_ms_is_not_clamped_to_zero() {
        let mut renderer = AssSubRenderer::new(320, 180).expect("renderer");
        let ass = "\
[Script Info]
ScriptType: v4.00+
PlayResX: 320
PlayResY: 180

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Segoe UI,32,&H00FFFFFF,&H000000FF,&H00000000,&H80000000,0,0,0,0,100,100,0,0,1,1,0,2,10,10,10,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,AtZero
";
        renderer.load_ass_memory(ass).expect("load ass");
        assert!(renderer.has_bitmaps_at(100));
        // Negative PTS before 0:00:00.00 must NOT render frame 0.
        assert!(!renderer.has_bitmaps_at(-500));
    }

    #[test]
    fn a01_clear_fonts_and_a14_replace_events_raw_work_safely() {
        let mut renderer = AssSubRenderer::new(320, 180).expect("renderer");
        renderer
            .add_font("fake.ttf", &[0x00, 0x01, 0x00, 0x00])
            .expect("add font");
        let header_and_ev = "\
[Script Info]
ScriptType: v4.00+
PlayResX: 320
PlayResY: 180

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Segoe UI,32,&H00FFFFFF,&H000000FF,&H00000000,&H80000000,0,0,0,0,100,100,0,0,1,1,0,2,10,10,10,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,FirstLine
";
        renderer.load_ass_memory(header_and_ev).expect("load");
        assert!(renderer.has_bitmaps_at(500));
        renderer.clear_fonts();
        // Post clear_fonts render + replace_events_raw + resize must not UAF or crash.
        assert!(renderer.has_bitmaps_at(500));
        renderer
            .replace_events_raw("Dialogue: 0,0:00:02.00,0:00:03.00,Default,,0,0,0,,SecondLine\n")
            .expect("replace events");
        assert!(!renderer.has_bitmaps_at(500));
        assert!(renderer.has_bitmaps_at(2500));
        renderer.resize(640, 360);
        renderer.clear_fonts();
        assert!(renderer.has_bitmaps_at(2500));
    }

    #[test]
    fn w14_p1_has_bitmaps_at_invalidates_overlay_and_replace_events_preserves_custom_format_and_no_events_header()
     {
        let mut renderer = AssSubRenderer::new(320, 180).expect("renderer");
        let ass = "\
[Script Info]
ScriptType: v4.00+
PlayResX: 320
PlayResY: 180
Title: Literal [Events] in info

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Segoe UI,36,&H00FFFFFF,&H000000FF,&H00000000,&H80000000,0,0,0,0,100,100,0,0,1,1,0,2,10,10,10,1

[Events]
Format: Start, End, Style, Text
Dialogue: 0:00:00.00,0:00:01.00,Default,FirstLine
Dialogue: 0:00:02.00,0:00:03.00,Default,SecondLine
";
        renderer.load_ass_memory(ass).expect("load");
        let ov1 = renderer
            .subtitle_overlay(500, 320, 180)
            .expect("overlay at t=500ms");
        let ov1_snapshot = ov1.rgba().to_vec();
        let ov1_rect = ov1.rect();
        drop(ov1);

        // `has_bitmaps_at` advancing libass to t=1500ms (empty) or t=2500ms (SecondLine) must
        // invalidate cached `overlay_valid` so `subtitle_overlay` never returns stale t=500ms pixels.
        assert!(!renderer.has_bitmaps_at(1500));
        assert!(renderer.subtitle_overlay(1500, 320, 180).is_none());

        let _ = renderer.subtitle_overlay(500, 320, 180).expect("t=500ms");
        assert!(renderer.has_bitmaps_at(2500));
        let ov2 = renderer
            .subtitle_overlay(2500, 320, 180)
            .expect("overlay at t=2500ms");
        assert!(
            ov2.rect() != ov1_rect || ov2.rgba() != ov1_snapshot.as_slice(),
            "subtitle_overlay(2500) returned stale t=500ms overlay after has_bitmaps_at(2500)"
        );
        drop(ov2);

        // Case-insensitive `[events]` + `format:` extraction preserves custom columns cleanly.
        let extracted = extract_loaded_header(
            "[Script Info]\nTitle: Literal [Events]\n[events]\nformat: Start, End, Style, Text\nDialogue: 0:00:00.00,0:00:01.00,Default,Old\n",
        );
        assert!(extracted.ends_with("[Events]\nformat: Start, End, Style, Text\n"));

        // Replacing events with custom 4-column Format and calling clear_fonts() must preserve them.
        renderer
            .replace_events_raw("Dialogue: 0:00:04.00,0:00:05.00,Default,ReplacedCustom\n")
            .expect("replace custom");
        renderer.clear_fonts();
        assert!(!renderer.has_bitmaps_at(500));
        assert!(renderer.has_bitmaps_at(4500));

        // Script initially lacking `[Events]` must preserve replaced events + custom Format across clear_fonts().
        let no_events_script = "\
[Script Info]
ScriptType: v4.00+
PlayResX: 320
PlayResY: 180

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Segoe UI,36,&H00FFFFFF,&H000000FF,&H00000000,&H80000000,0,0,0,0,100,100,0,0,1,1,0,2,10,10,10,1
";
        renderer
            .load_ass_memory(no_events_script)
            .expect("load no-events");
        assert!(!renderer.has_bitmaps_at(500));
        renderer
            .replace_events_raw(
                "[Events]\nFormat: Start, End, Style, Text\nDialogue: 0:00:01.00,0:00:02.00,Default,LateAdded\n",
            )
            .expect("replace on no-events script");
        assert!(renderer.has_bitmaps_at(1500));
        renderer.clear_fonts();
        assert!(
            renderer.has_bitmaps_at(1500),
            "clear_fonts() lost events added after loading a script without [Events]"
        );
    }
}
