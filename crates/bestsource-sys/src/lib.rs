//! Raw FFI bindings to the `extern "C"` shim over `BestSource` (`shim/bs_shim.h`).
//!
//! `BestSource` (MIT) and `libp2p` (WTFPL) are compiled from pinned sources by `build.rs` and
//! linked statically; `FFmpeg` (LGPL-3.0) is linked dynamically through its import libraries.

#![allow(non_camel_case_types, clippy::missing_safety_doc)]

mod audio_interleave;
mod d3d11;
mod hash;
mod scene_downscale;
mod xxh3;

use std::os::raw::{c_char, c_int, c_void};

pub const BS_OK: c_int = 0;
pub const BS_ERR: c_int = -1;
pub const BS_CANCELLED: c_int = -2;

pub const BS_CACHE_DISABLE: c_int = 0;
pub const BS_CACHE_AUTO_SUBTREE: c_int = 1;
pub const BS_CACHE_ALWAYS_SUBTREE: c_int = 2;
pub const BS_CACHE_AUTO_ABSOLUTE: c_int = 3;
pub const BS_CACHE_ALWAYS_ABSOLUTE: c_int = 4;

/// `AVMEDIA_TYPE_VIDEO` / `AVMEDIA_TYPE_AUDIO` as reported by [`bs_track_list`].
pub const AVMEDIA_TYPE_VIDEO: c_int = 0;
pub const AVMEDIA_TYPE_AUDIO: c_int = 1;

/// Common `FFmpeg` `AVColorSpace` constants surfaced on frame and stream props.
pub const AVCOL_SPC_RGB: c_int = 0;
pub const AVCOL_SPC_BT709: c_int = 1;
pub const AVCOL_SPC_UNSPECIFIED: c_int = 2;
pub const AVCOL_SPC_FCC: c_int = 4;
pub const AVCOL_SPC_BT470BG: c_int = 5;
pub const AVCOL_SPC_SMPTE170M: c_int = 6;
pub const AVCOL_SPC_SMPTE240M: c_int = 7;
pub const AVCOL_SPC_YCGCO: c_int = 8;
pub const AVCOL_SPC_BT2020_NCL: c_int = 9;
pub const AVCOL_SPC_BT2020_CL: c_int = 10;
pub const AVCOL_SPC_IPT_C2: c_int = 15;

/// Common `FFmpeg` `AVColorPrimaries` constants.
pub const AVCOL_PRI_BT709: c_int = 1;
pub const AVCOL_PRI_UNSPECIFIED: c_int = 2;
pub const AVCOL_PRI_BT470BG: c_int = 5;
pub const AVCOL_PRI_SMPTE170M: c_int = 6;
pub const AVCOL_PRI_BT2020: c_int = 9;
pub const AVCOL_PRI_SMPTE432: c_int = 12;

/// Common `FFmpeg` `AVColorTransferCharacteristic` constants.
pub const AVCOL_TRC_BT709: c_int = 1;
pub const AVCOL_TRC_UNSPECIFIED: c_int = 2;
pub const AVCOL_TRC_SMPTE170M: c_int = 6;
pub const AVCOL_TRC_IEC61966_2_1: c_int = 13;
pub const AVCOL_TRC_BT2020_10: c_int = 14;
pub const AVCOL_TRC_BT2020_12: c_int = 15;
pub const AVCOL_TRC_SMPTE2084: c_int = 16;
pub const AVCOL_TRC_ARIB_STD_B67: c_int = 18;

pub type bs_progress_cb = Option<
    unsafe extern "C" fn(user: *mut c_void, track: c_int, current: i64, total: i64) -> c_int,
>;
pub type bs_cancel_cb = Option<unsafe extern "C" fn(user: *mut c_void) -> c_int>;
pub type bs_scene_frame_cb = Option<
    unsafe extern "C" fn(
        user: *mut c_void,
        frame_index: u32,
        y_downscaled: *const u8,
        width: c_int,
        height: c_int,
    ) -> c_int,
>;

#[repr(C)]
pub struct bs_video {
    _private: [u8; 0],
}

#[repr(C)]
pub struct bs_retained_display_frame {
    _private: [u8; 0],
}

#[repr(C)]
pub struct bs_audio {
    _private: [u8; 0],
}

#[repr(C)]
pub struct bs_partial_index {
    _private: [u8; 0],
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct bs_video_props {
    pub track: c_int,
    pub width: c_int,
    pub height: c_int,
    pub num_frames: i64,
    pub fps_num: c_int,
    pub fps_den: c_int,
    pub time_base_num: c_int,
    pub time_base_den: c_int,
    pub duration: i64,
    pub start_time: f64,
    pub pix_fmt: c_int,
    pub color_family: c_int,
    pub bits: c_int,
    pub sub_sampling_w: c_int,
    pub sub_sampling_h: c_int,
    pub sar_num: c_int,
    pub sar_den: c_int,
    pub interlaced_frame: c_int,
    pub top_field_first: c_int,
    pub colorspace: c_int,
    pub primaries: c_int,
    pub transfer: c_int,
    pub max_cll: u32,
    pub max_fall: u32,
    pub mastering_max_nits: f64,
    pub rotation_deg: c_int,
    pub color_range: c_int,
    pub pts_origin: i64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct bs_frame_props {
    pub interlaced_frame: c_int,
    pub top_field_first: c_int,
    pub colorspace: c_int,
    pub primaries: c_int,
    pub transfer: c_int,
    pub max_cll: u32,
    pub max_fall: u32,
    pub mastering_max_nits: f64,
    pub rotation_deg: c_int,
    pub color_range: c_int,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct bs_audio_track_info {
    pub stream_index: c_int,
    pub channels: c_int,
    pub sample_rate: c_int,
    pub is_default: c_int,
    pub codec: [c_char; 32],
    pub language: [c_char; 16],
    pub title: [c_char; 128],
}

impl Default for bs_audio_track_info {
    fn default() -> Self {
        Self {
            stream_index: 0,
            channels: 0,
            sample_rate: 0,
            is_default: 0,
            codec: [0; 32],
            language: [0; 16],
            title: [0; 128],
        }
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct bs_video_track_info {
    pub stream_index: c_int,
    pub width: c_int,
    pub height: c_int,
    pub is_default: c_int,
    pub is_forced: c_int,
    pub rotation_deg: c_int,
    pub codec: [c_char; 32],
    pub language: [c_char; 16],
    pub title: [c_char; 128],
}

impl Default for bs_video_track_info {
    fn default() -> Self {
        Self {
            stream_index: 0,
            width: 0,
            height: 0,
            is_default: 0,
            is_forced: 0,
            rotation_deg: 0,
            codec: [0; 32],
            language: [0; 16],
            title: [0; 128],
        }
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct bs_audio_props {
    pub track: c_int,
    pub sample_rate: c_int,
    pub channels: c_int,
    pub bits_per_sample: c_int,
    pub bytes_per_sample: c_int,
    pub is_float: c_int,
    pub num_samples: i64,
    pub num_frames: i64,
    pub start_time: f64,
    pub channel_layout: u64,
    pub has_downmix_info: c_int,
    pub center_mix_level: f64,
    pub surround_mix_level: f64,
    pub lfe_mix_level: f64,
}

#[repr(C)]
#[derive(Default)]
pub struct bs_display_frame {
    pub planes: [*const u8; 2],
    pub strides: [c_int; 2],
    pub width: c_int,
    pub height: c_int,
    pub depth: c_int,
    pub matrix: c_int,
    pub full_range: c_int,
    pub primaries: c_int,
    pub transfer: c_int,
    pub coefficients: [c_int; 4],
    pub lookahead_budget: u64,
    pub interlaced_frame: c_int,
    pub top_field_first: c_int,
    pub colorspace: c_int,
    pub max_cll: u32,
    pub max_fall: u32,
    pub mastering_max_nits: f64,
    pub rotation_deg: c_int,
}

unsafe extern "C" {
    pub fn bs_partial_index_create() -> *mut bs_partial_index;
    pub fn bs_partial_index_free(p: *mut bs_partial_index);
    pub fn bs_partial_index_len(p: *const bs_partial_index) -> i64;
    pub fn bs_partial_index_is_exact_at(p: *const bs_partial_index, n: i64) -> c_int;
    pub fn bs_partial_index_next_keyframe(p: *const bs_partial_index, current: i64) -> i64;
    pub fn bs_partial_index_prev_keyframe(p: *const bs_partial_index, current: i64) -> i64;

    pub fn bs_version() -> c_int;
    pub fn bs_set_ffmpeg_log_level(level: c_int);
    pub fn bs_track_list(
        path_utf8: *const c_char,
        media_types: *mut c_int,
        cap: c_int,
        err: *mut c_char,
        err_len: usize,
    ) -> c_int;
    pub fn bs_audio_track_list(
        path_utf8: *const c_char,
        out: *mut bs_audio_track_info,
        cap: c_int,
        err: *mut c_char,
        err_len: usize,
    ) -> c_int;
    pub fn bs_video_track_list(
        path_utf8: *const c_char,
        out: *mut bs_video_track_info,
        cap: c_int,
        err: *mut c_char,
        err_len: usize,
    ) -> c_int;

    pub fn bs_video_open(
        path_utf8: *const c_char,
        track: c_int,
        threads: c_int,
        cache_mode: c_int,
        cache_path_utf8: *const c_char,
        progress: bs_progress_cb,
        progress_user: *mut c_void,
        out: *mut *mut bs_video,
        err: *mut c_char,
        err_len: usize,
    ) -> c_int;
    pub fn bs_video_open_with_partial(
        path_utf8: *const c_char,
        track: c_int,
        threads: c_int,
        cache_mode: c_int,
        cache_path_utf8: *const c_char,
        partial: *mut bs_partial_index,
        progress: bs_progress_cb,
        progress_user: *mut c_void,
        out: *mut *mut bs_video,
        err: *mut c_char,
        err_len: usize,
    ) -> c_int;
    pub fn bs_video_open_with_partial_and_scene(
        path_utf8: *const c_char,
        track: c_int,
        threads: c_int,
        cache_mode: c_int,
        cache_path_utf8: *const c_char,
        partial: *mut bs_partial_index,
        progress: bs_progress_cb,
        progress_user: *mut c_void,
        scene_cb: bs_scene_frame_cb,
        scene_user: *mut c_void,
        out: *mut *mut bs_video,
        err: *mut c_char,
        err_len: usize,
    ) -> c_int;
    pub fn bs_video_open_cached(
        path_utf8: *const c_char,
        track: c_int,
        threads: c_int,
        cache_mode: c_int,
        cache_path_utf8: *const c_char,
        out: *mut *mut bs_video,
        err: *mut c_char,
        err_len: usize,
    ) -> c_int;
    pub fn bs_video_close(v: *mut bs_video);
    pub fn bs_video_set_cancel(v: *mut bs_video, cb: bs_cancel_cb, user: *mut c_void);
    pub fn bs_video_set_limits(v: *mut bs_video, max_cache_bytes: usize, max_decoders: c_int);
    pub fn bs_video_get_props(v: *const bs_video, out: *mut bs_video_props);
    pub fn bs_video_get_frame_props(v: *const bs_video, out: *mut bs_frame_props);
    pub fn bs_video_frame_table(
        v: *const bs_video,
        pts: *mut i64,
        keyframe: *mut u8,
        count: i64,
    ) -> c_int;
    pub fn bs_d3d11_prewarm();
    pub fn bs_retained_display_frame_free(f: *mut bs_retained_display_frame);
    pub fn bs_video_get_frame_d3d11(
        v: *mut bs_video,
        n: i64,
        playback: c_int,
        out: *mut bs_display_frame,
        err: *mut c_char,
        err_len: usize,
    ) -> c_int;
    pub fn bs_video_get_frame_d3d11_retained(
        v: *mut bs_video,
        n: i64,
        playback: c_int,
        out: *mut bs_display_frame,
        retained_out: *mut *mut bs_retained_display_frame,
        err: *mut c_char,
        err_len: usize,
    ) -> c_int;

    pub fn bs_video_get_frame_rgba(
        v: *mut bs_video,
        n: i64,
        dst: *mut u8,
        stride: isize,
        width: c_int,
        height: c_int,
        pts_out: *mut i64,
        err: *mut c_char,
        err_len: usize,
    ) -> c_int;
    pub fn bs_video_get_frame_rgba_opt(
        v: *mut bs_video,
        n: i64,
        dst: *mut u8,
        stride: isize,
        width: c_int,
        height: c_int,
        tone_map_hdr: c_int,
        pts_out: *mut i64,
        err: *mut c_char,
        err_len: usize,
    ) -> c_int;
    pub fn bs_video_get_frame_planar(
        v: *mut bs_video,
        n: i64,
        dst: *const *mut u8,
        stride: *const isize,
        err: *mut c_char,
        err_len: usize,
    ) -> c_int;

    pub fn bs_audio_open(
        path_utf8: *const c_char,
        track: c_int,
        threads: c_int,
        cache_mode: c_int,
        cache_path_utf8: *const c_char,
        progress: bs_progress_cb,
        progress_user: *mut c_void,
        out: *mut *mut bs_audio,
        err: *mut c_char,
        err_len: usize,
    ) -> c_int;
    pub fn bs_audio_open_cached(
        path_utf8: *const c_char,
        track: c_int,
        threads: c_int,
        cache_mode: c_int,
        cache_path_utf8: *const c_char,
        out: *mut *mut bs_audio,
        err: *mut c_char,
        err_len: usize,
    ) -> c_int;
    pub fn bs_audio_close(a: *mut bs_audio);
    pub fn bs_audio_set_cancel(a: *mut bs_audio, cb: bs_cancel_cb, user: *mut c_void);
    pub fn bs_audio_get_props(a: *const bs_audio, out: *mut bs_audio_props);
    pub fn bs_audio_get_packed(
        a: *mut bs_audio,
        dst: *mut u8,
        start: i64,
        count: i64,
        err: *mut c_char,
        err_len: usize,
    ) -> c_int;

    pub fn bs_quick_open(
        path_utf8: *const c_char,
        track: c_int,
        threads: c_int,
        out: *mut *mut bs_quick,
        err: *mut c_char,
        err_len: usize,
    ) -> c_int;
    pub fn bs_quick_set_partial_index(q: *mut bs_quick, partial: *mut bs_partial_index);
    pub fn bs_quick_close(q: *mut bs_quick);
    pub fn bs_quick_get_frame_d3d11(
        q: *mut bs_quick,
        n: i64,
        out: *mut bs_display_frame,
        err: *mut c_char,
        err_len: usize,
    ) -> c_int;
    pub fn bs_quick_get_frame_d3d11_retained(
        q: *mut bs_quick,
        n: i64,
        out: *mut bs_display_frame,
        retained_out: *mut *mut bs_retained_display_frame,
        err: *mut c_char,
        err_len: usize,
    ) -> c_int;
    pub fn bs_quick_get_props(q: *const bs_quick, out: *mut bs_quick_props);
    pub fn bs_quick_get_frame_props(q: *const bs_quick, out: *mut bs_frame_props);
    pub fn bs_quick_get_frame_rgba_opt(
        q: *mut bs_quick,
        n: i64,
        dst: *mut u8,
        stride: isize,
        width: c_int,
        height: c_int,
        tone_map_hdr: c_int,
        pts_out: *mut i64,
        err: *mut c_char,
        err_len: usize,
    ) -> c_int;
}

#[repr(C)]
pub struct bs_stream_audio {
    _private: [u8; 0],
}

type PacketCallback = unsafe extern "C" fn(*mut c_void, i64, i64, i64, c_int) -> c_int;

unsafe extern "C" {
    pub fn bs_scan_packets(
        path: *const c_char,
        track: c_int,
        cb: PacketCallback,
        user: *mut c_void,
        time_num: *mut c_int,
        time_den: *mut c_int,
        duration_ns: *mut i64,
        trusted: *mut c_int,
        err: *mut c_char,
        err_len: usize,
    ) -> c_int;
    pub fn bs_verify_video_meta(
        path: *const c_char,
        track: c_int,
        width: *mut c_int,
        height: *mut c_int,
        codec: *mut *const c_char,
        err: *mut c_char,
        err_len: usize,
    ) -> c_int;
    pub fn bs_partial_index_read(
        index: *const bs_partial_index,
        start: usize,
        pts: *mut i64,
        keys: *mut u8,
        capacity: usize,
    ) -> usize;
    pub fn bs_partial_index_append(
        index: *mut bs_partial_index,
        start: usize,
        pts: *const i64,
        count: usize,
        keys: *const i64,
        key_count: usize,
    ) -> c_int;
    pub fn bs_partial_index_replace(
        index: *mut bs_partial_index,
        pts: *const i64,
        count: usize,
        keys: *const i64,
        key_count: usize,
    ) -> c_int;
    pub fn bs_partial_index_strictly_increasing(index: *const bs_partial_index) -> c_int;
    pub fn bs_quick_enable_keyframe_preview(
        q: *mut bs_quick,
        err: *mut c_char,
        err_len: usize,
    ) -> c_int;
    pub fn bs_quick_last_exact(q: *const bs_quick, frame: i64) -> c_int;
    pub fn bs_stream_audio_open_track(
        path: *const c_char,
        track: c_int,
        out: *mut *mut bs_stream_audio,
        props: *mut bs_audio_props,
        err: *mut c_char,
        err_len: usize,
    ) -> c_int;
    pub fn bs_stream_audio_close(audio: *mut bs_stream_audio);
    pub fn bs_stream_audio_seek(
        audio: *mut bs_stream_audio,
        target: i64,
        err: *mut c_char,
        err_len: usize,
    ) -> c_int;
    pub fn bs_stream_audio_read(
        audio: *mut bs_stream_audio,
        dst: *mut u8,
        frames: usize,
        written: *mut usize,
        err: *mut c_char,
        err_len: usize,
    ) -> c_int;
}

/// Index-free decoder handle (see `bs_quick_*` in `shim/bs_shim.h`).
#[repr(C)]
pub struct bs_quick {
    _private: [u8; 0],
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct bs_quick_props {
    pub track: c_int,
    pub width: c_int,
    pub height: c_int,
    pub num_frames_estimate: i64,
    pub fps_num: c_int,
    pub fps_den: c_int,
    pub time_base_num: c_int,
    pub time_base_den: c_int,
    pub first_pts: i64,
    pub duration: i64,
    pub sar_num: c_int,
    pub sar_den: c_int,
    pub interlaced_frame: c_int,
    pub top_field_first: c_int,
    pub colorspace: c_int,
    pub primaries: c_int,
    pub transfer: c_int,
    pub max_cll: u32,
    pub max_fall: u32,
    pub mastering_max_nits: f64,
    pub rotation_deg: c_int,
    pub color_range: c_int,
    pub pts_origin: i64,
}

#[cfg(test)]
// Test fixtures use small, known dimensions/channel counts; the casts cannot truncate or wrap.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::too_many_lines
)]
mod tests {
    use super::{audio_interleave, d3d11, hash, scene_downscale, xxh3};
    use std::os::raw::{c_int, c_void};
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn xxh3_reference_vectors_match_scalar_and_avx2() {
        // Reference vectors verified against `xxhash-rust` (`xxh3_64`, default secret, seed 0)
        // for byte sequence `((i * 2654435761) >> 24) as u8`.
        const VECTORS: &[(usize, u64)] = &[
            (0, 0x2D06_8005_38D3_94C2),
            (1, 0xC44B_DFF4_074E_ECDB),
            (3, 0xE140_90F5_54A5_EA90),
            (4, 0x2E8D_078A_566E_9749),
            (8, 0xCD1C_7F88_482F_CAEF),
            (9, 0xBFE4_3DEF_699F_A9E3),
            (16, 0x81E9_EB86_3446_0BB9),
            (17, 0x9998_430F_D0A6_55BE),
            (128, 0x75EC_A5C5_D559_4884),
            (129, 0xA05D_A42E_7A4E_4667),
            (240, 0x5EB2_467C_8C9E_3969),
            (241, 0x2D43_1E98_4C44_1F15),
            (1024, 0xE99D_EF11_45F1_2936),
            (4096, 0x9BF6_7F8D_EFF8_76AE),
        ];

        for &(len, expected) in VECTORS {
            let data: Vec<u8> = (0..len)
                .map(|i| ((i.wrapping_mul(2_654_435_761) >> 24) & 0xFF) as u8)
                .collect();

            let mut scalar = xxh3::Xxh3State::with_avx2(false);
            scalar.update(&data);
            assert_eq!(scalar.digest(), expected, "scalar mismatch at len={len}");
            assert_eq!(
                xxh3::xxh3_64bits(&data),
                expected,
                "runtime dispatch mismatch at len={len}"
            );

            #[cfg(target_arch = "x86_64")]
            if std::is_x86_feature_detected!("avx2") {
                let mut avx2 = xxh3::Xxh3State::with_avx2(true);
                // SAFETY: AVX2 availability verified above.
                unsafe { avx2.update_avx2(&data) };
                assert_eq!(avx2.digest(), expected, "avx2 mismatch at len={len}");
            }
        }
    }

    #[test]
    fn validate_d3d11_frame_rejects_unknown_and_mismatched_formats() {
        const YUV420P: c_int = 0;
        const YUVJ420P: c_int = 12;
        const NV12: c_int = 23;
        const YUV420P10LE: c_int = 62;
        const P010LE: c_int = 158;
        const RGBA: c_int = 26;

        assert_eq!(
            d3d11::bs_rust_validate_d3d11_frame(10, 10, 1920, 1080, 1920, 1080, NV12, YUV420P),
            1
        );
        assert_eq!(
            d3d11::bs_rust_validate_d3d11_frame(10, 10, 1920, 1080, 1920, 1080, NV12, YUVJ420P),
            1
        );
        assert_eq!(
            d3d11::bs_rust_validate_d3d11_frame(
                10,
                10,
                1920,
                1080,
                1920,
                1080,
                P010LE,
                YUV420P10LE
            ),
            1
        );
        assert_eq!(
            d3d11::bs_rust_validate_d3d11_frame(10, 10, 1920, 1080, 1920, 1080, YUV420P, YUV420P),
            0
        );
        assert_eq!(
            d3d11::bs_rust_validate_d3d11_frame(10, 10, 1920, 1080, 1920, 1080, RGBA, RGBA),
            0
        );
        assert_eq!(
            d3d11::bs_rust_validate_d3d11_frame(10, 10, 1920, 1080, 1920, 1080, NV12, YUV420P10LE),
            0
        );
        assert_eq!(
            d3d11::bs_rust_validate_d3d11_frame(10, 10, 0, 1080, 0, 1080, NV12, YUV420P),
            0
        );
    }

    #[test]
    fn hash_video_planes_guards_extreme_shifts_and_overflow() {
        let plane = vec![0xABu8; 64];
        let ptrs = [plane.as_ptr(), plane.as_ptr(), plane.as_ptr()];
        let strides = [8, 8, 8];
        let sample_sizes = [1, 1, 1];
        // SAFETY: Valid 8x8 plane; extreme chroma shifts must safely skip chroma planes.
        let h = unsafe {
            hash::bs_rust_hash_video_planes(
                ptrs.as_ptr(),
                strides.as_ptr(),
                sample_sizes.as_ptr(),
                3,
                8,
                8,
                32,
                64,
            )
        };
        assert_eq!(h, xxh3::xxh3_64bits(&plane));

        let huge_sizes = [c_int::MAX, c_int::MAX, c_int::MAX];
        // SAFETY: Overflowing dimensions/sample sizes are rejected before any read.
        let h2 = unsafe {
            hash::bs_rust_hash_video_planes(
                ptrs.as_ptr(),
                strides.as_ptr(),
                huge_sizes.as_ptr(),
                3,
                c_int::MAX,
                c_int::MAX,
                1,
                1,
            )
        };
        assert_eq!(h2, xxh3::xxh3_64bits(&[]));
    }

    #[test]
    fn scene_downscale_callback_is_reentrant_safe() {
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        unsafe extern "C" fn reentrant_cb(
            user: *mut c_void,
            frame_idx: u32,
            y_downscaled: *const u8,
            w: c_int,
            h: c_int,
        ) -> c_int {
            assert!(!y_downscaled.is_null());
            assert_eq!((w, h), (4, 4));
            if CALLS.fetch_add(1, Ordering::SeqCst) == 0 {
                // SAFETY: `user` points to the 16x16 test plane.
                unsafe {
                    scene_downscale::bs_rust_scene_downscale_and_emit(
                        user.cast::<u8>(),
                        16,
                        16,
                        16,
                        1,
                        8,
                        0,
                        frame_idx + 1,
                        Some(reentrant_cb),
                        std::ptr::null_mut(),
                    );
                }
            }
            0
        }

        let plane = vec![123u8; 16 * 16];
        CALLS.store(0, Ordering::SeqCst);
        // SAFETY: `plane` holds 16x16 bytes.
        unsafe {
            scene_downscale::bs_rust_scene_downscale_and_emit(
                plane.as_ptr(),
                16,
                16,
                16,
                1,
                8,
                0,
                0,
                Some(reentrant_cb),
                plane.as_ptr().cast_mut().cast::<c_void>(),
            );
        }
        assert_eq!(CALLS.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn semiplanar_hash_matches_planar_with_scalar_and_runtime_dispatch() {
        for (width, height) in [
            (1usize, 1usize),
            (15, 3),
            (17, 5),
            (31, 7),
            (33, 9),
            (64, 8),
            (65, 11),
        ] {
            for padded in [false, true] {
                let y_stride = width + usize::from(padded) * 7;
                let uv_stride = width.div_ceil(2) * 2 + usize::from(padded) * 9;

                // NV12 (8-bit, shift 0)
                let mut y8 = vec![0x5au8; y_stride * height];
                let mut uv8 = vec![0xa5u8; uv_stride * height.div_ceil(2)];
                for y in 0..height {
                    for x in 0..width {
                        y8[y * y_stride + x] = ((x * 173 + y * 71) & 0xff) as u8;
                    }
                }
                for y in 0..height.div_ceil(2) {
                    for x in 0..width.div_ceil(2) * 2 {
                        uv8[y * uv_stride + x] = ((x * 131 + y * 37) & 0xff) as u8;
                    }
                }
                let mut planar8 = Vec::new();
                for y in 0..height {
                    planar8.extend_from_slice(&y8[y * y_stride..y * y_stride + width]);
                }
                for plane in 0..2 {
                    for y in 0..height / 2 {
                        for x in 0..width / 2 {
                            planar8.push(uv8[y * uv_stride + 2 * x + plane]);
                        }
                    }
                }
                let expected8 = xxh3::xxh3_64bits(&planar8);
                // SAFETY: Synthetic test planes satisfy stride and dimension bounds.
                let scalar8 = unsafe {
                    hash::hash_nv12_scalar(
                        y8.as_ptr(),
                        y_stride as isize,
                        uv8.as_ptr(),
                        uv_stride as isize,
                        width,
                        height,
                    )
                };
                // SAFETY: Synthetic test planes satisfy stride and dimension bounds.
                let dispatched8 = unsafe {
                    hash::bs_rust_hash_display_planes(
                        y8.as_ptr(),
                        y_stride as i32,
                        uv8.as_ptr(),
                        uv_stride as i32,
                        width as i32,
                        height as i32,
                        0,
                    )
                };
                assert_eq!(scalar8, expected8);
                assert_eq!(dispatched8, expected8);

                // P010LE (10-bit in 16-bit, shift 6)
                let mut y10 = vec![0x5au16; y_stride * height];
                let mut uv10 = vec![0xa5u16; uv_stride * height.div_ceil(2)];
                for y in 0..height {
                    for x in 0..width {
                        y10[y * y_stride + x] =
                            ((((x * 173 + y * 71) << 6) | 0x3f) & 0xffff) as u16;
                    }
                }
                for y in 0..height.div_ceil(2) {
                    for x in 0..width.div_ceil(2) * 2 {
                        uv10[y * uv_stride + x] =
                            ((((x * 131 + y * 37) << 6) | 0x3f) & 0xffff) as u16;
                    }
                }
                let mut planar10 = Vec::new();
                for y in 0..height {
                    for x in 0..width {
                        planar10.extend_from_slice(&(y10[y * y_stride + x] >> 6).to_le_bytes());
                    }
                }
                for plane in 0..2 {
                    for y in 0..height / 2 {
                        for x in 0..width / 2 {
                            planar10.extend_from_slice(
                                &(uv10[y * uv_stride + 2 * x + plane] >> 6).to_le_bytes(),
                            );
                        }
                    }
                }
                let expected10 = xxh3::xxh3_64bits(&planar10);
                // SAFETY: Synthetic test planes satisfy stride and dimension bounds.
                let scalar10 = unsafe {
                    hash::hash_p010_scalar(
                        y10.as_ptr().cast::<u8>(),
                        (y_stride * 2) as isize,
                        uv10.as_ptr().cast::<u8>(),
                        (uv_stride * 2) as isize,
                        width,
                        height,
                    )
                };
                // SAFETY: Synthetic test planes satisfy stride and dimension bounds.
                let dispatched10 = unsafe {
                    hash::bs_rust_hash_display_planes(
                        y10.as_ptr().cast::<u8>(),
                        (y_stride * 2) as i32,
                        uv10.as_ptr().cast::<u8>(),
                        (uv_stride * 2) as i32,
                        width as i32,
                        height as i32,
                        1,
                    )
                };
                assert_eq!(scalar10, expected10);
                assert_eq!(dispatched10, expected10);
            }
        }
    }

    #[test]
    fn scene_downscale_matches_reference_across_edge_dimensions() {
        for (width, height) in [
            (6usize, 6usize),
            (16, 16),
            (33, 19),
            (65, 37),
            (128, 72),
            (323, 181),
        ] {
            for padded in [false, true] {
                let stride = width + usize::from(padded) * 13;
                let mut plane8 = vec![0x5au8; stride * height];
                let mut plane10 = vec![0x3ffu16; stride * height];
                for y in 0..height {
                    for x in 0..width {
                        let v = ((x * 13 + y * 7) & 0xff) as u8;
                        plane8[y * stride + x] = v;
                        plane10[y * stride + x] = u16::from(v) << 2;
                    }
                }
                let mut out8 = Vec::new();
                let mut out10 = Vec::new();
                // SAFETY: Test planes have `stride * height` elements.
                let (w8, h8) = unsafe {
                    scene_downscale::downscale_4x4_u8(
                        plane8.as_ptr(),
                        width,
                        height,
                        stride,
                        &mut out8,
                    )
                };
                // SAFETY: Test planes have `stride * height` elements.
                let (w10, h10) = unsafe {
                    scene_downscale::downscale_4x4_u16(
                        plane10.as_ptr(),
                        width,
                        height,
                        stride,
                        2,
                        &mut out10,
                    )
                };
                assert_eq!((w8, h8), (w10, h10));
                assert_eq!(out8, out10);

                let small = width < 8 || height < 8;
                for dy in 0..h8 {
                    for dx in 0..w8 {
                        let sy0 = if small { dy } else { dy * 4 };
                        let sx0 = if small { dx } else { dx * 4 };
                        let sy1 = if small { dy + 1 } else { (sy0 + 4).min(height) };
                        let sx1 = if small { dx + 1 } else { (sx0 + 4).min(width) };
                        let mut sum = 0u32;
                        let mut cnt = 0u32;
                        for sy in sy0..sy1 {
                            for sx in sx0..sx1 {
                                sum += u32::from(plane8[sy * stride + sx]);
                                cnt += 1;
                            }
                        }
                        assert_eq!(out8[dy * w8 + dx], ((sum + cnt / 2) / cnt) as u8);
                    }
                }
            }
        }
    }

    #[test]
    fn audio_interleave_and_d3d11_budget_invariants() {
        let ch0: Vec<u32> = (0..37).map(|i| i * 3 + 1).collect();
        let ch1: Vec<u32> = (0..37).map(|i| i * 5 + 2).collect();
        let ptrs = [ch0.as_ptr().cast::<u8>(), ch1.as_ptr().cast::<u8>()];
        let mut out_dispatch = vec![0u8; 30 * 2 * 4];
        let mut out_scalar = vec![0u8; 30 * 2 * 4];
        // SAFETY: Both channels hold 37 `u32` samples and `offset + count = 37`.
        unsafe {
            audio_interleave::bs_rust_interleave_audio(
                ptrs.as_ptr(),
                7,
                30,
                2,
                4,
                1,
                out_dispatch.as_mut_ptr(),
            );
            audio_interleave::interleave_audio_scalar(
                ptrs.as_ptr(),
                7,
                30,
                2,
                4,
                true,
                out_scalar.as_mut_ptr(),
            );
        }
        assert_eq!(out_dispatch, out_scalar);

        // #169: Bit-exact checks across 6ch (5.1) and 8ch (7.1) AVX2 kernels and scalar hoisted
        // path across arbitrary sample sizes, offsets, and frame counts.
        for &(ch, sample_bytes, offset, count) in &[
            (6usize, 4usize, 0usize, 0usize),
            (6, 4, 3, 1),
            (6, 4, 5, 7),
            (6, 4, 1, 8),
            (6, 4, 2, 19),
            (6, 2, 3, 15),
            (6, 2, 7, 16),
            (6, 2, 4, 37),
            (8, 4, 2, 7),
            (8, 4, 1, 8),
            (8, 4, 5, 29),
            (8, 2, 3, 16),
            (8, 2, 6, 41),
            (3, 1, 1, 25),
            (5, 8, 2, 17),
            (24, 4, 1, 13),
        ] {
            let total = offset + count;
            let plane_bytes = total * sample_bytes;
            let planes_data: Vec<Vec<u8>> = (0..ch)
                .map(|c| {
                    (0..plane_bytes)
                        .map(|b| ((c * 37 + b * 13 + 7) & 0xFF) as u8)
                        .collect()
                })
                .collect();
            let ptrs: Vec<*const u8> = planes_data.iter().map(Vec::as_ptr).collect();
            let mut got = vec![0u8; count * ch * sample_bytes];
            let mut expected = vec![0u8; count * ch * sample_bytes];
            if count > 0 {
                // SAFETY: Each plane buffer holds `(offset + count) * sample_bytes` readable bytes,
                // and `got`/`expected` hold `count * ch * sample_bytes` writable bytes.
                unsafe {
                    audio_interleave::bs_rust_interleave_audio(
                        ptrs.as_ptr(),
                        offset,
                        count,
                        ch,
                        sample_bytes,
                        1,
                        got.as_mut_ptr(),
                    );
                    audio_interleave::interleave_audio_scalar(
                        ptrs.as_ptr(),
                        offset,
                        count,
                        ch,
                        sample_bytes,
                        true,
                        expected.as_mut_ptr(),
                    );
                }
                assert_eq!(
                    got, expected,
                    "interleave mismatch ch={ch} bytes={sample_bytes} count={count}"
                );
                // Verify directly against packed sample indexing so scalar hoist also matches naive ref.
                for frame in 0..count {
                    for (c, plane) in planes_data.iter().enumerate().take(ch) {
                        let s0 = (offset + frame) * sample_bytes;
                        let d0 = (frame * ch + c) * sample_bytes;
                        assert_eq!(&got[d0..d0 + sample_bytes], &plane[s0..s0 + sample_bytes]);
                    }
                }
            }
        }

        assert_eq!(d3d11::compute_headroom(1_000, 200), 100);
        assert_eq!(d3d11::compute_headroom(200, 1_000), 0);
        assert_eq!(d3d11::compute_display_budget(0, 1080, false, 10_000, 1), 0);
        assert_eq!(
            d3d11::compute_display_budget(1920, 1080, false, 10_000, 1),
            10_000
        );
        assert_eq!(d3d11::bs_rust_sws_colorspace(1, 480), 1);
        assert_eq!(d3d11::bs_rust_sws_colorspace(2, 1080), 1);
        assert_eq!(d3d11::bs_rust_sws_colorspace(2, 480), 5);
    }

    #[test]
    fn version_is_r23() {
        // SAFETY: `bs_version` has no preconditions.
        let v = unsafe { super::bs_version() };
        assert_eq!(v, 2300);
    }

    #[test]
    fn partial_index_tracks_strictly_increasing_pts_across_append_and_replace() {
        // SAFETY: `bs_partial_index_*` operates on an isolated handle owned by this test.
        unsafe {
            use std::ptr::null;

            let idx = super::bs_partial_index_create();
            assert!(!idx.is_null());
            assert_eq!(super::bs_partial_index_strictly_increasing(idx), 0);

            // Ascending append stays strictly increasing.
            let pts_ok = [0i64, 42, 83, 125];
            let keys = [0i64];
            assert_eq!(
                super::bs_partial_index_append(
                    idx,
                    0,
                    pts_ok.as_ptr(),
                    pts_ok.len(),
                    keys.as_ptr(),
                    keys.len()
                ),
                0
            );
            assert_eq!(super::bs_partial_index_strictly_increasing(idx), 1);

            // Appending a duplicate timestamp flips StrictlyIncreasing off permanently until replace/clear.
            let pts_dup = [125i64, 167];
            assert_eq!(
                super::bs_partial_index_append(idx, 4, pts_dup.as_ptr(), pts_dup.len(), null(), 0),
                0
            );
            assert_eq!(super::bs_partial_index_strictly_increasing(idx), 0);

            // Empty replace stays false; strictly increasing replace restores true.
            assert_eq!(
                super::bs_partial_index_replace(idx, null(), 0, null(), 0),
                0
            );
            assert_eq!(super::bs_partial_index_strictly_increasing(idx), 0);

            let rep_ok = [10i64, 20, 30];
            assert_eq!(
                super::bs_partial_index_replace(
                    idx,
                    rep_ok.as_ptr(),
                    rep_ok.len(),
                    keys.as_ptr(),
                    1
                ),
                0
            );
            assert_eq!(super::bs_partial_index_strictly_increasing(idx), 1);

            // Append AV_NOPTS_VALUE resets flag to 0.
            let nopts = [i64::MIN];
            assert_eq!(
                super::bs_partial_index_append(idx, 3, nopts.as_ptr(), 1, null(), 0),
                0
            );
            assert_eq!(super::bs_partial_index_strictly_increasing(idx), 0);

            // Replace containing AV_NOPTS_VALUE or non-increasing step is 0.
            let rep_nopts = [10i64, i64::MIN, 30];
            assert_eq!(
                super::bs_partial_index_replace(
                    idx,
                    rep_nopts.as_ptr(),
                    rep_nopts.len(),
                    keys.as_ptr(),
                    1
                ),
                0
            );
            assert_eq!(super::bs_partial_index_strictly_increasing(idx), 0);

            let rep_desc = [10i64, 30, 20];
            assert_eq!(
                super::bs_partial_index_replace(
                    idx,
                    rep_desc.as_ptr(),
                    rep_desc.len(),
                    keys.as_ptr(),
                    1
                ),
                0
            );
            assert_eq!(super::bs_partial_index_strictly_increasing(idx), 0);

            super::bs_partial_index_free(idx);
        }
    }

    #[test]
    fn hdr_worker_spawn_error_joins_started_threads_cleanly() {
        unsafe extern "C" {
            fn bs_test_hdr_worker_fallback_check() -> c_int;
        }
        // SAFETY: Deterministic test entry point in `bs_shim.cpp` covering RAII worker join guard.
        let rc = unsafe { bs_test_hdr_worker_fallback_check() };
        assert_eq!(rc, super::BS_OK);
    }

    #[test]
    fn w14_p1_ffi_struct_layouts_and_converter_meta_match_c_abi() {
        unsafe extern "C" {
            fn bs_test_w14_abi_and_converter_check(
                frame_props_sz: usize,
                display_frame_sz: usize,
                display_rot_off: usize,
            ) -> c_int;
        }
        assert_eq!(std::mem::size_of::<super::bs_frame_props>(), 48);
        assert_eq!(std::mem::size_of::<super::bs_display_frame>(), 120);
        // SAFETY: Deterministic C++ test entry point in `bs_shim.cpp` checking ABI sizes/offsets
        // and `RgbaConverter::Convert` stream colorimetry + unpack cache hygiene.
        let rc = unsafe {
            bs_test_w14_abi_and_converter_check(
                std::mem::size_of::<super::bs_frame_props>(),
                std::mem::size_of::<super::bs_display_frame>(),
                std::mem::offset_of!(super::bs_display_frame, rotation_deg),
            )
        };
        assert_eq!(rc, super::BS_OK);
    }

    #[test]
    fn w14_p1_scene_downscale_step2_8bit_masks_low_byte_instead_of_saturating_255() {
        unsafe extern "C" fn capture(
            user: *mut c_void,
            _frame_idx: u32,
            plane: *const u8,
            w: c_int,
            h: c_int,
        ) -> c_int {
            // SAFETY: `user` points to `Vec<u8>`, `plane` has `w * h` readable bytes.
            unsafe {
                let dst = &mut *user.cast::<Vec<u8>>();
                let bytes = std::slice::from_raw_parts(
                    plane,
                    usize::try_from(w).unwrap_or(0) * usize::try_from(h).unwrap_or(0),
                );
                dst.extend_from_slice(bytes);
            }
            0
        }

        // Small frame (< 8): direct byte-0 extraction (`[0x40, 0xFF]` -> `0x40`, never `255`).
        let mut small = Vec::with_capacity(4 * 4 * 2);
        for _ in 0..(4 * 4) {
            small.extend_from_slice(&[0x40u8, 0xFFu8]);
        }
        let mut small_out = Vec::<u8>::new();
        // SAFETY: `small` is valid 4x4 packed 2-byte/pixel plane (`stride = 8`), `small_out` valid.
        let rc_small = unsafe {
            scene_downscale::bs_rust_scene_downscale_and_emit(
                small.as_ptr(),
                4,
                4,
                8,
                2,
                8,
                0,
                0,
                Some(capture),
                (&raw mut small_out).cast::<c_void>(),
            )
        };
        assert_eq!(rc_small, 0);
        assert_eq!(small_out, vec![0x40u8; 4 * 4]);

        // Larger frame (>= 8, exercising AVX2 + tail): `[0x40, 0xFF]` box-filters to `0x40`.
        let (w, h) = (36usize, 12usize);
        let mut large = Vec::with_capacity(w * h * 2);
        for _ in 0..(w * h) {
            large.extend_from_slice(&[0x40u8, 0xFFu8]);
        }
        let mut large_out = Vec::<u8>::new();
        // SAFETY: `large` holds `w * h * 2` bytes (`stride = w * 2`).
        let rc_large = unsafe {
            scene_downscale::bs_rust_scene_downscale_and_emit(
                large.as_ptr(),
                w as c_int,
                h as c_int,
                (w * 2) as isize,
                2,
                8,
                0,
                1,
                Some(capture),
                (&raw mut large_out).cast::<c_void>(),
            )
        };
        assert_eq!(rc_large, 0);
        assert_eq!(large_out, vec![0x40u8; w.div_ceil(4) * h.div_ceil(4)]);
    }

    #[test]
    fn w14_shard3_cpp_shim_checks_pass() {
        unsafe extern "C" {
            fn bs_test_w14_shard3_checks(attached_mkv_path: *const super::c_char) -> c_int;
        }
        let mkv_path =
            std::env::temp_dir().join(format!("hlouis_bs_w14_shard3_{}.mkv", std::process::id()));
        let c_mkv = std::ffi::CString::new(mkv_path.to_string_lossy().as_bytes())
            .expect("temp path has no NUL bytes");
        // SAFETY: Deterministic C++ self-test verifying #85, #86, #166, #167, #170, #175.
        let rc = unsafe { bs_test_w14_shard3_checks(c_mkv.as_ptr()) };
        let _ = std::fs::remove_file(&mkv_path);
        assert_eq!(rc, super::BS_OK);
    }

    #[test]
    fn w17_shard1b_cpp_shim_and_null_ffi_checks_pass() {
        unsafe extern "C" {
            fn bs_test_w17_shard1b_checks(
                s24_mkv_path: *const super::c_char,
                seek_mkv_path: *const super::c_char,
            ) -> c_int;
        }
        let pid = std::process::id();
        let s24_path = std::env::temp_dir().join(format!("hlouis_bs_w17_s24_{pid}.mkv"));
        let seek_path = std::env::temp_dir().join(format!("hlouis_bs_w17_seek_{pid}.mkv"));
        let c_s24 = std::ffi::CString::new(s24_path.to_string_lossy().as_bytes())
            .expect("s24 path has no NUL bytes");
        let c_seek = std::ffi::CString::new(seek_path.to_string_lossy().as_bytes())
            .expect("seek path has no NUL bytes");
        // SAFETY: Deterministic C++ self-test covering H13-01, H13-02, H13-03, H13-04, H13-09, H15-10.
        let rc = unsafe { bs_test_w17_shard1b_checks(c_s24.as_ptr(), c_seek.as_ptr()) };
        let _ = std::fs::remove_file(&s24_path);
        let _ = std::fs::remove_file(&seek_path);
        assert_eq!(rc, super::BS_OK);

        // H13-01: Verify FFI boundary null guards from Rust directly.
        let mut err = [0 as super::c_char; 64];
        let mut vprops = super::bs_video_props::default();
        let mut aprops = super::bs_audio_props::default();
        let mut df = super::bs_display_frame::default();
        let mut retained: *mut super::bs_retained_display_frame = std::ptr::null_mut();
        let mut px = [0u8; 4];
        // SAFETY: Passing explicit null handles tests the extern "C" null-safety contract.
        unsafe {
            super::bs_video_set_cancel(std::ptr::null_mut(), None, std::ptr::null_mut());
            super::bs_audio_set_cancel(std::ptr::null_mut(), None, std::ptr::null_mut());
            super::bs_video_get_props(std::ptr::null(), &raw mut vprops);
            super::bs_audio_get_props(std::ptr::null(), &raw mut aprops);
            assert_eq!(
                super::bs_video_frame_table(
                    std::ptr::null(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    1
                ),
                super::BS_ERR
            );
            assert_eq!(
                super::bs_video_get_frame_d3d11_retained(
                    std::ptr::null_mut(),
                    0,
                    0,
                    &raw mut df,
                    &raw mut retained,
                    err.as_mut_ptr(),
                    err.len(),
                ),
                super::BS_ERR
            );
            assert!(retained.is_null());
            assert_eq!(
                super::bs_audio_get_packed(
                    std::ptr::null_mut(),
                    px.as_mut_ptr(),
                    0,
                    1,
                    err.as_mut_ptr(),
                    err.len(),
                ),
                super::BS_ERR
            );
            assert_eq!(super::bs_partial_index_len(std::ptr::null()), 0);
            assert_eq!(super::bs_partial_index_is_exact_at(std::ptr::null(), 0), 0);
            assert_eq!(
                super::bs_partial_index_next_keyframe(std::ptr::null(), 0),
                -1
            );
            assert_eq!(
                super::bs_partial_index_prev_keyframe(std::ptr::null(), 0),
                -1
            );
            assert_eq!(
                super::bs_partial_index_strictly_increasing(std::ptr::null()),
                0
            );
            assert_eq!(
                super::bs_stream_audio_seek(std::ptr::null_mut(), 0, err.as_mut_ptr(), err.len(),),
                super::BS_ERR
            );
            assert_eq!(
                super::bs_quick_get_frame_rgba_opt(
                    std::ptr::null_mut(),
                    0,
                    px.as_mut_ptr(),
                    4,
                    1,
                    1,
                    0,
                    std::ptr::null_mut(),
                    err.as_mut_ptr(),
                    err.len(),
                ),
                super::BS_ERR
            );
            super::bs_partial_index_free(std::ptr::null_mut());
        }
    }

    #[test]
    fn media_11_retained_display_frame_oom_does_not_leak_avframe() {
        unsafe extern "C" {
            fn bs_test_retained_frame_oom_no_leak_check() -> c_int;
        }
        // SAFETY: Deterministic C++ self-test allocating/freeing an in-memory AVFrame.
        let rc = unsafe { bs_test_retained_frame_oom_no_leak_check() };
        assert_eq!(rc, super::BS_OK);
    }

    #[test]
    fn media_02_streaming_audio_io_error_propagates_instead_of_short_eof() {
        unsafe extern "C" {
            fn bs_test_audio_io_error_check() -> c_int;
        }
        // SAFETY: Deterministic C++ self-test using custom in-memory AVIOContext callbacks.
        let rc = unsafe { bs_test_audio_io_error_check() };
        assert_eq!(rc, super::BS_OK);
    }
}
