//! Safe `libass` subtitle rendering and RGBA compositing.

#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use std::path::Path;
use std::sync::{Arc, Weak};
use thiserror::Error;

/// Hard upper bound on a single RGBA/overlay frame buffer (`256 MiB`, well above 8K RGBA
/// `132.7 MiB`, blocking malformed `65535×65535` `16 GiB` allocations).
pub const MAX_FRAME_BYTES: usize = 256 * 1024 * 1024;

/// Maximum disjoint horizontal overlay bands packed separately when merged bbox exceeds 50% area.
pub const MAX_OVERLAY_BANDS: usize = 4;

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
    #[error("video dimensions {width}x{height} exceed GPU texture limit {limit}")]
    DimensionsExceedGpuLimit { width: u32, height: u32, limit: u32 },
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
        AssBitmap, RenderError, RenderStats, blend_rgb_swar, extract_fonts_section_signature,
        extract_loaded_header, fast_div_255, find_events_section_header, find_format_line,
    };
    use libass_sys::{
        ASS_Event, ASS_FONTPROVIDER_AUTODETECT, ASS_HINTING_NONE, ASS_Image, ASS_Library,
        ASS_Renderer, ASS_SHAPING_COMPLEX, ASS_Track, ass_add_font, ass_clear_fonts,
        ass_flush_events, ass_free, ass_free_track, ass_library_done, ass_library_init,
        ass_library_version, ass_process_data, ass_read_memory, ass_render_frame,
        ass_renderer_done, ass_renderer_init, ass_set_cache_limits, ass_set_extract_fonts,
        ass_set_fonts, ass_set_fonts_dir, ass_set_frame_size, ass_set_hinting, ass_set_message_cb,
        ass_set_pixel_aspect, ass_set_shaper, ass_set_storage_size,
    };
    use std::ffi::CString;
    use std::marker::PhantomData;
    use std::os::raw::{c_char, c_int, c_longlong, c_void};
    use std::ptr::{self, NonNull};

    // SAFETY: Invoked only by `libass` with valid C format pointers (unused here).
    unsafe extern "C" fn silent_log_cb(
        _level: c_int,
        _fmt: *const c_char,
        _args: *mut c_void,
        _data: *mut c_void,
    ) {
    }

    const EVENT_SEG_CHUNK: usize = 32;

    pub(crate) struct RawAssContext {
        library: NonNull<ASS_Library>,
        renderer: Option<NonNull<ASS_Renderer>>,
        track: Option<NonNull<ASS_Track>>,
        parse_buf: Vec<u8>,
        frame_size: (c_int, c_int),
        storage_size: (c_int, c_int),
        storage_size_explicit: bool,
        par: f64,
        loaded_initial_script: Option<String>,
        pub(super) loaded_header: Option<String>,
        loaded_events: String,
        events_replaced: bool,
        pub(super) embedded_fonts_sig: Option<u64>,
        #[cfg(test)]
        pub(super) embedded_fonts_clear_count: u64,
        sorted_events: Vec<(i64, i64, usize)>,
        seg_max_end: Vec<i64>,
        seg_leaves: usize,
        cache_lo_ms: i64,
        cache_hi_ms: i64,
        active_events: Vec<usize>,
        scratch_active: Vec<usize>,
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
                storage_size_explicit: false,
                par: 1.0,
                loaded_initial_script: None,
                loaded_header: None,
                loaded_events: String::new(),
                events_replaced: false,
                embedded_fonts_sig: None,
                #[cfg(test)]
                embedded_fonts_clear_count: 0,
                sorted_events: Vec::new(),
                seg_max_end: Vec::new(),
                seg_leaves: 0,
                cache_lo_ms: 1,
                cache_hi_ms: 0,
                active_events: Vec::new(),
                scratch_active: Vec::new(),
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
            if !self.storage_size_explicit {
                self.storage_size = (w, h);
            }
            let Some(renderer) = self.renderer else {
                return;
            };
            // SAFETY: `renderer` is valid for the lifetime of `self`.
            unsafe {
                ass_set_frame_size(renderer.as_ptr(), w, h);
                if !self.storage_size_explicit {
                    ass_set_storage_size(renderer.as_ptr(), w, h);
                }
            }
        }

        pub(crate) fn set_storage_size(&mut self, width: u32, height: u32) -> bool {
            let w = c_int::try_from(width.max(1)).unwrap_or(c_int::MAX);
            let h = c_int::try_from(height.max(1)).unwrap_or(c_int::MAX);
            self.storage_size_explicit = true;
            if self.storage_size == (w, h) {
                return false;
            }
            self.storage_size = (w, h);
            let Some(renderer) = self.renderer else {
                return true;
            };
            // SAFETY: `renderer` is valid for the lifetime of `self`.
            unsafe {
                ass_set_storage_size(renderer.as_ptr(), w, h);
            }
            true
        }

        pub(crate) const fn storage_size(&self) -> (u32, u32) {
            #[allow(clippy::cast_sign_loss)]
            {
                let w = if self.storage_size.0 > 0 {
                    self.storage_size.0 as u32
                } else {
                    0
                };
                let h = if self.storage_size.1 > 0 {
                    self.storage_size.1 as u32
                } else {
                    0
                };
                (w, h)
            }
        }

        pub(crate) const fn pixel_aspect(&self) -> f64 {
            self.par
        }

        pub(crate) const fn has_loaded_track(&self) -> bool {
            self.track.is_some()
        }

        pub(crate) fn set_pixel_aspect(&mut self, par: f64) -> bool {
            let clamped = if par.is_finite() && par > 0.0 {
                par
            } else {
                1.0
            };
            if self.par.to_bits() == clamped.to_bits() {
                return false;
            }
            self.par = clamped;
            let Some(renderer) = self.renderer else {
                return true;
            };
            // SAFETY: `renderer` is valid for the lifetime of `self`.
            unsafe {
                ass_set_pixel_aspect(renderer.as_ptr(), clamped);
            }
            true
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

        fn clear_library_fonts(&mut self) -> Result<(), RenderError> {
            // Tear down `track` and `renderer` BEFORE `ass_clear_fonts`: libass renderer caches
            // retain raw references into font buffers freed by `ass_clear_fonts`.
            if let Some(old_track) = self.track.take() {
                // SAFETY: `old_track` was owned by `self` and is freed before renderer teardown.
                unsafe { ass_free_track(old_track.as_ptr()) };
            }
            self.sorted_events.clear();
            self.seg_max_end.clear();
            self.seg_leaves = 0;
            self.cache_lo_ms = 1;
            self.cache_hi_ms = 0;
            self.active_events.clear();
            self.scratch_active.clear();
            if let Some(renderer) = self.renderer.take() {
                // SAFETY: `renderer` is uniquely owned and freed before `ass_clear_fonts`.
                unsafe { ass_renderer_done(renderer.as_ptr()) };
            }
            // SAFETY: `self.library` is valid and no active renderer/track references cleared fonts.
            unsafe {
                ass_clear_fonts(self.library.as_ptr());
            }
            self.embedded_fonts_sig = None;
            #[cfg(test)]
            {
                self.embedded_fonts_clear_count += 1;
            }
            // SAFETY: `self.library` remains valid; rebuild renderer before returning.
            let renderer = NonNull::new(unsafe { ass_renderer_init(self.library.as_ptr()) })
                .ok_or(RenderError::RendererInitFailed)?;
            Self::configure_renderer(renderer, self.frame_size, self.storage_size, self.par);
            self.renderer = Some(renderer);
            Ok(())
        }

        pub(crate) fn clear_fonts(&mut self) -> Result<(), RenderError> {
            self.clear_library_fonts()?;
            let reload = if self.events_replaced {
                self.loaded_header.as_ref().map(|hdr| {
                    let mut full = String::with_capacity(hdr.len() + self.loaded_events.len() + 1);
                    full.push_str(hdr);
                    if !full.is_empty() && !full.ends_with('\n') {
                        full.push('\n');
                    }
                    full.push_str(&self.loaded_events);
                    full
                })
            } else {
                self.loaded_initial_script.clone()
            };
            if let Some(script) = reload {
                self.load_ass_memory(&script)?;
            }
            Ok(())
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
            let new_fonts_sig = extract_fonts_section_signature(content);
            if self.embedded_fonts_sig.is_some() && self.embedded_fonts_sig != new_fonts_sig {
                self.clear_library_fonts()?;
            }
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
            self.embedded_fonts_sig = new_fonts_sig;
            self.loaded_initial_script = Some(content.to_owned());
            self.loaded_header = Some(extract_loaded_header(content));
            self.loaded_events.clear();
            self.events_replaced = false;
            self.index_track_events();
            Ok(())
        }

        pub(crate) fn replace_events_raw(&mut self, events: &str) -> Result<(), RenderError> {
            let Some(track) = self.track else {
                return Err(RenderError::TrackLoadFailed);
            };
            let Some(len) = c_int::try_from(events.len()).ok() else {
                return Err(RenderError::TrackLoadFailed);
            };
            let events_hdr = find_events_section_header(events);
            // SAFETY: `track` is valid; `ass_flush_events` clears prior events while keeping parsed
            // styles/headers, and `ass_process_data` copies only the specified byte slices.
            // Entering `[Events]` explicitly ensures events are parsed even if the initial script
            // ended in `[Fonts]` or `[Aegisub Project Garbage]`.
            unsafe {
                ass_flush_events(track.as_ptr());
                if events_hdr.is_none() {
                    const EVENTS_HDR: &[u8] = b"[Events]\n";
                    ass_process_data(
                        track.as_ptr(),
                        EVENTS_HDR.as_ptr().cast::<c_char>(),
                        c_int::try_from(EVENTS_HDR.len()).unwrap_or(9),
                    );
                }
                ass_process_data(track.as_ptr(), events.as_ptr().cast::<c_char>(), len);
            }
            if let Some(header) = &mut self.loaded_header {
                self.events_replaced = true;
                if let Some((ev_line_start, ev_line_end)) = events_hdr {
                    if let Some((_, rel_fmt_end)) = find_format_line(&events[ev_line_end..]) {
                        let fmt_end = ev_line_end + rel_fmt_end;
                        let prefix_end =
                            find_events_section_header(header).map_or(header.len(), |(s, _)| s);
                        header.truncate(prefix_end);
                        if !header.is_empty() && !header.ends_with('\n') {
                            header.push('\n');
                        }
                        header.push_str("[Events]\n");
                        header
                            .push_str(events[ev_line_end..fmt_end].trim_end_matches(['\r', '\n']));
                        header.push('\n');
                        self.loaded_events.clear();
                        self.loaded_events.push_str(&events[fmt_end..]);
                    } else {
                        self.loaded_events.clear();
                        self.loaded_events.push_str(&events[..ev_line_start]);
                        self.loaded_events.push_str(&events[ev_line_end..]);
                    }
                } else if let Some((_, fmt_end)) = find_format_line(events) {
                    let prefix_end =
                        find_events_section_header(header).map_or(header.len(), |(s, _)| s);
                    header.truncate(prefix_end);
                    if !header.is_empty() && !header.ends_with('\n') {
                        header.push('\n');
                    }
                    header.push_str("[Events]\n");
                    header.push_str(events[..fmt_end].trim_end_matches(['\r', '\n']));
                    header.push('\n');
                    self.loaded_events.clear();
                    self.loaded_events.push_str(&events[fmt_end..]);
                } else {
                    self.loaded_events.clear();
                    self.loaded_events.push_str(events);
                }
            }
            self.index_track_events();
            Ok(())
        }

        fn index_track_events(&mut self) {
            self.sorted_events.clear();
            self.seg_max_end.clear();
            self.seg_leaves = 0;
            self.cache_lo_ms = 1;
            self.cache_hi_ms = 0;
            self.active_events.clear();
            self.scratch_active.clear();
            let Some(track) = self.track else {
                return;
            };
            // SAFETY: `track` is owned by `self` and live; copy header scalars and drop `track_ref`
            // before mutating per-event `ReadOrder` values below.
            let (n_events, events_ptr) = unsafe {
                let track_ref = &*track.as_ptr();
                (
                    usize::try_from(track_ref.n_events).unwrap_or(0),
                    track_ref.events,
                )
            };
            if n_events == 0 || events_ptr.is_null() {
                return;
            }
            self.sorted_events.reserve(n_events);
            // Pre-reserve both active/scratch sets on track load so steady-state and transition
            // `images(time_ms)` frames never allocate on typical scripts (`alloc_invariants`).
            let prealloc = n_events.min(64);
            self.active_events.reserve(prealloc);
            self.scratch_active.reserve(prealloc);
            for idx in 0..n_events {
                // SAFETY: `idx < n_events` and `events_ptr` points to libass-allocated events.
                let ev: &mut ASS_Event = unsafe { &mut *events_ptr.add(idx) };
                if ev.Duration > 0 {
                    self.sorted_events
                        .push((ev.Start, ev.Start.saturating_add(ev.Duration), idx));
                } else {
                    ev.ReadOrder = c_int::try_from(idx).unwrap_or(c_int::MAX);
                }
            }
            if self.sorted_events.is_empty() {
                return;
            }
            self.sorted_events
                .sort_unstable_by_key(|&(start, _, idx)| (start, idx));
            let num_chunks = self.sorted_events.len().div_ceil(EVENT_SEG_CHUNK);
            let seg_leaves = num_chunks.next_power_of_two();
            self.seg_leaves = seg_leaves;
            self.seg_max_end.resize(seg_leaves * 2, i64::MIN);
            for (rank, &(_, end_ms, idx)) in self.sorted_events.iter().enumerate() {
                // SAFETY: `idx < n_events` was validated above and indices are unique.
                let ev: &mut ASS_Event = unsafe { &mut *events_ptr.add(idx) };
                ev.ReadOrder = c_int::try_from(rank).unwrap_or(c_int::MAX);
                let leaf = seg_leaves + (rank / EVENT_SEG_CHUNK);
                self.seg_max_end[leaf] = self.seg_max_end[leaf].max(end_ms);
            }
            for node in (1..seg_leaves).rev() {
                self.seg_max_end[node] =
                    self.seg_max_end[node * 2].max(self.seg_max_end[node * 2 + 1]);
            }
        }

        fn collect_active_in_chunks(
            &mut self,
            hi: usize,
            now_ms: i64,
            min_active_end: &mut i64,
        ) {
            if self.seg_leaves <= 1 {
                for &(_, end_ms, idx) in &self.sorted_events[..hi] {
                    if end_ms > now_ms {
                        self.scratch_active.push(idx);
                        *min_active_end = (*min_active_end).min(end_ms);
                    }
                }
                return;
            }
            let last_chunk = (hi - 1) / EVENT_SEG_CHUNK;
            let seg_leaves = self.seg_leaves;
            let mut stack = [(0usize, 0usize, 0usize); 64];
            stack[0] = (1, 0, seg_leaves);
            let mut sp = 1usize;
            while sp > 0 {
                sp -= 1;
                let (node, c_lo, c_hi) = stack[sp];
                if c_lo > last_chunk || self.seg_max_end[node] <= now_ms {
                    continue;
                }
                if node >= seg_leaves {
                    let chunk = node - seg_leaves;
                    let ev_lo = chunk * EVENT_SEG_CHUNK;
                    let ev_hi = ((chunk + 1) * EVENT_SEG_CHUNK).min(hi);
                    for &(_, end_ms, idx) in &self.sorted_events[ev_lo..ev_hi] {
                        if end_ms > now_ms {
                            self.scratch_active.push(idx);
                            *min_active_end = (*min_active_end).min(end_ms);
                        }
                    }
                } else {
                    let mid = c_lo + (c_hi - c_lo) / 2;
                    if mid <= last_chunk
                        && self.seg_max_end[node * 2 + 1] > now_ms
                        && sp < stack.len()
                    {
                        stack[sp] = (node * 2 + 1, mid, c_hi);
                        sp += 1;
                    }
                    if self.seg_max_end[node * 2] > now_ms && sp < stack.len() {
                        stack[sp] = (node * 2, c_lo, mid);
                        sp += 1;
                    }
                }
            }
        }

        fn prepare_active_collisions(&mut self, now_ms: i64) {
            let Some(track) = self.track else {
                self.active_events.clear();
                self.cache_lo_ms = 1;
                self.cache_hi_ms = 0;
                return;
            };
            if now_ms >= self.cache_lo_ms && now_ms < self.cache_hi_ms {
                return;
            }
            if self.sorted_events.is_empty() {
                self.active_events.clear();
                self.cache_lo_ms = i64::MIN;
                self.cache_hi_ms = i64::MAX;
                return;
            }
            let hi = self.sorted_events.partition_point(|&(s, _, _)| s <= now_ms);
            let next_start = self.sorted_events.get(hi).map_or(i64::MAX, |e| e.0);
            self.scratch_active.clear();
            let mut min_active_end = i64::MAX;
            if hi > 0 {
                self.collect_active_in_chunks(hi, now_ms, &mut min_active_end);
            }
            self.cache_lo_ms = now_ms;
            self.cache_hi_ms = next_start.min(min_active_end);
            self.scratch_active.sort_unstable();
            if self.scratch_active == self.active_events {
                return;
            }
            // SAFETY: `track` is owned by `self` and live; copy scalars before mutating events.
            let (n_events, events_ptr) = unsafe {
                let track_ref = &*track.as_ptr();
                (
                    usize::try_from(track_ref.n_events).unwrap_or(0),
                    track_ref.events,
                )
            };
            if !events_ptr.is_null() {
                for &idx in self.scratch_active.iter().chain(self.active_events.iter()) {
                    if idx < n_events {
                        // SAFETY: `idx < n_events` and `events_ptr` points to libass-allocated
                        // `ASS_Event` entries. Any non-null `render_priv` belongs to `libass` and
                        // is freed once via `ass_free` then immediately nulled to prevent double-free.
                        unsafe {
                            let ev: &mut ASS_Event = &mut *events_ptr.add(idx);
                            if !ev.render_priv.is_null() {
                                ass_free(ev.render_priv.cast::<c_void>());
                                ev.render_priv = ptr::null_mut();
                            }
                        }
                    }
                }
            }
            std::mem::swap(&mut self.active_events, &mut self.scratch_active);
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
            self.prepare_active_collisions(time_ms);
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

    #[must_use]
    fn area(self) -> u64 {
        u64::from(self.width()) * u64::from(self.height())
    }
}

/// One packed sub-rect inside a multi-band [`SubtitleOverlay`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OverlayRegion {
    pub rect: OverlayRect,
    pub rgba_offset: usize,
}

#[cfg(feature = "gpu-video")]
#[derive(Clone, Copy, Debug)]
pub(crate) struct OverlayUploadSlice {
    pub(crate) rect: OverlayRect,
    pub(crate) rgba_offset: usize,
    pub(crate) dirty: OverlayRect,
}

/// One immutable overlay snapshot, shared by all video frames with the same subtitles.
#[derive(Clone, Default)]
pub struct SubtitleOverlay {
    rect: OverlayRect,
    rgba: Vec<u8>,
    regions: Vec<OverlayRegion>,
    previous: Weak<Self>,
    dirty: Option<OverlayRect>,
    region_dirty: Vec<Option<OverlayRect>>,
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

    #[must_use]
    pub fn regions(&self) -> &[OverlayRegion] {
        &self.regions
    }

    /// Samples premultiplied RGBA `[r, g, b, a]` at video coordinates `(x, y)` regardless of
    /// whether the overlay is stored as a single box or split into disjoint bands.
    #[must_use]
    pub fn sample_at(&self, x: u32, y: u32) -> Option<[u8; 4]> {
        if self.regions.is_empty() {
            return sample_rect_slice(&self.rgba, self.rect, x, y);
        }
        for reg in &self.regions {
            if x >= reg.rect.x && x < reg.rect.right && y >= reg.rect.y && y < reg.rect.bottom {
                let len = checked_rgba_bytes(reg.rect.width(), reg.rect.height())?;
                let slice = self.rgba.get(reg.rgba_offset..reg.rgba_offset + len)?;
                return sample_rect_slice(slice, reg.rect, x, y);
            }
        }
        None
    }
}

fn sample_rect_slice(rgba: &[u8], rect: OverlayRect, x: u32, y: u32) -> Option<[u8; 4]> {
    if x < rect.x || x >= rect.right || y < rect.y || y >= rect.bottom {
        return None;
    }
    let lx = usize::try_from(x - rect.x).ok()?;
    let ly = usize::try_from(y - rect.y).ok()?;
    let rw = usize::try_from(rect.width()).ok()?;
    let off = ly.checked_mul(rw)?.checked_add(lx)?.checked_mul(4)?;
    let sub = rgba.get(off..off + 4)?;
    Some([sub[0], sub[1], sub[2], sub[3]])
}

#[cfg(feature = "gpu-video")]
impl SubtitleOverlay {
    pub(crate) fn active_rects(&self) -> [OverlayRect; MAX_OVERLAY_BANDS] {
        let mut out = [OverlayRect::default(); MAX_OVERLAY_BANDS];
        if self.regions.is_empty() {
            out[0] = self.rect;
        } else {
            for (dst, reg) in out.iter_mut().zip(self.regions.iter()) {
                *dst = reg.rect;
            }
        }
        out
    }

    pub(crate) fn dirty_upload_slices(
        &self,
        previous: Option<&Arc<Self>>,
    ) -> [Option<OverlayUploadSlice>; MAX_OVERLAY_BANDS] {
        let mut out = [None; MAX_OVERLAY_BANDS];
        let is_linked =
            previous.is_some_and(|prev| std::ptr::eq(Arc::as_ptr(prev), self.previous.as_ptr()));
        if self.regions.is_empty() {
            let dirty = if is_linked {
                self.dirty
            } else {
                Some(self.rect)
            };
            if let Some(dirty) = dirty {
                out[0] = Some(OverlayUploadSlice {
                    rect: self.rect,
                    rgba_offset: 0,
                    dirty,
                });
            }
            return out;
        }
        for (i, reg) in self.regions.iter().take(MAX_OVERLAY_BANDS).enumerate() {
            let dirty = if is_linked {
                self.region_dirty.get(i).copied().flatten()
            } else {
                Some(reg.rect)
            };
            if let Some(dirty) = dirty {
                out[i] = Some(OverlayUploadSlice {
                    rect: reg.rect,
                    rgba_offset: reg.rgba_offset,
                    dirty,
                });
            }
        }
        out
    }
}

fn checked_rgba_bytes(width: u32, height: u32) -> Option<usize> {
    (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .filter(|&bytes| bytes <= MAX_FRAME_BYTES)
}

fn changed_pixels_slice(
    prev_rgba: &[u8],
    curr_rgba: &[u8],
    rect: OverlayRect,
) -> Option<OverlayRect> {
    let stride = (rect.width() as usize).checked_mul(4)?;
    if stride == 0 || prev_rgba.len() != curr_rgba.len() {
        return (rect.x < rect.right && rect.y < rect.bottom).then_some(rect);
    }
    let mut dirty = None;
    for (row, (before, after)) in prev_rgba
        .chunks_exact(stride)
        .zip(curr_rgba.chunks_exact(stride))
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

#[cfg(test)]
fn changed_pixels(previous: &SubtitleOverlay, current: &SubtitleOverlay) -> Option<OverlayRect> {
    changed_pixels_slice(previous.rgba(), current.rgba(), current.rect())
}

fn coalesce_band_rects(rects: &mut Vec<OverlayRect>) {
    if rects.len() <= 1 {
        return;
    }
    rects.sort_unstable_by_key(|r| (r.y, r.x));
    let mut write = 0usize;
    for i in 1..rects.len() {
        let next = rects[i];
        if next.y <= rects[write].bottom.saturating_add(16) {
            rects[write] = rects[write].union(next);
        } else {
            write += 1;
            rects[write] = next;
        }
    }
    rects.truncate(write + 1);
    while rects.len() > MAX_OVERLAY_BANDS {
        let mut best_idx = 0usize;
        let mut best_waste = u64::MAX;
        for i in 0..rects.len() - 1 {
            let merged = rects[i].union(rects[i + 1]);
            let waste = merged
                .area()
                .saturating_sub(rects[i].area() + rects[i + 1].area());
            if waste < best_waste {
                best_waste = waste;
                best_idx = i;
            }
        }
        let merged = rects[best_idx].union(rects[best_idx + 1]);
        rects[best_idx] = merged;
        rects.remove(best_idx + 1);
    }
}

/// Computes upright display dimensions `(disp_w, disp_h)` after applying a clockwise Display
/// Matrix rotation (`rotation_deg` normalized mod 360).
#[must_use]
pub const fn display_dimensions_for_rotation(
    coded_w: u32,
    coded_h: u32,
    rotation_deg: i32,
) -> (u32, u32) {
    let norm = rotation_deg.rem_euclid(360);
    if norm == 90 || norm == 270 {
        (coded_h, coded_w)
    } else {
        (coded_w, coded_h)
    }
}

fn map_display_pixel_to_coded(
    dx: u32,
    dy: u32,
    coded_w: u32,
    coded_h: u32,
    norm_deg: i32,
) -> Option<(u32, u32)> {
    match norm_deg {
        90 => {
            let vy = coded_h.checked_sub(1)?.checked_sub(dx)?;
            (dy < coded_w).then_some((dy, vy))
        }
        180 => {
            let vx = coded_w.checked_sub(1)?.checked_sub(dx)?;
            let vy = coded_h.checked_sub(1)?.checked_sub(dy)?;
            Some((vx, vy))
        }
        270 => {
            let vx = coded_w.checked_sub(1)?.checked_sub(dy)?;
            (dx < coded_h).then_some((vx, dx))
        }
        _ => (dx < coded_w && dy < coded_h).then_some((dx, dy)),
    }
}

fn rotate_rect_to_coded(
    rect: OverlayRect,
    coded_w: u32,
    coded_h: u32,
    norm_deg: i32,
) -> Option<OverlayRect> {
    if rect.width() == 0 || rect.height() == 0 {
        return None;
    }
    let coded = match norm_deg {
        90 => {
            if rect.bottom > coded_w || rect.right > coded_h {
                return None;
            }
            OverlayRect {
                x: rect.y,
                right: rect.bottom,
                y: coded_h - rect.right,
                bottom: coded_h - rect.x,
            }
        }
        180 => {
            if rect.right > coded_w || rect.bottom > coded_h {
                return None;
            }
            OverlayRect {
                x: coded_w - rect.right,
                right: coded_w - rect.x,
                y: coded_h - rect.bottom,
                bottom: coded_h - rect.y,
            }
        }
        270 => {
            if rect.right > coded_h || rect.bottom > coded_w {
                return None;
            }
            OverlayRect {
                x: coded_w - rect.bottom,
                right: coded_w - rect.y,
                y: rect.x,
                bottom: rect.right,
            }
        }
        _ => {
            if rect.right > coded_w || rect.bottom > coded_h {
                return None;
            }
            rect
        }
    };
    (coded.width() > 0 && coded.height() > 0).then_some(coded)
}

fn rotate_region_pixels_to_coded(
    src: &[u8],
    disp_rect: OverlayRect,
    coded_rect: OverlayRect,
    coded_w: u32,
    coded_h: u32,
    norm_deg: i32,
    dst: &mut [u8],
) {
    let dw = disp_rect.width() as usize;
    let cw = coded_rect.width() as usize;
    for ly in 0..disp_rect.height() {
        let dy = disp_rect.y + ly;
        let src_row = (ly as usize) * dw * 4;
        for lx in 0..disp_rect.width() {
            let dx = disp_rect.x + lx;
            let Some((vx, vy)) = map_display_pixel_to_coded(dx, dy, coded_w, coded_h, norm_deg)
            else {
                continue;
            };
            if vx < coded_rect.x
                || vx >= coded_rect.right
                || vy < coded_rect.y
                || vy >= coded_rect.bottom
            {
                continue;
            }
            let soff = src_row + (lx as usize) * 4;
            let doff = (((vy - coded_rect.y) as usize) * cw + (vx - coded_rect.x) as usize) * 4;
            if let (Some(sp), Some(dp)) = (src.get(soff..soff + 4), dst.get_mut(doff..doff + 4)) {
                dp.copy_from_slice(sp);
            }
        }
    }
}

fn blend_premultiplied_region_over_rgba(
    src: &[u8],
    rect: OverlayRect,
    frame_rgba: &mut [u8],
    frame_w: u32,
) {
    let rw = rect.width() as usize;
    let fw = frame_w as usize;
    for ry in 0..rect.height() {
        let dst_y = (rect.y + ry) as usize;
        let src_row = (ry as usize) * rw * 4;
        let dst_row = (dst_y * fw + rect.x as usize) * 4;
        for rx in 0..rw {
            let soff = src_row + rx * 4;
            let doff = dst_row + rx * 4;
            let Some(sp) = src.get(soff..soff + 4) else {
                continue;
            };
            let a = u16::from(sp[3]);
            if a == 0 {
                continue;
            }
            let Some(dp) = frame_rgba.get_mut(doff..doff + 4) else {
                continue;
            };
            let inv = 255 - a;
            for ch in 0..3 {
                let blended = u16::from(sp[ch]) + (u16::from(dp[ch]) * inv + 127) / 255;
                #[allow(clippy::cast_possible_truncation)]
                {
                    dp[ch] = blended.min(255) as u8;
                }
            }
            let out_a = a + (u16::from(dp[3]) * inv + 127) / 255;
            #[allow(clippy::cast_possible_truncation)]
            {
                dp[3] = out_a.min(255) as u8;
            }
        }
    }
}

impl SubtitleOverlay {
    /// Transforms an overlay rendered in post-rotation display coordinates back into coded frame
    /// coordinates (`coded_w x coded_h`) so `ui-video` / `HdrSurface` display rotation renders
    /// subtitles upright instead of sideways (`#171`).
    #[must_use]
    pub fn rotated_for_coded_frame(
        &self,
        coded_w: u32,
        coded_h: u32,
        rotation_deg: i32,
    ) -> Option<Self> {
        let norm = rotation_deg.rem_euclid(360);
        if norm == 0 {
            return Some(self.clone());
        }
        let mut out = Self::default();
        if self.regions.is_empty() {
            let coded_rect = rotate_rect_to_coded(self.rect, coded_w, coded_h, norm)?;
            let len = checked_rgba_bytes(coded_rect.width(), coded_rect.height())?;
            if out.rgba.try_reserve_exact(len).is_err() {
                return None;
            }
            out.rgba.resize(len, 0);
            rotate_region_pixels_to_coded(
                &self.rgba,
                self.rect,
                coded_rect,
                coded_w,
                coded_h,
                norm,
                &mut out.rgba,
            );
            out.rect = coded_rect;
            out.dirty = Some(coded_rect);
            return Some(out);
        }

        let mut total_bytes = 0usize;
        let mut bounds: Option<OverlayRect> = None;
        let mut region_pairs = Vec::with_capacity(self.regions.len());
        for reg in &self.regions {
            let Some(coded_rect) = rotate_rect_to_coded(reg.rect, coded_w, coded_h, norm) else {
                continue;
            };
            let len = checked_rgba_bytes(coded_rect.width(), coded_rect.height())?;
            let new_total = total_bytes.checked_add(len)?;
            bounds = Some(bounds.map_or(coded_rect, |b| b.union(coded_rect)));
            out.regions.push(OverlayRegion {
                rect: coded_rect,
                rgba_offset: total_bytes,
            });
            out.region_dirty.push(Some(coded_rect));
            region_pairs.push((reg, coded_rect, total_bytes, len));
            total_bytes = new_total;
        }
        if total_bytes > MAX_FRAME_BYTES || out.rgba.try_reserve_exact(total_bytes).is_err() {
            return None;
        }
        out.rgba.resize(total_bytes, 0);
        out.rect = bounds?;
        for (reg, coded_rect, dst_off, len) in region_pairs {
            let src_len = checked_rgba_bytes(reg.rect.width(), reg.rect.height())?;
            let Some(src_slice) = self.rgba.get(reg.rgba_offset..reg.rgba_offset + src_len) else {
                continue;
            };
            if let Some(dst_slice) = out.rgba.get_mut(dst_off..dst_off + len) {
                rotate_region_pixels_to_coded(
                    src_slice, reg.rect, coded_rect, coded_w, coded_h, norm, dst_slice,
                );
            }
        }
        Some(out)
    }
}

fn populate_banded_overlay(
    overlay: &mut SubtitleOverlay,
    bands: &[OverlayRect],
    previous: Option<&Arc<SubtitleOverlay>>,
    width: u32,
    height: u32,
    images: &ffi::Images<'_>,
) -> bool {
    let mut total_bytes = 0usize;
    for &band in bands {
        let Some(band_bytes) = checked_rgba_bytes(band.width(), band.height()) else {
            return false;
        };
        overlay.regions.push(OverlayRegion {
            rect: band,
            rgba_offset: total_bytes,
        });
        let Some(next_total) = total_bytes.checked_add(band_bytes) else {
            return false;
        };
        total_bytes = next_total;
    }
    if total_bytes > MAX_FRAME_BYTES || overlay.rgba.try_reserve_exact(total_bytes).is_err() {
        return false;
    }
    overlay.rgba.resize(total_bytes, 0);
    images.for_each(|mut bitmap| {
        let Some(b_rect) = OverlayRect::bitmap(&bitmap, width, height) else {
            return;
        };
        if let Some(region) = overlay.regions.iter().find(|reg| {
            b_rect.x >= reg.rect.x
                && b_rect.right <= reg.rect.right
                && b_rect.y >= reg.rect.y
                && b_rect.bottom <= reg.rect.bottom
        }) {
            let rw = region.rect.width();
            let rh = region.rect.height();
            if let Some(len) = checked_rgba_bytes(rw, rh)
                && let Some(slice) = overlay
                    .rgba
                    .get_mut(region.rgba_offset..region.rgba_offset + len)
            {
                let rx = i32::try_from(region.rect.x).unwrap_or(i32::MAX);
                let ry = i32::try_from(region.rect.y).unwrap_or(i32::MAX);
                bitmap.dst_x = bitmap.dst_x.saturating_sub(rx);
                bitmap.dst_y = bitmap.dst_y.saturating_sub(ry);
                blend_bitmap::<true>(&bitmap, slice, rw, rh);
            }
        }
    });
    overlay.dirty = None;
    for (idx, reg) in overlay.regions.iter().enumerate() {
        let Some(len) = checked_rgba_bytes(reg.rect.width(), reg.rect.height()) else {
            overlay.region_dirty.push(Some(reg.rect));
            continue;
        };
        let cur_slice = &overlay.rgba[reg.rgba_offset..reg.rgba_offset + len];
        let d = previous
            .and_then(|old| old.regions.get(idx).map(|pr| (old, pr)))
            .filter(|(_, pr)| pr.rect == reg.rect)
            .and_then(|(old, pr)| {
                old.rgba
                    .get(pr.rgba_offset..pr.rgba_offset + len)
                    .map(|ps| changed_pixels_slice(ps, cur_slice, reg.rect))
            })
            .unwrap_or(Some(reg.rect));
        overlay.region_dirty.push(d);
    }
    true
}

struct RotatedOverlayCache {
    src: Arc<SubtitleOverlay>,
    coded_w: u32,
    coded_h: u32,
    norm_deg: i32,
    rotated: Arc<SubtitleOverlay>,
}

/// High-level safe ASS subtitle renderer backed by `libass`.
pub struct AssSubRenderer {
    ctx: ffi::RawAssContext,
    width: u32,
    height: u32,
    overlay: Option<Arc<SubtitleOverlay>>,
    overlay_valid: bool,
    rotated_cache: Option<RotatedOverlayCache>,
    scratch_rects: Vec<OverlayRect>,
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
            rotated_cache: None,
            scratch_rects: Vec::with_capacity(16),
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
    /// anamorphic / SAR-scaled video). No-op when unchanged.
    pub fn set_storage_size(&mut self, width: u32, height: u32) {
        if self.ctx.set_storage_size(width, height) {
            self.overlay_valid = false;
        }
    }

    /// Sets the pixel aspect ratio used by `libass` (`1.0` = square pixels; for coded-frame
    /// rendering of anamorphic video with stream SAR `num:den`, pass `den / num` so display-time
    /// SAR stretching yields undistorted geometry). No-op when unchanged.
    pub fn set_pixel_aspect(&mut self, par: f64) {
        if self.ctx.set_pixel_aspect(par) {
            self.overlay_valid = false;
        }
    }

    /// Returns the configured video storage size `(width, height)` in pixels.
    #[must_use]
    pub const fn storage_size(&self) -> (u32, u32) {
        self.ctx.storage_size()
    }

    /// Returns the configured pixel aspect ratio (`1.0` = square pixels).
    #[must_use]
    pub const fn pixel_aspect(&self) -> f64 {
        self.ctx.pixel_aspect()
    }

    /// Returns whether an ASS track is currently loaded in `libass`.
    #[must_use]
    pub const fn has_loaded_track(&self) -> bool {
        self.ctx.has_loaded_track()
    }

    /// Registers an in-memory font attachment (e.g. MKV embedded TTF/OTF) with `libass`.
    pub fn add_font(&mut self, name: &str, data: &[u8]) -> Result<(), RenderError> {
        self.ctx.add_font(name, data)?;
        self.overlay_valid = false;
        Ok(())
    }

    /// Clears all in-memory font attachments previously added via [`Self::add_font`].
    pub fn clear_fonts(&mut self) -> Result<(), RenderError> {
        self.overlay_valid = false;
        self.ctx.clear_fonts()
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
                if rgba.try_reserve_exact(size).is_err() {
                    return;
                }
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
        self.rotated_cache = None;

        self.scratch_rects.clear();
        let mut bounds: Option<OverlayRect> = None;
        images.for_each(|bitmap| {
            if let Some(rect) = OverlayRect::bitmap(&bitmap, width, height) {
                bounds = Some(bounds.map_or(rect, |prior| prior.union(rect)));
                self.scratch_rects.push(rect);
            }
        });
        let previous = self.overlay.take();
        let rect = bounds?;

        let frame_area = u64::from(width) * u64::from(height);
        let bounds_area = rect.area();
        let split_bands =
            if self.scratch_rects.len() > 1 && bounds_area.saturating_mul(2) > frame_area {
                coalesce_band_rects(&mut self.scratch_rects);
                let bands_area: u64 = self.scratch_rects.iter().map(|r| r.area()).sum();
                self.scratch_rects.len() > 1
                    && bands_area.saturating_mul(4) < bounds_area.saturating_mul(3)
            } else {
                false
            };

        let (mut overlay, previous) = match previous.map(Arc::try_unwrap) {
            Some(Ok(buffer)) => (buffer, None),
            Some(Err(shared)) => (SubtitleOverlay::default(), Some(shared)),
            None => (SubtitleOverlay::default(), None),
        };
        overlay.rect = rect;
        overlay.regions.clear();
        overlay.region_dirty.clear();
        overlay.rgba.clear();

        if split_bands {
            if !populate_banded_overlay(
                &mut overlay,
                &self.scratch_rects,
                previous.as_ref(),
                width,
                height,
                &images,
            ) {
                return None;
            }
        } else {
            let size = checked_rgba_bytes(rect.width(), rect.height())?;
            if overlay.rgba.try_reserve_exact(size).is_err() {
                return None;
            }
            overlay.rgba.resize(size, 0);
            let x = i32::try_from(rect.x).unwrap_or(i32::MAX);
            let y = i32::try_from(rect.y).unwrap_or(i32::MAX);
            images.for_each(|mut bitmap| {
                bitmap.dst_x = bitmap.dst_x.saturating_sub(x);
                bitmap.dst_y = bitmap.dst_y.saturating_sub(y);
                blend_bitmap::<true>(&bitmap, &mut overlay.rgba, rect.width(), rect.height());
            });
            overlay.dirty = previous
                .as_ref()
                .filter(|old| old.regions.is_empty() && old.rect == rect)
                .map_or(Some(rect), |old| {
                    changed_pixels_slice(old.rgba(), overlay.rgba(), rect)
                });
        }
        overlay.previous = previous.as_ref().map_or_else(Weak::new, Arc::downgrade);
        let overlay = Arc::new(overlay);
        self.overlay = Some(Arc::clone(&overlay));
        Some(overlay)
    }

    /// Renders subtitles in upright post-rotation display coordinates (`#171`) and transforms
    /// the resulting [`SubtitleOverlay`] back into coded `(coded_w x coded_h)` frame space.
    pub fn subtitle_overlay_for_rotation(
        &mut self,
        time_ms: i64,
        coded_w: u32,
        coded_h: u32,
        rotation_deg: i32,
    ) -> Option<Arc<SubtitleOverlay>> {
        let norm = rotation_deg.rem_euclid(360);
        if norm == 0 {
            return self.subtitle_overlay(time_ms, coded_w, coded_h);
        }
        let (disp_w, disp_h) = display_dimensions_for_rotation(coded_w, coded_h, norm);
        let raw = self.subtitle_overlay(time_ms, disp_w, disp_h)?;
        if let Some(cache) = &self.rotated_cache
            && Arc::ptr_eq(&raw, &cache.src)
            && cache.coded_w == coded_w
            && cache.coded_h == coded_h
            && cache.norm_deg == norm
        {
            return Some(Arc::clone(&cache.rotated));
        }
        let rotated = Arc::new(raw.rotated_for_coded_frame(coded_w, coded_h, norm)?);
        self.rotated_cache = Some(RotatedOverlayCache {
            src: raw,
            coded_w,
            coded_h,
            norm_deg: norm,
            rotated: Arc::clone(&rotated),
        });
        Some(rotated)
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
        self.rotated_cache = None;
        let stats = self.ctx.render_images(time_ms, |bitmap| {
            blend_bitmap_into_rgba(&bitmap, frame_rgba, width, height);
        });
        Ok(stats)
    }

    /// Renders subtitles in upright post-rotation display coordinates (`#171`) and blends them
    /// onto `frame_rgba` (`coded_w * coded_h * 4`).
    pub fn render_and_blend_rotated_rgba(
        &mut self,
        time_ms: i64,
        frame_rgba: &mut [u8],
        coded_w: u32,
        coded_h: u32,
        rotation_deg: i32,
    ) -> Result<RenderStats, RenderError> {
        if rotation_deg.rem_euclid(360) == 0 {
            return self.render_and_blend_rgba(time_ms, frame_rgba, coded_w, coded_h);
        }
        let expected =
            checked_rgba_bytes(coded_w, coded_h).ok_or(RenderError::FrameSizeMismatch {
                expected: usize::MAX,
                actual: frame_rgba.len(),
            })?;
        if frame_rgba.len() != expected {
            return Err(RenderError::FrameSizeMismatch {
                expected,
                actual: frame_rgba.len(),
            });
        }
        let Some(ov) = self.subtitle_overlay_for_rotation(time_ms, coded_w, coded_h, rotation_deg)
        else {
            return Ok(RenderStats::default());
        };
        if ov.regions.is_empty() {
            blend_premultiplied_region_over_rgba(&ov.rgba, ov.rect, frame_rgba, coded_w);
        } else {
            for reg in &ov.regions {
                let Some(len) = checked_rgba_bytes(reg.rect.width(), reg.rect.height()) else {
                    continue;
                };
                if let Some(slice) = ov.rgba.get(reg.rgba_offset..reg.rgba_offset + len) {
                    blend_premultiplied_region_over_rgba(slice, reg.rect, frame_rgba, coded_w);
                }
            }
        }
        Ok(RenderStats {
            bitmap_count: ov.regions.len().max(1),
            changed: true,
        })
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

fn is_section_header(line: &str) -> bool {
    let t = line.trim();
    t.starts_with('[') && t.ends_with(']') && t.len() >= 2
}

fn extract_fonts_section_signature(content: &str) -> Option<u64> {
    use std::hash::{Hash as _, Hasher as _};
    let mut in_fonts = false;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    let mut non_empty = false;
    for line in content.split_inclusive('\n') {
        let trimmed = line.trim();
        if is_section_header(trimmed) {
            in_fonts = trimmed.eq_ignore_ascii_case("[Fonts]");
            continue;
        }
        if in_fonts && !trimmed.is_empty() {
            non_empty = true;
            line.hash(&mut hasher);
        }
    }
    non_empty.then(|| hasher.finish())
}

fn extract_loaded_header(content: &str) -> String {
    let Some((ev_start, ev_end)) = find_events_section_header(content) else {
        let mut out = String::with_capacity(content.len() + 10);
        out.push_str(content);
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str("[Events]\n");
        return out;
    };
    let before = &content[..ev_start];
    let after = &content[ev_end..];
    let mut format_line: Option<&str> = None;
    let mut trailing_sections = String::new();
    let mut in_trailing_non_events = false;
    let mut saw_any_section_after_events = false;
    for line in after.split_inclusive('\n') {
        let trimmed = line.trim();
        if is_section_header(trimmed) {
            saw_any_section_after_events = true;
            in_trailing_non_events = !trimmed.eq_ignore_ascii_case("[Events]");
            if in_trailing_non_events {
                if !trailing_sections.is_empty() && !trailing_sections.ends_with('\n') {
                    trailing_sections.push('\n');
                }
                trailing_sections.push_str(line);
            }
            continue;
        }
        if !saw_any_section_after_events {
            if format_line.is_none()
                && line
                    .trim_start()
                    .get(..7)
                    .is_some_and(|p| p.eq_ignore_ascii_case("format:"))
            {
                format_line = Some(line.trim_end_matches(['\r', '\n']));
            }
        } else if in_trailing_non_events {
            trailing_sections.push_str(line);
        }
    }
    let mut out = String::with_capacity(before.len() + trailing_sections.len() + 128);
    out.push_str(before);
    if !trailing_sections.is_empty() {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&trailing_sections);
    }
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str("[Events]\n");
    if let Some(fmt) = format_line {
        out.push_str(fmt);
        out.push('\n');
    }
    out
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
                regions: Vec::new(),
                previous: Weak::new(),
                dirty: None,
                region_dirty: Vec::new(),
            };
            let cur_ref = SubtitleOverlay {
                rect,
                rgba: ref_trans,
                regions: Vec::new(),
                previous: Weak::new(),
                dirty: None,
                region_dirty: Vec::new(),
            };
            let cur_fast = SubtitleOverlay {
                rect,
                rgba: fast_trans,
                regions: Vec::new(),
                previous: Weak::new(),
                dirty: None,
                region_dirty: Vec::new(),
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
        renderer.clear_fonts().expect("clear_fonts");
        // Post clear_fonts render + replace_events_raw + resize must not UAF or crash.
        assert!(renderer.has_bitmaps_at(500));
        renderer
            .replace_events_raw("Dialogue: 0,0:00:02.00,0:00:03.00,Default,,0,0,0,,SecondLine\n")
            .expect("replace events");
        assert!(!renderer.has_bitmaps_at(500));
        assert!(renderer.has_bitmaps_at(2500));
        renderer.resize(640, 360);
        renderer.clear_fonts().expect("clear_fonts");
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
        renderer.clear_fonts().expect("clear_fonts");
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
        renderer.clear_fonts().expect("clear_fonts");
        assert!(
            renderer.has_bitmaps_at(1500),
            "clear_fonts() lost events added after loading a script without [Events]"
        );
    }

    #[test]
    fn w14_p1_replace_events_raw_with_5mb_fonts_does_not_copy_header_per_call() {
        let mut big_ass = String::with_capacity(5_200_000);
        big_ass.push_str(
            "[Script Info]\nScriptType: v4.00+\nPlayResX: 320\nPlayResY: 180\n\
             [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
             Style: Default,Segoe UI,36,&H00FFFFFF,&H000000FF,&H00000000,&H80000000,0,0,0,0,100,100,0,0,1,1,0,2,10,10,10,1\n\
             [Fonts]\nfontname: dummy.ttf\n",
        );
        for _ in 0..64_000 {
            big_ass.push_str("MDEyMzQ1Njc4OWFiY2RlZmdoaWprbG1ub3BxcnN0dXZ3eHl6MDEyMzQ1Njc4OWFiY2RlZmdoaWprbA==\n");
        }
        big_ass.push_str(
            "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
             Dialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,Init\n",
        );
        let mut renderer = AssSubRenderer::new(320, 180).expect("renderer");
        renderer.load_ass_memory(&big_ass).expect("load 5MB fonts");

        let start = std::time::Instant::now();
        for i in 0..1_000 {
            renderer
                .replace_events_raw("Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Line\n")
                .expect("replace");
            if i == 0 {
                assert!(renderer.has_bitmaps_at(1500));
            }
        }
        let elapsed = start.elapsed();
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "1,000 replace_events_raw calls with 5 MB [Fonts] took {elapsed:?}"
        );
        renderer.clear_fonts().expect("clear_fonts");
        assert!(renderer.has_bitmaps_at(1500));
    }

    #[test]
    fn w14_p2_top_and_bottom_subtitles_split_into_disjoint_bands_without_30mb_canvas() {
        let ass = "\
[Script Info]
ScriptType: v4.00+
PlayResX: 3840
PlayResY: 2160

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Segoe UI,48,&H00FFFFFF,&H000000FF,&H00000000,&H80000000,0,0,0,0,100,100,0,0,1,1,0,2,10,10,10,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:00.00,0:00:05.00,Default,,0,0,0,,{\\an7\\pos(200,40)\\bord0\\shad0\\p1}m 0 0 l 3400 0 3400 60 0 60{\\p0}
Dialogue: 0,0:00:00.00,0:00:05.00,Default,,0,0,0,,{\\an7\\pos(200,2040)\\bord0\\shad0\\p1}m 0 0 l 3400 0 3400 60 0 60{\\p0}
";
        let mut renderer = AssSubRenderer::new(3840, 2160).expect("renderer");
        renderer.load_ass_memory(ass).expect("load");
        let ov = renderer
            .subtitle_overlay(1000, 3840, 2160)
            .expect("overlay");
        assert_eq!(
            ov.regions().len(),
            2,
            "expected multi-band split for top+bottom 4K lines, got {}",
            ov.regions().len()
        );
        // Packed band RGBA buffer must be drastically smaller than merged ~28 MiB canvas.
        assert!(
            ov.rgba().len() < 4 * 1024 * 1024,
            "rgba len={}",
            ov.rgba().len()
        );
        assert_eq!(ov.sample_at(1920, 1080), None);
        assert!(ov.sample_at(1920, 70).is_some() && ov.sample_at(1920, 2070).is_some());
    }

    #[test]
    fn w14_p0_render_and_blend_rgba_rejects_65535_frame_bytes_without_oom() {
        let mut renderer = AssSubRenderer::new(64, 64).expect("renderer");
        let mut buf = Vec::new();
        let err = renderer.render_and_blend_rgba(0, &mut buf, 65_535, 65_535);
        assert!(matches!(err, Err(RenderError::FrameSizeMismatch { .. })));
        assert!(checked_rgba_bytes(65_535, 65_535).is_none());
    }

    #[test]
    fn w14_p2_rotated_90deg_video_composites_subtitles_at_upright_display_size() {
        assert_eq!(
            display_dimensions_for_rotation(1920, 1080, 90),
            (1080, 1920)
        );
        assert_eq!(
            display_dimensions_for_rotation(1920, 1080, 270),
            (1080, 1920)
        );
        assert_eq!(
            display_dimensions_for_rotation(1920, 1080, 180),
            (1920, 1080)
        );

        // Coded frame is landscape 1920x1080 with 90 deg CW Display Matrix -> upright 1080x1920.
        // Subtitle placed at portrait bottom center `\pos(540,1800)` must land near coded
        // (vx = 1800, vy = 1080 - 1 - 540 = 539) rather than being clipped past coded height 1080.
        let ass = "\
[Script Info]
ScriptType: v4.00+
PlayResX: 1080
PlayResY: 1920

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Segoe UI,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,0,0,5,0,0,0,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:00.00,0:00:05.00,Default,,0,0,0,,{\\an5\\pos(540,1800)\\bord0\\shad0\\p1}m 0 0 l 80 0 80 40 0 40{\\p0}
";
        let mut renderer = AssSubRenderer::new(1080, 1920).expect("renderer");
        renderer.load_ass_memory(ass).expect("load");
        let ov = renderer
            .subtitle_overlay_for_rotation(1000, 1920, 1080, 90)
            .expect("90-deg overlay must not clip out of 1920x1080 coded frame");
        let r = ov.rect();
        assert!(r.x >= 1770 && r.right <= 1835, "coded X={r:?}");
        assert!(r.y >= 480 && r.bottom <= 595, "coded Y={r:?}");
        assert!(
            ov.sample_at(1800, 539).is_some_and(|px| px[3] > 200),
            "rect={r:?}"
        );
    }

    const W15_TEST_HEADER: &str = "\
[Script Info]
ScriptType: v4.00+
PlayResX: 640
PlayResY: 360

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Segoe UI,28,&H00FFFFFF,&H000000FF,&H00000000,&H80000000,0,0,0,0,100,100,0,0,1,2,0,2,20,20,30,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
";

    fn build_w15_script(events: &str) -> String {
        let mut script = String::from(W15_TEST_HEADER);
        script.push_str(events);
        if !script.ends_with('\n') {
            script.push('\n');
        }
        script
    }

    fn render_single_rect_640x360(dialogue_line: &str, time_ms: i64) -> OverlayRect {
        let mut r = AssSubRenderer::new(640, 360).expect("renderer");
        r.load_ass_memory(&build_w15_script(dialogue_line))
            .expect("load");
        r.subtitle_overlay(time_ms, 640, 360)
            .expect("single overlay")
            .rect()
    }

    fn rgba_nonbg_y_bounds(
        frame: &[u8],
        width: u32,
        height: u32,
        bg: [u8; 4],
    ) -> Option<(u32, u32)> {
        let mut min_y = u32::MAX;
        let mut max_y_excl = 0u32;
        for y in 0..height {
            let row_start = (y as usize) * (width as usize) * 4;
            let row = &frame[row_start..row_start + (width as usize) * 4];
            if row.as_chunks::<4>().0.iter().any(|&px| px != bg) {
                min_y = min_y.min(y);
                max_y_excl = max_y_excl.max(y + 1);
            }
        }
        (min_y < max_y_excl).then_some((min_y, max_y_excl))
    }

    #[test]
    fn w15_overlapping_second_line_drops_to_style_vert_after_first_line_ends() {
        let line1 = "Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,Alpha baseline line\n";
        let line2 = "Dialogue: 0,0:00:01.50,0:00:04.50,Default,,0,0,0,,Beta second line\n";
        let single_rect = render_single_rect_640x360(line2, 2000);

        let bg = [16u8, 24, 32, 255];
        let mut single_renderer = AssSubRenderer::new(640, 360).expect("renderer");
        single_renderer
            .load_ass_memory(&build_w15_script(line2))
            .expect("load single");
        let mut single_frame = vec![0u8; 640 * 360 * 4];
        let (chunks, _) = single_frame.as_chunks_mut::<4>();
        chunks.fill(bg);
        single_renderer
            .render_and_blend_rgba(2000, &mut single_frame, 640, 360)
            .expect("blend single");
        let single_y_span = rgba_nonbg_y_bounds(&single_frame, 640, 360, bg).expect("single span");

        let mut two_lines = String::from(line1);
        two_lines.push_str(line2);
        let mut renderer = AssSubRenderer::new(640, 360).expect("renderer");
        renderer
            .load_ass_memory(&build_w15_script(&two_lines))
            .expect("load overlap");

        let ov1 = renderer.subtitle_overlay(1200, 640, 360).expect("t=1200");
        assert!(ov1.rect().bottom > 300, "t=1200 rect={:?}", ov1.rect());

        let ov_overlap = renderer.subtitle_overlay(2000, 640, 360).expect("t=2000");
        assert!(
            ov_overlap.rect().y < single_rect.y.saturating_sub(15),
            "overlap={:?} single={single_rect:?}",
            ov_overlap.rect()
        );

        let ov_after = renderer.subtitle_overlay(3200, 640, 360).expect("t=3200");
        assert_eq!(
            (ov_after.rect().y, ov_after.rect().bottom),
            (single_rect.y, single_rect.bottom),
            "after={:?} single={single_rect:?}",
            ov_after.rect()
        );

        // Verify `render_and_blend_rgba` also drops cleanly to `single_rect` / `single_frame`.
        let mut blend_renderer = AssSubRenderer::new(640, 360).expect("blend renderer");
        blend_renderer
            .load_ass_memory(&build_w15_script(&two_lines))
            .expect("load blend");
        let mut frame = vec![0u8; 640 * 360 * 4];
        let (chunks, _) = frame.as_chunks_mut::<4>();
        chunks.fill(bg);
        blend_renderer
            .render_and_blend_rgba(2000, &mut frame, 640, 360)
            .expect("blend overlap");
        let overlap_y = rgba_nonbg_y_bounds(&frame, 640, 360, bg).expect("overlap span");
        assert!(
            overlap_y.0 < single_y_span.0.saturating_sub(15),
            "overlap_y={overlap_y:?} single_y={single_y_span:?}"
        );
        let (chunks, _) = frame.as_chunks_mut::<4>();
        chunks.fill(bg);
        blend_renderer
            .render_and_blend_rgba(3200, &mut frame, 640, 360)
            .expect("blend after");
        let after_y = rgba_nonbg_y_bounds(&frame, 640, 360, bg).expect("after span");
        assert_eq!(after_y, single_y_span);
        assert_eq!(frame, single_frame);

        // Verify `replace_events_raw` preserves the same drop behavior.
        renderer
            .replace_events_raw(&two_lines)
            .expect("replace_events_raw");
        let ov_rep_2000 = renderer.subtitle_overlay(2000, 640, 360).expect("rep 2000");
        assert!(ov_rep_2000.rect().y < single_rect.y.saturating_sub(15));
        let ov_rep_3200 = renderer.subtitle_overlay(3200, 640, 360).expect("rep 3200");
        assert_eq!(ov_rep_3200.rect(), single_rect);
    }

    #[test]
    fn w15_out_of_order_grid_rows_keep_earlier_started_line_at_vert_then_drop_later_line() {
        let row0 = "Dialogue: 0,0:00:02.00,0:00:05.00,Default,,0,0,0,,Later Start Upper Row\n";
        let row1 = "Dialogue: 0,0:00:01.00,0:00:04.00,Default,,0,0,0,,Earlier Start Lower Row\n";
        let single_row0 = render_single_rect_640x360(row0, 2500);
        let single_row1 = render_single_rect_640x360(row1, 1500);

        let mut events = String::from(row0);
        events.push_str(row1);
        let mut renderer = AssSubRenderer::new(640, 360).expect("renderer");
        renderer
            .load_ass_memory(&build_w15_script(&events))
            .expect("load out-of-order");

        let ov_1500 = renderer.subtitle_overlay(1500, 640, 360).expect("t=1500");
        assert_eq!(ov_1500.rect(), single_row1);

        let ov_2500 = renderer.subtitle_overlay(2500, 640, 360).expect("t=2500");
        assert!(
            ov_2500.rect().y < single_row1.y.saturating_sub(15)
                && ov_2500.rect().bottom == single_row1.bottom,
            "t=2500={:?} single_row1={single_row1:?}",
            ov_2500.rect()
        );

        let ov_4500 = renderer.subtitle_overlay(4500, 640, 360).expect("t=4500");
        assert_eq!(ov_4500.rect(), single_row0);
    }

    #[test]
    fn w15_three_line_cascade_and_explicit_pos_unaffected() {
        let l1 = "Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,Alpha baseline line\n";
        let l2 = "Dialogue: 0,0:00:01.50,0:00:04.00,Default,,0,0,0,,Beta second line\n";
        let l3 = "Dialogue: 0,0:00:02.00,0:00:05.00,Default,,0,0,0,,Gamma third line\n";
        let single_l2 = render_single_rect_640x360(l2, 3200);
        let single_l3 = render_single_rect_640x360(l3, 4200);

        let mut cascade = String::from(l1);
        cascade.push_str(l2);
        cascade.push_str(l3);
        let mut renderer = AssSubRenderer::new(640, 360).expect("renderer");
        renderer
            .load_ass_memory(&build_w15_script(&cascade))
            .expect("load cascade");

        let _ = renderer.subtitle_overlay(1200, 640, 360).expect("t=1200");
        let _ = renderer.subtitle_overlay(1700, 640, 360).expect("t=1700");
        let ov_2500 = renderer.subtitle_overlay(2500, 640, 360).expect("t=2500");
        assert!(
            ov_2500.rect().y < single_l2.y.saturating_sub(35),
            "3-line stack={:?} single_l2={single_l2:?}",
            ov_2500.rect()
        );

        let ov_3200 = renderer.subtitle_overlay(3200, 640, 360).expect("t=3200");
        assert!(
            ov_3200.rect().bottom == single_l2.bottom
                && ov_3200.rect().y > ov_2500.rect().y + 15
                && ov_3200.rect().y < single_l2.y.saturating_sub(15),
            "2-line drop={:?} ov_2500={:?} single_l2={single_l2:?}",
            ov_3200.rect(),
            ov_2500.rect()
        );

        let ov_4200 = renderer.subtitle_overlay(4200, 640, 360).expect("t=4200");
        assert_eq!(ov_4200.rect(), single_l3);

        // Explicit `{\pos(320,100)}` line must never shift during or after bottom overlap.
        let pos_line =
            "Dialogue: 0,0:00:01.50,0:00:04.50,Default,,0,0,0,,{\\pos(320,100)}Pinned line\n";
        let single_pos = render_single_rect_640x360(pos_line, 2000);
        let mut pos_standalone = AssSubRenderer::new(640, 360).expect("pos renderer");
        pos_standalone
            .load_ass_memory(&build_w15_script(pos_line))
            .expect("load pos");
        let mut expected_top = vec![0u8; 640 * 180 * 4];
        let mut full_pos = vec![0u8; 640 * 360 * 4];
        pos_standalone
            .render_and_blend_rgba(2000, &mut full_pos, 640, 360)
            .expect("blend pos");
        expected_top.copy_from_slice(&full_pos[..640 * 180 * 4]);

        let mut pos_overlap_events = String::from(l1);
        pos_overlap_events.push_str(pos_line);
        let mut pos_renderer = AssSubRenderer::new(640, 360).expect("pos overlap renderer");
        pos_renderer
            .load_ass_memory(&build_w15_script(&pos_overlap_events))
            .expect("load pos overlap");
        let _ = pos_renderer
            .subtitle_overlay(1200, 640, 360)
            .expect("p1200");
        let ov_pos_overlap = pos_renderer
            .subtitle_overlay(2000, 640, 360)
            .expect("p2000");
        assert_eq!(ov_pos_overlap.rect().y, single_pos.y);
        let mut overlap_frame = vec![0u8; 640 * 360 * 4];
        pos_renderer
            .render_and_blend_rgba(2000, &mut overlap_frame, 640, 360)
            .expect("blend pos overlap");
        assert_eq!(&overlap_frame[..640 * 180 * 4], expected_top.as_slice());
        let ov_pos_after = pos_renderer
            .subtitle_overlay(3200, 640, 360)
            .expect("p3200");
        assert_eq!(ov_pos_after.rect(), single_pos);
    }

    fn overlay_nonzero_bbox(ov: &SubtitleOverlay) -> (u32, u32) {
        let r = ov.rect();
        let w = r.width();
        let h = r.height();
        let rgba = ov.rgba();
        let (mut min_x, mut max_x, mut min_y, mut max_y) = (u32::MAX, 0u32, u32::MAX, 0u32);
        for py in 0..h {
            for px in 0..w {
                if rgba[((py * w + px) * 4 + 3) as usize] > 0 {
                    min_x = min_x.min(px);
                    max_x = max_x.max(px);
                    min_y = min_y.min(py);
                    max_y = max_y.max(py);
                }
            }
        }
        (max_x - min_x + 1, max_y - min_y + 1)
    }

    #[test]
    fn anamorphic_sar_precompresses_coded_width_and_survives_resize_and_clear_fonts() {
        let drawing_ass = concat!(
            "[Script Info]\n",
            "ScriptType: v4.00+\n",
            "PlayResX: 1920\n",
            "PlayResY: 1080\n",
            "WrapStyle: 0\n\n",
            "[V4+ Styles]\n",
            "Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n",
            "Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,0,0,7,0,0,0,1\n\n",
            "[Events]\n",
            "Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
            "Dialogue: 0,0:00:00.00,0:00:05.00,Default,,0,0,0,,{\\an7\\pos(100,100)\\bord0\\shad0\\p1}m 0 0 l 100 0 100 100 0 100\n",
        );

        // 1. Anamorphic 1440x1080 SAR 4:3 with PlayRes 1920x1080:
        // Drawing `\p1 m 0 0 l 100 0 100 100 0 100` pre-compresses coded width by 3/4 (~75x100 px)
        // so 4:3 SAR display yields a 100x100 square.
        let mut anamorphic = AssSubRenderer::new(1440, 1080).expect("anamorphic renderer");
        anamorphic.set_storage_size(1440, 1080);
        anamorphic.set_pixel_aspect(3.0 / 4.0);
        anamorphic.load_ass_memory(drawing_ass).expect("load ass");
        assert!(anamorphic.has_loaded_track());

        let ov_sar = anamorphic
            .subtitle_overlay(1000, 1440, 1080)
            .expect("sar overlay");
        let (dw, dh) = overlay_nonzero_bbox(&ov_sar);
        assert!(
            (75..=78).contains(&dw) && (99..=103).contains(&dh),
            "expected ~75x100 coded square under 4:3 SAR, got {dw}x{dh}"
        );

        // 2. Explicit storage_size and PAR must remain sticky across resize() and clear_fonts().
        anamorphic.resize(720, 540);
        assert_eq!(anamorphic.storage_size(), (1440, 1080));
        assert!((anamorphic.pixel_aspect() - 0.75).abs() < 1e-6);
        anamorphic.clear_fonts().expect("clear_fonts");
        assert_eq!(anamorphic.storage_size(), (1440, 1080));
        assert!((anamorphic.pixel_aspect() - 0.75).abs() < 1e-6);

        // 3. Text glyphs on 1440x1080 SAR 4:3 with PAR=3/4 (den/num) match libass's LayoutRes
        // 1920x1080 ground truth (~3/4 of square 1920x1080 width), whereas PAR=1.0 stays
        // uncompressed and stretches to 4/3 too wide on display.
        let text_ass = concat!(
            "[Script Info]\n",
            "ScriptType: v4.00+\n",
            "PlayResX: 1920\n",
            "PlayResY: 1080\n",
            "WrapStyle: 0\n\n",
            "[V4+ Styles]\n",
            "Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n",
            "Style: Default,Arial,200,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,0,0,7,0,0,0,1\n\n",
            "[Events]\n",
            "Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
            "Dialogue: 0,0:00:00.00,0:00:05.00,Default,,0,0,0,,{\\an7\\pos(100,100)\\bord0\\shad0}MMMMM\n",
        );
        let text_layout_ass = text_ass.replace(
            "WrapStyle: 0",
            "WrapStyle: 0\nLayoutResX: 1920\nLayoutResY: 1080",
        );

        let mut text_sar = AssSubRenderer::new(1440, 1080).expect("text_sar");
        text_sar.set_storage_size(1440, 1080);
        text_sar.set_pixel_aspect(3.0 / 4.0);
        text_sar.load_ass_memory(text_ass).expect("load text_sar");
        let sar_box =
            overlay_nonzero_bbox(&text_sar.subtitle_overlay(1000, 1440, 1080).expect("ov"));

        let mut text_layout = AssSubRenderer::new(1440, 1080).expect("text_layout");
        text_layout
            .load_ass_memory(&text_layout_ass)
            .expect("load text_layout");
        let layout_box =
            overlay_nonzero_bbox(&text_layout.subtitle_overlay(1000, 1440, 1080).expect("ov"));
        assert_eq!(sar_box, layout_box);

        // 4. Square-pixel (PAR 1.0) at 1920x1080 keeps drawing ~100x100 and text uncompressed.
        let mut square = AssSubRenderer::new(1920, 1080).expect("square renderer");
        square.set_storage_size(1920, 1080);
        square.set_pixel_aspect(1.0);
        square
            .load_ass_memory(drawing_ass)
            .expect("load ass square");
        let (sw, sh) =
            overlay_nonzero_bbox(&square.subtitle_overlay(1000, 1920, 1080).expect("sq"));
        assert!(
            (99..=103).contains(&sw) && (99..=103).contains(&sh),
            "{sw}x{sh}"
        );

        square.load_ass_memory(text_ass).expect("load square text");
        let (sq_w, _) =
            overlay_nonzero_bbox(&square.subtitle_overlay(1000, 1920, 1080).expect("sqt"));
        assert!(
            (f64::from(sar_box.0) * 4.0 / 3.0 - f64::from(sq_w)).abs() <= 4.0,
            "coded text width {} stretched 4/3 should match square text {sq_w}",
            sar_box.0
        );

        // 5. Repeating identical `set_storage_size`/`set_pixel_aspect` keeps cached overlay valid.
        let cached_a = text_sar.subtitle_overlay(1000, 1440, 1080).expect("ov a");
        text_sar.set_storage_size(1440, 1080);
        text_sar.set_pixel_aspect(3.0 / 4.0);
        let cached_b = text_sar.subtitle_overlay(1000, 1440, 1080).expect("ov b");
        assert!(Arc::ptr_eq(&cached_a, &cached_b));
    }

    #[test]
    fn replace_events_raw_parses_bare_dialogue_after_trailing_fonts_section() {
        let ass_trailing_fonts = concat!(
            "[Script Info]\n",
            "ScriptType: v4.00+\n",
            "PlayResX: 320\n",
            "PlayResY: 180\n\n",
            "[V4+ Styles]\n",
            "Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n",
            "Style: Default,Arial,36,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,0,0,7,0,0,0,1\n\n",
            "[Events]\n",
            "Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
            "Dialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,{\\an7\\pos(10,10)\\p1}m 0 0 l 20 0 20 20 0 20\n\n",
            "[Fonts]\n",
            "fontname: trailing.ttf\n",
            "AAAA\n",
        );
        let mut renderer = AssSubRenderer::new(320, 180).expect("renderer");
        renderer
            .load_ass_memory(ass_trailing_fonts)
            .expect("load with trailing fonts");
        assert!(renderer.has_bitmaps_at(500));
        assert!(!renderer.has_bitmaps_at(2_500));

        // Passing bare `Dialogue:` lines without `[Events]` header must still enter PST_EVENTS.
        renderer
            .replace_events_raw(
                "Dialogue: 0,0:00:02.00,0:00:03.00,Default,,0,0,0,,{\\an7\\pos(10,10)\\p1}m 0 0 l 20 0 20 20 0 20\n",
            )
            .expect("replace bare dialogue");
        assert!(!renderer.has_bitmaps_at(500));
        assert!(renderer.has_bitmaps_at(2_500));
    }

    #[test]
    fn h14_05_extract_loaded_header_preserves_trailing_fonts_and_graphics_after_events() {
        let ass = concat!(
            "[Script Info]\n",
            "ScriptType: v4.00+\n",
            "PlayResX: 320\n",
            "PlayResY: 180\n\n",
            "[V4+ Styles]\n",
            "Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n",
            "Style: Default,Arial,36,&H00FFFFFF,&H000000FF,&H00000000,&H80000000,0,0,0,0,100,100,0,0,1,1,0,2,10,10,10,1\n\n",
            "[Events]\n",
            "Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
            "Dialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,OldLine\n\n",
            "[Fonts]\n",
            "fontname: embedded_trailing.ttf\n",
            "AAAA\n\n",
            "[Graphics]\n",
            "filename: logo.png\n",
            "BBBB\n",
        );
        let hdr = extract_loaded_header(ass);
        assert!(hdr.contains("[Fonts]\nfontname: embedded_trailing.ttf\nAAAA\n"));
        assert!(hdr.contains("[Graphics]\nfilename: logo.png\nBBBB\n"));
        assert!(!hdr.contains("OldLine"));
        assert!(hdr.ends_with(
            "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n"
        ));

        let mut renderer = AssSubRenderer::new(320, 180).expect("renderer");
        renderer.load_ass_memory(ass).expect("load ass");
        renderer
            .replace_events_raw("Dialogue: 0,0:00:02.00,0:00:03.00,Default,,0,0,0,,Updated\n")
            .expect("replace events");
        let saved_hdr = renderer.ctx.loaded_header.as_deref().unwrap_or("");
        assert!(saved_hdr.contains("[Fonts]\nfontname: embedded_trailing.ttf\nAAAA\n"));
        assert!(saved_hdr.contains("[Graphics]\nfilename: logo.png\nBBBB\n"));
        renderer
            .clear_fonts()
            .expect("clear_fonts preserves trailing fonts");
        assert!(renderer.has_bitmaps_at(2_500));
    }

    #[test]
    fn h14_05_load_ass_memory_clears_stale_fonts_when_fonts_section_changes_or_clears() {
        let base = concat!(
            "[Script Info]\n",
            "ScriptType: v4.00+\n",
            "PlayResX: 320\n",
            "PlayResY: 180\n\n",
            "[V4+ Styles]\n",
            "Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n",
            "Style: Default,Arial,36,&H00FFFFFF,&H000000FF,&H00000000,&H80000000,0,0,0,0,100,100,0,0,1,1,0,2,10,10,10,1\n\n",
            "[Events]\n",
            "Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
            "Dialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,Hi\n",
        );
        let script_a = format!("{base}\n[Fonts]\nfontname: a.ttf\nAAAA\n");
        let script_a_same_fonts = format!(
            "{base}Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Two\n\n[Fonts]\nfontname: a.ttf\nAAAA\n"
        );
        let script_b = format!("{base}\n[Fonts]\nfontname: b.ttf\nBBBB\n");

        let mut renderer = AssSubRenderer::new(320, 180).expect("renderer");
        renderer.load_ass_memory(&script_a).expect("load script A");
        assert_eq!(renderer.ctx.embedded_fonts_clear_count, 0);
        assert!(renderer.ctx.embedded_fonts_sig.is_some());

        // Reloading with identical `[Fonts]` must NOT unnecessarily flush library fonts.
        renderer
            .load_ass_memory(&script_a_same_fonts)
            .expect("load script A'");
        assert_eq!(renderer.ctx.embedded_fonts_clear_count, 0);

        // Changing `[Fonts]` must clear stale font buffers before reading script B.
        renderer.load_ass_memory(&script_b).expect("load script B");
        assert_eq!(renderer.ctx.embedded_fonts_clear_count, 1);

        // Removing `[Fonts]` altogether must clear stale font buffers as well.
        renderer
            .load_ass_memory(base)
            .expect("load script without fonts");
        assert_eq!(renderer.ctx.embedded_fonts_clear_count, 2);
        assert!(renderer.ctx.embedded_fonts_sig.is_none());
    }

    #[test]
    fn ass_02_long_sign_interval_lookup_avoids_linear_scan_on_20k_script() {
        use std::fmt::Write as _;
        use std::time::{Duration, Instant};

        fn build_80k_script(early_long_sign: bool) -> String {
            let mut out = String::with_capacity(80_000 * 64 + 512);
            out.push_str(
                "[Script Info]\nScriptType: v4.00+\nPlayResX: 640\nPlayResY: 360\n\n\
                 [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, \
                 OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, \
                 Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, \
                 MarginV, Encoding\n\
                 Style: Default,Arial,36,&H00FFFFFF,&H000000FF,&H00000000,&H80000000,0,0,0,0,\
                 100,100,0,0,1,1,0,2,10,10,10,1\n\n\
                 [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, \
                 Effect, Text\n",
            );
            let sign = if early_long_sign {
                "Dialogue: 0,0:00:00.00,0:15:00.00,Default,,0,0,0,,\n"
            } else {
                // Starts right at the query window so `no_sign` renders the same 2 active events
                // per frame without placing an overlapping event at rank 0.
                "Dialogue: 0,0:13:00.00,0:15:00.00,Default,,0,0,0,,\n"
            };
            out.push_str(sign);
            for i in 1..=80_000u32 {
                let s_cs = i;
                let e_cs = i + 1;
                let _ = writeln!(
                    out,
                    "Dialogue: 0,{}:{:02}:{:02}.{:02},{}:{:02}:{:02}.{:02},Default,,0,0,0,,",
                    s_cs / 360_000,
                    (s_cs / 6_000) % 60,
                    (s_cs / 100) % 60,
                    s_cs % 100,
                    e_cs / 360_000,
                    (e_cs / 6_000) % 60,
                    (e_cs / 100) % 60,
                    e_cs % 100,
                );
            }
            out
        }

        let measure_queries = |script: &str| -> Duration {
            let mut renderer = AssSubRenderer::new(640, 360).expect("renderer");
            renderer.load_ass_memory(script).expect("load 80k");
            // Warm up once.
            let _ = renderer.has_bitmaps_at(780_005);
            let mut best = Duration::MAX;
            for _ in 0..3 {
                let t0 = Instant::now();
                for k in 0..2_000i64 {
                    // Advance across distinct 10ms intervals in [780_000ms, 800_000ms).
                    let _ = renderer.has_bitmaps_at(780_005 + k * 10);
                }
                best = best.min(t0.elapsed());
            }
            best
        };

        let late_sign = measure_queries(&build_80k_script(false));
        let early_sign = measure_queries(&build_80k_script(true));
        let ceiling = late_sign.saturating_mul(3) + Duration::from_millis(20);
        assert!(
            early_sign <= ceiling,
            "long sign triggered linear per-frame interval scan: early_sign={early_sign:?}, \
             late_sign={late_sign:?}, ceiling={ceiling:?}"
        );
    }

    #[test]
    fn ass_02_long_sign_preserves_overlap_drop_semantics() {
        use std::fmt::Write as _;

        let sign = "Dialogue: 0,0:00:00.00,0:02:00.00,Default,,0,0,0,,{\\an7\\pos(10,10)\\p1}m 0 0 l 8 0 8 8 0 8\n";
        let row0 = "Dialogue: 0,0:00:52.00,0:00:55.00,Default,,0,0,0,,Later Start Upper Row\n";
        let row1 = "Dialogue: 0,0:00:51.00,0:00:54.00,Default,,0,0,0,,Earlier Start Lower Row\n";

        let mut events = String::from(sign);
        for i in 1..=2_000u32 {
            let s_cs = i * 2;
            let e_cs = s_cs + 1;
            let _ = writeln!(
                events,
                "Dialogue: 0,{}:{:02}:{:02}.{:02},{}:{:02}:{:02}.{:02},Default,,0,0,0,,",
                s_cs / 360_000,
                (s_cs / 6_000) % 60,
                (s_cs / 100) % 60,
                s_cs % 100,
                e_cs / 360_000,
                (e_cs / 6_000) % 60,
                (e_cs / 100) % 60,
                e_cs % 100,
            );
        }
        events.push_str(row0);
        events.push_str(row1);

        let mut baseline = AssSubRenderer::new(640, 360).expect("baseline");
        baseline
            .load_ass_memory(&build_w15_script(&format!("{sign}{row0}{row1}")))
            .expect("load baseline");
        let mut scaled = AssSubRenderer::new(640, 360).expect("scaled");
        scaled
            .load_ass_memory(&build_w15_script(&events))
            .expect("load scaled");

        for t in [51_500_i64, 51_550, 52_500, 52_600, 54_000, 54_500, 52_500] {
            let base_ov = baseline.subtitle_overlay(t, 640, 360).expect("baseline ov");
            let scaled_ov = scaled.subtitle_overlay(t, 640, 360).expect("scaled ov");
            assert_eq!(base_ov.rect(), scaled_ov.rect(), "rect mismatch at t={t}");
            assert_eq!(
                base_ov.regions(),
                scaled_ov.regions(),
                "regions mismatch at t={t}"
            );
            assert_eq!(base_ov.rgba(), scaled_ov.rgba(), "rgba mismatch at t={t}");
        }
    }
}
