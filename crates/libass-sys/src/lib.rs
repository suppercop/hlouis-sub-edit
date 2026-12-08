//! Raw FFI bindings to `libass` (dynamically linked via `ass-9.dll`).

#![allow(
    non_camel_case_types,
    non_snake_case,
    non_upper_case_globals,
    dead_code,
    clippy::missing_safety_doc
)]

use std::os::raw::{c_char, c_double, c_int, c_longlong, c_uchar, c_void};

pub const ASS_FONTPROVIDER_NONE: c_int = 0;
pub const ASS_FONTPROVIDER_AUTODETECT: c_int = 1;
pub const ASS_FONTPROVIDER_CORETEXT: c_int = 2;
pub const ASS_FONTPROVIDER_FONTCONFIG: c_int = 3;
pub const ASS_FONTPROVIDER_DIRECTWRITE: c_int = 4;

pub const ASS_HINTING_NONE: c_int = 0;
pub const ASS_HINTING_LIGHT: c_int = 1;
pub const ASS_HINTING_NORMAL: c_int = 2;
pub const ASS_HINTING_NATIVE: c_int = 3;

pub const ASS_SHAPING_SIMPLE: c_int = 0;
pub const ASS_SHAPING_COMPLEX: c_int = 1;

pub const IMAGE_TYPE_CHARACTER: c_int = 0;
pub const IMAGE_TYPE_OUTLINE: c_int = 1;
pub const IMAGE_TYPE_SHADOW: c_int = 2;

#[repr(C)]
pub struct ASS_Library {
    _private: [u8; 0],
}

#[repr(C)]
pub struct ASS_Renderer {
    _private: [u8; 0],
}

#[repr(C)]
pub struct ASS_RenderPriv {
    _private: [u8; 0],
}

#[repr(C)]
pub struct ASS_Event {
    pub Start: c_longlong,
    pub Duration: c_longlong,
    pub ReadOrder: c_int,
    pub Layer: c_int,
    pub Style: c_int,
    pub Name: *mut c_char,
    pub MarginL: c_int,
    pub MarginR: c_int,
    pub MarginV: c_int,
    pub Effect: *mut c_char,
    pub Text: *mut c_char,
    pub render_priv: *mut ASS_RenderPriv,
}

#[repr(C)]
pub struct ASS_Style {
    _private: [u8; 0],
}

#[repr(C)]
pub struct ASS_Track {
    pub n_styles: c_int,
    pub max_styles: c_int,
    pub n_events: c_int,
    pub max_events: c_int,
    pub styles: *mut ASS_Style,
    pub events: *mut ASS_Event,
}

#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(std::mem::size_of::<ASS_Event>() == 80);
    assert!(std::mem::offset_of!(ASS_Event, Start) == 0);
    assert!(std::mem::offset_of!(ASS_Event, Duration) == 8);
    assert!(std::mem::offset_of!(ASS_Event, ReadOrder) == 16);
    assert!(std::mem::offset_of!(ASS_Event, render_priv) == 72);
    assert!(std::mem::offset_of!(ASS_Track, n_events) == 8);
    assert!(std::mem::offset_of!(ASS_Track, events) == 24);
};

#[repr(C)]
pub struct ASS_Image {
    pub w: c_int,
    pub h: c_int,
    pub stride: c_int,
    pub bitmap: *mut c_uchar,
    pub color: u32,
    pub dst_x: c_int,
    pub dst_y: c_int,
    pub next: *mut ASS_Image,
    pub type_: c_int,
}

pub type AssMessageCallback = Option<
    unsafe extern "C" fn(level: c_int, fmt: *const c_char, args: *mut c_void, data: *mut c_void),
>;

unsafe extern "C" {
    pub fn ass_library_version() -> c_int;
    pub fn ass_library_init() -> *mut ASS_Library;
    pub fn ass_library_done(priv_: *mut ASS_Library);
    pub fn ass_set_fonts_dir(priv_: *mut ASS_Library, fonts_dir: *const c_char);
    pub fn ass_set_extract_fonts(priv_: *mut ASS_Library, extract: c_int);
    pub fn ass_add_font(
        library: *mut ASS_Library,
        name: *const c_char,
        data: *const c_char,
        data_size: c_int,
    );
    pub fn ass_clear_fonts(library: *mut ASS_Library);
    pub fn ass_set_message_cb(
        priv_: *mut ASS_Library,
        msg_cb: AssMessageCallback,
        data: *mut c_void,
    );

    pub fn ass_renderer_init(priv_: *mut ASS_Library) -> *mut ASS_Renderer;
    pub fn ass_renderer_done(priv_: *mut ASS_Renderer);
    pub fn ass_set_frame_size(priv_: *mut ASS_Renderer, w: c_int, h: c_int);
    pub fn ass_set_storage_size(priv_: *mut ASS_Renderer, w: c_int, h: c_int);
    pub fn ass_set_margins(priv_: *mut ASS_Renderer, t: c_int, b: c_int, l: c_int, r: c_int);
    pub fn ass_set_use_margins(priv_: *mut ASS_Renderer, use_: c_int);
    pub fn ass_set_pixel_aspect(priv_: *mut ASS_Renderer, par: c_double);
    pub fn ass_set_font_scale(priv_: *mut ASS_Renderer, font_scale: c_double);
    pub fn ass_set_hinting(priv_: *mut ASS_Renderer, ht: c_int);
    pub fn ass_set_shaper(priv_: *mut ASS_Renderer, level: c_int);
    pub fn ass_set_cache_limits(priv_: *mut ASS_Renderer, glyph_max: c_int, bitmap_max_size: c_int);
    pub fn ass_set_fonts(
        priv_: *mut ASS_Renderer,
        default_font: *const c_char,
        default_family: *const c_char,
        dfp: c_int,
        config: *const c_char,
        update: c_int,
    );
    pub fn ass_render_frame(
        priv_: *mut ASS_Renderer,
        track: *mut ASS_Track,
        now: c_longlong,
        detect_change: *mut c_int,
    ) -> *mut ASS_Image;

    pub fn ass_new_track(library: *mut ASS_Library) -> *mut ASS_Track;
    pub fn ass_free_track(track: *mut ASS_Track);
    pub fn ass_flush_events(track: *mut ASS_Track);
    pub fn ass_free(ptr: *mut c_void);
    pub fn ass_read_memory(
        library: *mut ASS_Library,
        buf: *mut c_char,
        bufsize: usize,
        codepage: *const c_char,
    ) -> *mut ASS_Track;
    pub fn ass_read_file(
        library: *mut ASS_Library,
        fname: *const c_char,
        codepage: *const c_char,
    ) -> *mut ASS_Track;
    pub fn ass_process_data(track: *mut ASS_Track, data: *const c_char, size: c_int);
}
