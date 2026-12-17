//! Video/audio providers behind common traits: `BestSource` (default) and `FFMS2` (fast-open
//! fallback), selectable at runtime.

#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

pub use ffi::bestsource::StreamingAudio;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use thiserror::Error;

/// Maximum byte size accepted for any decoded RGBA8 frame (`256 MiB`, well above 8K RGBA
/// `7680 * 4320 * 4 = 132.7 MiB`, while blocking `65535 * 65535 * 4` 16 GiB OOM allocations).
pub const MAX_FRAME_BYTES: usize = 256 * 1024 * 1024;

/// Computes the byte size of an RGBA8 `width x height` frame, rejecting zero, overflow, or
/// frames exceeding [`MAX_FRAME_BYTES`].
#[inline]
pub fn checked_rgba_frame_bytes(width: u32, height: u32) -> Result<usize, MediaError> {
    usize::try_from(width)
        .ok()
        .and_then(|w| usize::try_from(height).ok().and_then(|h| w.checked_mul(h)))
        .and_then(|px| px.checked_mul(4))
        .filter(|&n| n > 0 && n <= MAX_FRAME_BYTES)
        .ok_or(MediaError::InvalidMetadata)
}

#[inline]
pub(crate) fn try_reserve_and_zero_rgba(
    out_rgba: &mut Vec<u8>,
    total: usize,
) -> Result<(), MediaError> {
    if total > MAX_FRAME_BYTES {
        return Err(MediaError::InvalidMetadata);
    }
    if out_rgba.capacity() < total {
        out_rgba.clear();
        out_rgba
            .try_reserve_exact(total)
            .map_err(|_| MediaError::InvalidMetadata)?;
    }
    out_rgba.resize(total, 0);
    Ok(())
}

/// Normalizes `(fps_num, fps_den)` to `(24000, 1001)` when either component is non-positive
/// or produces a non-finite rate.
#[must_use]
pub(crate) fn normalize_fps_pair(fps_num: i64, fps_den: i64) -> (i64, i64) {
    if fps_num > 0 && fps_den > 0 {
        let fps = fps_num as f64 / fps_den as f64;
        if fps.is_finite() && fps > 0.0 {
            return (fps_num, fps_den);
        }
    }
    (24_000, 1_001)
}

/// Builds `num_frames` CFR millisecond timestamps starting from `first_ms` with saturating math
/// and fallible allocation.
pub(crate) fn build_cfr_pts_ms(
    num_frames: usize,
    first_ms: i64,
    fps_num: i64,
    fps_den: i64,
) -> Result<Vec<i64>, MediaError> {
    let (num, den) = normalize_fps_pair(fps_num, fps_den);
    let mut out = Vec::new();
    out.try_reserve_exact(num_frames)
        .map_err(|_| MediaError::InvalidMetadata)?;
    for i in 0..num_frames {
        let idx = i64::try_from(i).unwrap_or(i64::MAX);
        let delta = pts_to_ms_rounded(idx.saturating_mul(den), 1000, num);
        out.push(first_ms.saturating_add(delta));
    }
    Ok(out)
}

/// Replaces degenerate constant `frame_pts_ms` (`first == last` across `len > 1`, e.g. when every
/// packet carried `AV_NOPTS_VALUE`) with synthetic CFR millisecond timestamps.
pub(crate) fn sanitize_frame_pts_ms(frame_pts_ms: &mut [i64], fps_num: i64, fps_den: i64) -> bool {
    let Some(&first) = frame_pts_ms.first() else {
        return false;
    };
    let Some(&last) = frame_pts_ms.last() else {
        return false;
    };
    if frame_pts_ms.len() <= 1 || first != last {
        return false;
    }
    let (num, den) = normalize_fps_pair(fps_num, fps_den);
    for (i, slot) in frame_pts_ms.iter_mut().enumerate() {
        let idx = i64::try_from(i).unwrap_or(i64::MAX);
        *slot = first.saturating_add(pts_to_ms_rounded(idx.saturating_mul(den), 1000, num));
    }
    true
}

fn timestamp_ns(pts: i64, num: i32, den: i32) -> i64 {
    if pts == i64::MIN || num <= 0 || den <= 0 {
        return i64::MIN;
    }
    let ns = i128::from(pts) * i128::from(num) * 1_000_000_000;
    let den = i128::from(den);
    let rounded = (ns.abs() + den / 2) / den * ns.signum();
    i64::try_from(rounded).unwrap_or(if rounded < 0 { i64::MIN + 1 } else { i64::MAX })
}

pub(crate) fn compute_ffms_fps_and_duration(
    fps_num: i64,
    fps_den: i64,
    last_end_time_s: f64,
    last_pts_ms: Option<i64>,
) -> (f64, f64) {
    let fps = if fps_num > 0 && fps_den > 0 {
        fps_num as f64 / fps_den as f64
    } else {
        23.976
    };
    let duration_ms = if last_end_time_s.is_finite() && last_end_time_s > 0.0 {
        last_end_time_s * 1000.0
    } else if let Some(last_pts) = last_pts_ms {
        last_pts as f64 + (1000.0 / fps.max(1.0))
    } else {
        0.0
    };
    (fps, duration_ms)
}

mod bestsource;
mod index_store;
pub mod partial_protocol;
pub mod scene_feed;
mod verify;
pub mod verify_scheduler;
pub use partial_protocol::{PartialBatchAccumulator, decode_frame_batch, encode_frame_batch};
pub use scene_feed::{
    CachedLumaSource, CachedRgbaSource, SceneFrameConsumer, SceneFrameSource, SceneTap,
};
pub use verify::dispatch_verify_helper;
pub use verify_scheduler::{
    PowerSource, VerifyMode, VerifyScheduler, VerifySchedulerConfig, VideoCodecClass,
    recommended_verify_threads,
};
mod preindex;
mod provider;
mod quick;

pub use bestsource::{
    BestSourceAudio, BestSourceOptions, BestSourceProvider, DisplayFrame, IndexCache,
    OwnedDisplayFrame, OwnedPlane, PlanarFormat, PlanarFrame, track_types,
};
pub use ffi::bestsource::{
    AudioTrackDesc, DisplayPlane, PartialIndex, VideoTrackDesc, VideoTrackEntry, list_audio_tracks,
    list_video_tracks,
};
pub use ffi::win::{
    PreviewPresence, ThreadPriority, process_cpu_time, process_memory_bytes,
    set_current_process_high_qos, set_current_thread_eco_qos, set_current_thread_priority,
};
pub use index_store::{DEFAULT_TMP_STALE_AGE, IndexStore};
pub use preindex::{PreindexHandle, PreindexProgress, list_sibling_videos};
pub use provider::{
    AudioDownmixInfo, AudioInfo, AudioProvider, AudioUpgradeStatus, FastOpen, HybridOptions,
    HybridVideo, IndexPhase, IndexProgress, ProviderKind, UpgradeStatus, VideoProvider,
    background_decode_threads, open_video,
};
pub use quick::QuickVideo;

/// Errors returned by the FFMS2 video source.
#[derive(Debug, Error)]
pub enum MediaError {
    #[error("video path is not valid UTF-8")]
    InvalidPath,
    #[error("video path contains an interior NUL byte")]
    InteriorNul(#[from] std::ffi::NulError),
    #[error("video indexing was cancelled")]
    Cancelled,
    #[error("FFMS2 error: {0}")]
    Ffms(String),
    #[error("BestSource error: {0}")]
    BestSource(String),
    #[error("video file has no usable video stream or invalid dimensions")]
    InvalidMetadata,
    #[error("requested frame {frame} out of range (total {total})")]
    FrameOutOfRange { frame: usize, total: usize },
}

impl MediaError {
    /// Returns `true` when this error indicates permanent hardware-decode unavailability
    /// (such as D3D11VA device creation failing on this adapter), rather than a single
    /// frame seek/decode failure that can fall back to software for that request only.
    #[must_use]
    pub fn is_permanent_hardware_error(&self) -> bool {
        matches!(
            self,
            Self::BestSource(msg)
                if msg.contains("could not create a D3D11VA")
                    || msg.contains("D3D11VA is disabled for this file")
                    || msg.contains("does not support device type")
                    || msg.contains("could not decode the first D3D11VA preview frame")
                    || msg.contains("D3D11VA frame readback failed")
                    || msg.contains("Failed to create a ")
        )
    }

    /// Returns `true` when the active hardware backend does not support this video codec
    /// (software-only formats such as FFV1 or `DivX3`), so playback should remain quietly on SW.
    #[must_use]
    pub fn is_unsupported_hardware_codec(&self) -> bool {
        matches!(
            self,
            Self::BestSource(msg) if msg.contains("does not support device type")
        )
    }
}

/// Check the source rate against every original timestamp, before any
/// playback repair, time-origin normalization or millisecond rounding.
/// Compare on the raw tick grid; never fit a rate to just the first frame.
struct IndexedCfr {
    rate: Option<(u64, u64)>,
    ticks_num: u128,
    ticks_den: u128,
}

impl IndexedCfr {
    fn new(n: i64, d: i64, tb_ms_num: i64, tb_den: i64) -> Self {
        let mut result = Self {
            rate: None,
            ticks_num: 0,
            ticks_den: 0,
        };
        if n <= 0 || d <= 0 || tb_ms_num <= 0 || tb_den <= 0 {
            return result;
        }
        let num = u128::from(d.cast_unsigned()) * 1000;
        let Some(num) = num.checked_mul(u128::from(tb_den.cast_unsigned())) else {
            return result;
        };
        let den = u128::from(n.cast_unsigned()) * u128::from(tb_ms_num.cast_unsigned());
        // A coarser than millisecond timebase must have integral ticks/frame.
        if num >= den && (tb_ms_num <= tb_den || num.is_multiple_of(den)) {
            result.rate = Some((n.cast_unsigned(), d.cast_unsigned()));
            result.ticks_num = num;
            result.ticks_den = den;
        }
        result
    }

    // FFMS2 sometimes reports a whole-microsecond frame duration even
    // when the track has finer ticks. Recover the exact fraction only when
    // it rounds to that reported duration. Every subsequent PTS must then
    // match the integral tick cadence exactly (not just to the nearest ms).
    fn exact_tick_rate(&self, n: u64, d: u64, delta: u128) -> Option<(u64, u64)> {
        let n = u128::from(n);
        let d = u128::from(d);
        let numerator = self.ticks_num / d;
        let denominator = (self.ticks_den / n).checked_mul(delta)?;
        let observed_us = denominator
            .checked_mul(1_000_000)?
            .checked_add(numerator / 2)?
            / numerator;
        if denominator == 0 || observed_us.checked_mul(n)? != d * 1_000_000 {
            return None;
        }
        let (mut a, mut b) = (numerator, denominator);
        while b != 0 {
            (a, b) = (b, a % b);
        }
        Some((
            u64::try_from(numerator / a).ok()?,
            u64::try_from(denominator / a).ok()?,
        ))
    }

    fn observe(&mut self, index: usize, pts: i64) {
        let Some((n, d)) = self.rate else {
            return;
        };
        let Ok(tick) = u128::try_from(pts) else {
            self.rate = None;
            return;
        };
        if index == 1
            && !self.ticks_num.is_multiple_of(self.ticks_den)
            && let Some(rate) = self.exact_tick_rate(n, d, tick)
        {
            self.rate = Some(rate);
            self.ticks_num = tick;
            self.ticks_den = 1;
        }
        let expected = self.ticks_num.checked_mul(index as u128);
        let actual = self.ticks_den.checked_mul(tick);
        if !matches!((expected, actual), (Some(e), Some(a)) if e.abs_diff(a) <= self.ticks_den / 2)
        {
            self.rate = None;
        }
    }

    fn finish(self, count: usize) -> Option<(u64, u64)> {
        self.rate.filter(|_| count >= 3)
    }
}

/// Source tags captured before any software or hardware RGB conversion.
/// Travel with each index snapshot, even if the next worker event is delayed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourceVideoMetadata {
    /// Declared scalar rate verified against every indexed source PTS.
    /// A preview or repaired timeline is never sufficient evidence.
    pub verified_cfr: Option<(u64, u64)>,
    /// Clockwise quarter-turn display rotation.
    pub rotation_deg: i32,
    /// Source `FFmpeg` `AVColorSpace` enum, 2 means unspecified.
    pub colorspace: i32,
    /// Source `FFmpeg` `AVColorRange` enum: 0 unknown, 1 limited, 2 full.
    pub color_range: i32,
}

impl Default for SourceVideoMetadata {
    fn default() -> Self {
        Self {
            verified_cfr: None,
            rotation_deg: 0,
            colorspace: 2,
            color_range: 0,
        }
    }
}

/// Static metadata and frame index extracted after opening a video file.
#[derive(Debug, Clone)]
pub struct VideoInfo {
    pub width: u32,
    pub height: u32,
    pub num_frames: usize,
    pub fps_num: i64,
    pub fps_den: i64,
    pub fps: f64,
    pub duration_ms: f64,
    pub keyframes: Vec<usize>,
    pub frame_pts_ms: Vec<i64>,
    /// Sample (pixel) aspect ratio of the stream; `0` means unknown (treated as `1:1`).
    pub sar_num: u32,
    pub sar_den: u32,
    pub source: SourceVideoMetadata,
}

impl VideoInfo {
    /// Sample aspect ratio `(num, den)`, `(1, 1)` when the stream does not specify one.
    #[must_use]
    pub const fn sar(&self) -> (u32, u32) {
        if self.sar_num == 0 || self.sar_den == 0 {
            (1, 1)
        } else {
            (self.sar_num, self.sar_den)
        }
    }

    /// Finds the next keyframe strictly after `current`.
    #[must_use]
    pub fn next_keyframe(&self, current: usize) -> Option<usize> {
        let pos = self.keyframes.partition_point(|&kf| kf <= current);
        self.keyframes.get(pos).copied()
    }

    /// Finds the previous keyframe strictly before `current`.
    #[must_use]
    pub fn prev_keyframe(&self, current: usize) -> Option<usize> {
        let pos = self.keyframes.partition_point(|&kf| kf < current);
        pos.checked_sub(1)
            .and_then(|idx| self.keyframes.get(idx).copied())
    }

    /// Returns `true` if `frame` is a keyframe.
    #[must_use]
    pub fn is_keyframe(&self, frame: usize) -> bool {
        self.keyframes.binary_search(&frame).is_ok()
    }
}

/// Stream- and frame-level interlacing, colorimetry, HDR metadata, and orientation properties.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct VideoFrameProps {
    pub interlaced_frame: bool,
    pub top_field_first: bool,
    /// Raw `FFmpeg` `AVColorSpace` enum (`15` = Dolby Vision Profile 5 `AVCOL_SPC_IPT_C2`).
    pub colorspace: i32,
    /// Raw `FFmpeg` `AVColorPrimaries` enum (`9` = BT.2020).
    pub primaries: i32,
    /// Raw `FFmpeg` `AVColorTransferCharacteristic` enum (`16` = SMPTE ST.2084 PQ, `18` = HLG).
    pub transfer: i32,
    pub max_cll: u32,
    pub max_fall: u32,
    pub mastering_max_nits: f32,
    /// Clockwise display rotation normalized to `{0, 90, 180, 270}` degrees.
    pub rotation_deg: i32,
}

/// Stream-level video colorimetry, HDR, interlacing, and display orientation metadata.
pub type VideoStreamMetadata = VideoFrameProps;

impl VideoFrameProps {
    /// Returns `true` when the signal uses PQ ST.2084, HLG, or Dolby Vision Profile 5 (`IPT_C2`).
    #[must_use]
    pub const fn is_hdr(&self) -> bool {
        self.transfer == bestsource_sys::AVCOL_TRC_SMPTE2084
            || self.transfer == bestsource_sys::AVCOL_TRC_ARIB_STD_B67
            || self.colorspace == bestsource_sys::AVCOL_SPC_IPT_C2
    }

    #[must_use]
    #[allow(clippy::cast_possible_truncation)]
    pub(crate) fn from_raw(p: &bestsource_sys::bs_frame_props) -> Self {
        Self {
            interlaced_frame: p.interlaced_frame != 0,
            top_field_first: p.top_field_first != 0,
            colorspace: p.colorspace,
            primaries: p.primaries,
            transfer: p.transfer,
            max_cll: p.max_cll,
            max_fall: p.max_fall,
            mastering_max_nits: if p.mastering_max_nits.is_finite() && p.mastering_max_nits > 0.0 {
                p.mastering_max_nits as f32
            } else {
                0.0
            },
            rotation_deg: p.rotation_deg,
        }
    }

    #[must_use]
    #[allow(clippy::cast_possible_truncation)]
    pub(crate) fn from_video_props(p: &bestsource_sys::bs_video_props) -> Self {
        Self {
            interlaced_frame: p.interlaced_frame != 0,
            top_field_first: p.top_field_first != 0,
            colorspace: p.colorspace,
            primaries: p.primaries,
            transfer: p.transfer,
            max_cll: p.max_cll,
            max_fall: p.max_fall,
            mastering_max_nits: if p.mastering_max_nits.is_finite() && p.mastering_max_nits > 0.0 {
                p.mastering_max_nits as f32
            } else {
                0.0
            },
            rotation_deg: p.rotation_deg,
        }
    }

    #[must_use]
    #[allow(clippy::cast_possible_truncation)]
    pub(crate) fn from_quick_props(p: &bestsource_sys::bs_quick_props) -> Self {
        Self {
            interlaced_frame: p.interlaced_frame != 0,
            top_field_first: p.top_field_first != 0,
            colorspace: p.colorspace,
            primaries: p.primaries,
            transfer: p.transfer,
            max_cll: p.max_cll,
            max_fall: p.max_fall,
            mastering_max_nits: if p.mastering_max_nits.is_finite() && p.mastering_max_nits > 0.0 {
                p.mastering_max_nits as f32
            } else {
                0.0
            },
            rotation_deg: p.rotation_deg,
        }
    }
}

mod ffi {
    pub(crate) mod bestsource;
    pub(crate) mod win;

    use super::{MediaError, VideoInfo};
    use ffms2_sys::{
        FFMS_CreateIndexer, FFMS_CreateVideoSource, FFMS_DestroyIndex, FFMS_DestroyVideoSource,
        FFMS_DoIndexing2, FFMS_ErrorInfo, FFMS_Frame, FFMS_GetFirstTrackOfType, FFMS_GetFrame,
        FFMS_GetFrameInfo, FFMS_GetNumFrames, FFMS_GetPixFmt, FFMS_GetTimeBase,
        FFMS_GetTrackFromVideo, FFMS_GetVersion, FFMS_GetVideoProperties, FFMS_IEH_ABORT,
        FFMS_Index, FFMS_Init, FFMS_LOG_WARNING, FFMS_RESIZER_FAST_BILINEAR, FFMS_SEEK_NORMAL,
        FFMS_SetLogLevel, FFMS_SetOutputFormatV2, FFMS_SetProgressCallback, FFMS_TYPE_AUDIO,
        FFMS_TYPE_VIDEO, FFMS_TrackTypeIndexSettings, FFMS_VideoProperties, FFMS_VideoSource,
    };
    use std::ffi::{CStr, CString};
    use std::os::raw::{c_char, c_int, c_void};
    use std::path::Path;
    use std::ptr::NonNull;
    use std::sync::Once;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// Copies `height` rows of `row_bytes` (with source stride `linesize`) into `out_rgba`
    /// without pre-zeroing uninitialized capacity.
    #[inline]
    pub(crate) fn copy_rgba_rows(
        src: &[u8],
        linesize: usize,
        row_bytes: usize,
        height: usize,
        total_bytes: usize,
        out_rgba: &mut Vec<u8>,
    ) -> Result<(), MediaError> {
        if total_bytes > crate::MAX_FRAME_BYTES {
            return Err(MediaError::InvalidMetadata);
        }
        if out_rgba.capacity() < total_bytes {
            out_rgba.clear();
            out_rgba
                .try_reserve_exact(total_bytes)
                .map_err(|_| MediaError::InvalidMetadata)?;
        }
        // SAFETY: Caller verified `src.len() >= (height - 1) * linesize + row_bytes` and
        // `out_rgba.capacity() >= total_bytes == height * row_bytes`. Every byte in
        // `0..total_bytes` is written before `set_len(total_bytes)`.
        unsafe {
            let src_base = src.as_ptr();
            let dst_base = out_rgba.as_mut_ptr();
            if linesize == row_bytes {
                std::ptr::copy_nonoverlapping(src_base, dst_base, total_bytes);
            } else {
                let mut s = src_base;
                let mut d = dst_base;
                let mut rem = height;
                while rem >= 4 {
                    std::ptr::copy_nonoverlapping(s, d, row_bytes);
                    std::ptr::copy_nonoverlapping(s.add(linesize), d.add(row_bytes), row_bytes);
                    std::ptr::copy_nonoverlapping(
                        s.add(linesize * 2),
                        d.add(row_bytes * 2),
                        row_bytes,
                    );
                    std::ptr::copy_nonoverlapping(
                        s.add(linesize * 3),
                        d.add(row_bytes * 3),
                        row_bytes,
                    );
                    s = s.add(linesize * 4);
                    d = d.add(row_bytes * 4);
                    rem -= 4;
                }
                for _ in 0..rem {
                    std::ptr::copy_nonoverlapping(s, d, row_bytes);
                    s = s.add(linesize);
                    d = d.add(row_bytes);
                }
            }
            out_rgba.set_len(total_bytes);
        }
        Ok(())
    }

    static FFMS_INIT: Once = Once::new();

    fn ensure_init() {
        FFMS_INIT.call_once(|| {
            // SAFETY: `FFMS_Init(0, 1)` initializes FFMS2/FFmpeg globals with UTF-8 paths on Windows.
            unsafe {
                FFMS_Init(0, 1);
                FFMS_SetLogLevel(FFMS_LOG_WARNING);
            }
        });
    }

    struct ErrorBuf {
        buf: [c_char; 1024],
    }

    impl ErrorBuf {
        fn new() -> Self {
            Self { buf: [0; 1024] }
        }

        fn as_info(&mut self) -> FFMS_ErrorInfo {
            FFMS_ErrorInfo {
                ErrorType: 0,
                SubType: 0,
                BufferSize: c_int::try_from(self.buf.len()).unwrap_or(1024),
                Buffer: self.buf.as_mut_ptr(),
            }
        }

        fn message(&self) -> String {
            // SAFETY: `self.buf` is always NUL-terminated by FFMS2 or initialized to 0.
            let cstr = unsafe { CStr::from_ptr(self.buf.as_ptr()) };
            cstr.to_string_lossy().into_owned()
        }
    }

    struct CallbackState<'a> {
        cancel: &'a AtomicBool,
        on_progress: &'a mut dyn FnMut(i64, i64),
    }

    // SAFETY: Invoked synchronously by `FFMS_DoIndexing2` while `CallbackState` lives on stack.
    unsafe extern "C" fn progress_trampoline(
        current: i64,
        total: i64,
        ic_private: *mut c_void,
    ) -> c_int {
        if ic_private.is_null() {
            return 0;
        }
        // SAFETY: `ic_private` points to the stack-pinned `CallbackState` during `FFMS_DoIndexing2`.
        let state = unsafe { &mut *ic_private.cast::<CallbackState<'_>>() };
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            (state.on_progress)(current, total);
        }))
        .is_err();
        if panicked {
            return 1;
        }
        i32::from(state.cancel.load(Ordering::Relaxed))
    }

    struct IndexGuard(NonNull<FFMS_Index>);

    impl Drop for IndexGuard {
        fn drop(&mut self) {
            // SAFETY: `IndexGuard` uniquely owns the `FFMS_Index` returned by `FFMS_DoIndexing2`.
            unsafe { FFMS_DestroyIndex(self.0.as_ptr()) };
        }
    }

    struct VideoGuard(NonNull<FFMS_VideoSource>);

    impl Drop for VideoGuard {
        fn drop(&mut self) {
            // SAFETY: `VideoGuard` uniquely owns the `FFMS_VideoSource` handle.
            unsafe { FFMS_DestroyVideoSource(self.0.as_ptr()) };
        }
    }

    /// Normalizes arbitrary container display rotation angles to `{0, 90, 180, 270}` clockwise.
    #[inline]
    #[must_use]
    pub(crate) const fn normalize_rotation_deg(raw_deg: i32) -> i32 {
        let rem = raw_deg.rem_euclid(360);
        ((rem + 45) / 90 * 90) % 360
    }

    #[must_use]
    #[allow(clippy::cast_possible_truncation)]
    pub(crate) fn ffms_stream_metadata_from_props(
        props: &FFMS_VideoProperties,
        probe: Option<&FFMS_Frame>,
    ) -> crate::VideoStreamMetadata {
        let rotation_deg = normalize_rotation_deg(props.Rotation);
        let props_colorspace = if props.ColorSpace == 0 {
            bestsource_sys::AVCOL_SPC_UNSPECIFIED
        } else {
            props.ColorSpace
        };
        let props_nits = if props.HasMasteringDisplayLuminance != 0
            && props.MasteringDisplayMaxLuminance.is_finite()
            && props.MasteringDisplayMaxLuminance > 0.0
        {
            props.MasteringDisplayMaxLuminance as f32
        } else {
            0.0
        };
        let Some(f) = probe else {
            return crate::VideoStreamMetadata {
                interlaced_frame: false,
                top_field_first: props.TopFieldFirst != 0,
                colorspace: props_colorspace,
                primaries: bestsource_sys::AVCOL_PRI_UNSPECIFIED,
                transfer: bestsource_sys::AVCOL_TRC_UNSPECIFIED,
                max_cll: if props.HasContentLightLevel != 0 {
                    props.ContentLightLevelMax
                } else {
                    0
                },
                max_fall: if props.HasContentLightLevel != 0 {
                    props.ContentLightLevelAverage
                } else {
                    0
                },
                mastering_max_nits: props_nits,
                rotation_deg,
            };
        };
        let interlaced_frame = f.InterlacedFrame != 0;
        let top_field_first = if interlaced_frame {
            f.TopFieldFirst != 0
        } else {
            props.TopFieldFirst != 0
        };
        let colorspace = if f.ColorSpace != bestsource_sys::AVCOL_SPC_UNSPECIFIED
            && (f.ColorSpace != 0 || props_colorspace == bestsource_sys::AVCOL_SPC_UNSPECIFIED)
        {
            f.ColorSpace
        } else {
            props_colorspace
        };
        let primaries = if f.ColorPrimaries != 0 {
            f.ColorPrimaries
        } else {
            bestsource_sys::AVCOL_PRI_UNSPECIFIED
        };
        let transfer = if f.TransferCharateristics != 0 {
            f.TransferCharateristics
        } else {
            bestsource_sys::AVCOL_TRC_UNSPECIFIED
        };
        let (max_cll, max_fall) = if f.HasContentLightLevel != 0 {
            (f.ContentLightLevelMax, f.ContentLightLevelAverage)
        } else if props.HasContentLightLevel != 0 {
            (props.ContentLightLevelMax, props.ContentLightLevelAverage)
        } else {
            (0, 0)
        };
        let mastering_max_nits = if f.HasMasteringDisplayLuminance != 0
            && f.MasteringDisplayMaxLuminance.is_finite()
            && f.MasteringDisplayMaxLuminance > 0.0
        {
            f.MasteringDisplayMaxLuminance as f32
        } else {
            props_nits
        };
        crate::VideoStreamMetadata {
            interlaced_frame,
            top_field_first,
            colorspace,
            primaries,
            transfer,
            max_cll,
            max_fall,
            mastering_max_nits,
            rotation_deg,
        }
    }

    #[must_use]
    #[allow(clippy::cast_possible_truncation)]
    pub(crate) fn ffms_frame_props_from_frame(
        frame: &FFMS_Frame,
        stream_meta: &crate::VideoStreamMetadata,
    ) -> crate::VideoFrameProps {
        let mut out = *stream_meta;
        out.interlaced_frame = frame.InterlacedFrame != 0;
        out.top_field_first = frame.TopFieldFirst != 0;
        if frame.ColorSpace != 0 && frame.ColorSpace != bestsource_sys::AVCOL_SPC_UNSPECIFIED {
            out.colorspace = frame.ColorSpace;
        }
        if frame.ColorPrimaries != 0
            && frame.ColorPrimaries != bestsource_sys::AVCOL_PRI_UNSPECIFIED
        {
            out.primaries = frame.ColorPrimaries;
        }
        if frame.TransferCharateristics != 0
            && frame.TransferCharateristics != bestsource_sys::AVCOL_TRC_UNSPECIFIED
        {
            out.transfer = frame.TransferCharateristics;
        }
        if frame.HasContentLightLevel != 0 {
            out.max_cll = frame.ContentLightLevelMax;
            out.max_fall = frame.ContentLightLevelAverage;
        }
        if frame.HasMasteringDisplayLuminance != 0
            && frame.MasteringDisplayMaxLuminance.is_finite()
            && frame.MasteringDisplayMaxLuminance > 0.0
        {
            out.mastering_max_nits = frame.MasteringDisplayMaxLuminance as f32;
        }
        out
    }

    pub(crate) struct RawVideoSource {
        source: VideoGuard,
        info: VideoInfo,
        selected_track: i32,
        stream_meta: crate::VideoStreamMetadata,
        last_frame_props: crate::VideoFrameProps,
    }

    // SAFETY: `RawVideoSource` owns the underlying `FFMS_VideoSource` exclusively and is only
    // mutated through `&mut self` on a single owning thread.
    unsafe impl Send for RawVideoSource {}

    impl RawVideoSource {
        pub(crate) fn version() -> i32 {
            ensure_init();
            // SAFETY: `FFMS_GetVersion` is safe to call once `FFMS_Init` has run.
            unsafe { FFMS_GetVersion() }
        }

        pub(crate) fn open_track_with_progress(
            path: &Path,
            track: i32,
            cancel: &AtomicBool,
            mut on_progress: impl FnMut(i64, i64),
        ) -> Result<Self, MediaError> {
            if cancel.load(Ordering::Acquire) {
                return Err(MediaError::Cancelled);
            }
            ensure_init();
            let path_str = path.to_str().ok_or(MediaError::InvalidPath)?;
            let c_path = CString::new(path_str)?;

            let index = run_indexer(&c_path, cancel, &mut on_progress)?;
            let mut err = ErrorBuf::new();
            let mut err_info = err.as_info();

            let track_idx = if track >= 0 {
                if let Ok(tracks) = crate::list_video_tracks(path)
                    && !tracks.iter().any(|t| t.stream_index == track)
                {
                    return Err(MediaError::InvalidMetadata);
                }
                c_int::from(track)
            } else if track < -1 {
                let want = track
                    .checked_neg()
                    .and_then(|n| n.checked_sub(1))
                    .and_then(|n| usize::try_from(n).ok())
                    .ok_or(MediaError::InvalidMetadata)?;
                crate::list_video_tracks(path)?
                    .get(want)
                    .and_then(|t| c_int::try_from(t.stream_index).ok())
                    .ok_or(MediaError::InvalidMetadata)?
            } else if let Ok(tracks) = crate::list_video_tracks(path) {
                tracks
                    .first()
                    .and_then(|t| c_int::try_from(t.stream_index).ok())
                    .ok_or(MediaError::InvalidMetadata)?
            } else {
                // SAFETY: `index.0` is valid.
                let first = unsafe {
                    FFMS_GetFirstTrackOfType(index.0.as_ptr(), FFMS_TYPE_VIDEO, &raw mut err_info)
                };
                if first < 0 {
                    return Err(MediaError::Ffms(err.message()));
                }
                first
            };

            let threads = std::thread::available_parallelism()
                .map_or(4, |n| c_int::try_from(n.get().min(4)).unwrap_or(4));

            // SAFETY: `c_path` and `index.0` are valid; `FFMS_CreateVideoSource` copies needed
            // track data so `index` can be dropped afterward.
            let src_ptr = unsafe {
                FFMS_CreateVideoSource(
                    c_path.as_ptr(),
                    track_idx,
                    index.0.as_ptr(),
                    threads,
                    FFMS_SEEK_NORMAL,
                    &raw mut err_info,
                )
            };
            let source =
                VideoGuard(NonNull::new(src_ptr).ok_or_else(|| MediaError::Ffms(err.message()))?);
            drop(index);

            let (width, height, tags, stream_meta) = configure_rgba_output(source.0)?;
            let info = extract_video_info(source.0, width, height, tags)?;

            Ok(Self {
                source,
                info,
                selected_track: track_idx,
                stream_meta,
                last_frame_props: stream_meta,
            })
        }

        pub(crate) fn info(&self) -> &VideoInfo {
            &self.info
        }

        pub(crate) const fn selected_track(&self) -> Option<i32> {
            if self.selected_track >= 0 {
                Some(self.selected_track)
            } else {
                None
            }
        }

        pub(crate) const fn stream_metadata(&self) -> crate::VideoStreamMetadata {
            self.stream_meta
        }

        pub(crate) const fn last_frame_props(&self) -> crate::VideoFrameProps {
            self.last_frame_props
        }

        pub(crate) fn decode_frame_into(
            &mut self,
            frame_index: usize,
            out_rgba: &mut Vec<u8>,
        ) -> Result<i64, MediaError> {
            if frame_index >= self.info.num_frames {
                return Err(MediaError::FrameOutOfRange {
                    frame: frame_index,
                    total: self.info.num_frames,
                });
            }

            let n = c_int::try_from(frame_index).map_err(|_| MediaError::FrameOutOfRange {
                frame: frame_index,
                total: self.info.num_frames,
            })?;
            let mut err = ErrorBuf::new();
            let mut err_info = err.as_info();

            // SAFETY: `self.source` is valid and `n` is within `0..num_frames`.
            let frame_ptr = unsafe { FFMS_GetFrame(self.source.0.as_ptr(), n, &raw mut err_info) };
            if frame_ptr.is_null() {
                return Err(MediaError::Ffms(err.message()));
            }
            // SAFETY: `frame_ptr` is valid until the next `FFMS_GetFrame` or `FFMS_DestroyVideoSource`.
            let frame = unsafe { &*frame_ptr };
            let src_ptr = frame.Data[0];
            let linesize = usize::try_from(frame.Linesize[0].max(0)).unwrap_or(0);
            let width = self.info.width;
            let height = self.info.height;
            let row_bytes = (width as usize)
                .checked_mul(4)
                .ok_or(MediaError::InvalidMetadata)?;
            let height_usize = height as usize;
            if src_ptr.is_null() || height_usize == 0 || linesize < row_bytes {
                return Err(MediaError::InvalidMetadata);
            }

            let total_bytes = crate::checked_rgba_frame_bytes(width, height)?;
            let readable_bytes = (height_usize - 1)
                .checked_mul(linesize)
                .and_then(|n| n.checked_add(row_bytes))
                .ok_or(MediaError::InvalidMetadata)?;
            let max_slice = usize::try_from(isize::MAX).unwrap_or(usize::MAX);
            if readable_bytes > max_slice || total_bytes > max_slice {
                return Err(MediaError::InvalidMetadata);
            }

            // SAFETY: `src_ptr` is non-null and has at least `(height - 1) * linesize + row_bytes <= isize::MAX` readable bytes.
            let src_slice = unsafe { std::slice::from_raw_parts(src_ptr, readable_bytes) };
            super::copy_rgba_plane(src_slice, linesize, width, height, out_rgba)?;
            self.last_frame_props = ffms_frame_props_from_frame(frame, &self.stream_meta);

            let pts_ms = self
                .info
                .frame_pts_ms
                .get(frame_index)
                .copied()
                .unwrap_or(0);
            Ok(pts_ms)
        }
    }

    fn run_indexer(
        c_path: &CStr,
        cancel: &AtomicBool,
        on_progress: &mut dyn FnMut(i64, i64),
    ) -> Result<IndexGuard, MediaError> {
        let mut err = ErrorBuf::new();
        let mut err_info = err.as_info();

        // SAFETY: `c_path` and `err_info` are valid pointers for this call.
        let indexer = unsafe { FFMS_CreateIndexer(c_path.as_ptr(), &raw mut err_info) };
        if indexer.is_null() {
            return Err(MediaError::Ffms(err.message()));
        }

        let mut cb_state = CallbackState {
            cancel,
            on_progress,
        };

        // SAFETY: `indexer` is valid; `cb_state` stays live for the synchronous `FFMS_DoIndexing2` call.
        // Note: `FFMS_DoIndexing2` unconditionally deletes `indexer` before returning.
        let index_ptr = unsafe {
            FFMS_TrackTypeIndexSettings(indexer, FFMS_TYPE_AUDIO, 0, 0);
            FFMS_SetProgressCallback(
                indexer,
                Some(progress_trampoline),
                (&raw mut cb_state).cast::<c_void>(),
            );
            FFMS_DoIndexing2(indexer, FFMS_IEH_ABORT, &raw mut err_info)
        };

        if cancel.load(Ordering::Relaxed) {
            if let Some(non_null) = NonNull::new(index_ptr) {
                drop(IndexGuard(non_null));
            }
            return Err(MediaError::Cancelled);
        }

        NonNull::new(index_ptr)
            .map(IndexGuard)
            .ok_or_else(|| MediaError::Ffms(err.message()))
    }

    fn configure_rgba_output(
        source: NonNull<FFMS_VideoSource>,
    ) -> Result<
        (
            u32,
            u32,
            super::SourceVideoMetadata,
            crate::VideoStreamMetadata,
        ),
        MediaError,
    > {
        let mut err = ErrorBuf::new();
        let mut err_info = err.as_info();

        // SAFETY: `source` is valid.
        let props_ptr = unsafe { FFMS_GetVideoProperties(source.as_ptr()) };
        let props_nn = NonNull::new(props_ptr.cast_mut()).ok_or(MediaError::InvalidMetadata)?;
        // SAFETY: `props_nn` is non-null and owned by `source`.
        let props: &FFMS_VideoProperties = unsafe { props_nn.as_ref() };
        if props.NumFrames <= 0 {
            return Err(MediaError::InvalidMetadata);
        }

        // SAFETY: `source` is valid and `NumFrames > 0`.
        let probe_ptr = unsafe { FFMS_GetFrame(source.as_ptr(), 0, &raw mut err_info) };
        if probe_ptr.is_null() {
            return Err(MediaError::Ffms(err.message()));
        }
        // SAFETY: `probe_ptr` is non-null and valid until the next `FFMS_GetFrame` call.
        let probe = unsafe { &*probe_ptr };
        let width = u32::try_from(probe.EncodedWidth).map_err(|_| MediaError::InvalidMetadata)?;
        let height = u32::try_from(probe.EncodedHeight).map_err(|_| MediaError::InvalidMetadata)?;
        let stream_meta = ffms_stream_metadata_from_props(props, Some(probe));
        let tags = super::SourceVideoMetadata {
            verified_cfr: None,
            rotation_deg: stream_meta.rotation_deg,
            colorspace: stream_meta.colorspace,
            color_range: probe.ColorRange,
        };
        let _ = crate::checked_rgba_frame_bytes(width, height)?;

        // SAFETY: `c"rgba"` is a static NUL-terminated C string.
        let rgba_fmt = unsafe { FFMS_GetPixFmt(c"rgba".as_ptr()) };
        if rgba_fmt < 0 {
            return Err(MediaError::Ffms(
                "FFMS_GetPixFmt(\"rgba\") failed".to_owned(),
            ));
        }

        let target_formats = [rgba_fmt, -1];
        // SAFETY: `source` is valid and `target_formats` is `-1`-terminated.
        let fmt_res = unsafe {
            FFMS_SetOutputFormatV2(
                source.as_ptr(),
                target_formats.as_ptr(),
                probe.EncodedWidth,
                probe.EncodedHeight,
                FFMS_RESIZER_FAST_BILINEAR,
                &raw mut err_info,
            )
        };
        if fmt_res != 0 {
            return Err(MediaError::Ffms(err.message()));
        }

        Ok((width, height, tags, stream_meta))
    }

    fn extract_video_info(
        source: NonNull<FFMS_VideoSource>,
        width: u32,
        height: u32,
        mut tags: super::SourceVideoMetadata,
    ) -> Result<VideoInfo, MediaError> {
        // SAFETY: `source` is valid.
        let props_ptr = unsafe { FFMS_GetVideoProperties(source.as_ptr()) };
        let props_nn = NonNull::new(props_ptr.cast_mut()).ok_or(MediaError::InvalidMetadata)?;
        // SAFETY: `props_nn` is non-null and owned by `source`.
        let props = unsafe { props_nn.as_ref() };
        // SAFETY: `source` is valid.
        let track = unsafe { FFMS_GetTrackFromVideo(source.as_ptr()) };
        if track.is_null() {
            return Err(MediaError::InvalidMetadata);
        }
        // SAFETY: `track` is non-null and owned by `source`.
        let track_frames = unsafe { FFMS_GetNumFrames(track) };
        let num_frames = usize::try_from(track_frames.max(0)).unwrap_or(0);
        // SAFETY: `track` is valid.
        let tb_ptr = unsafe { FFMS_GetTimeBase(track) };
        let tb_nn = NonNull::new(tb_ptr.cast_mut()).ok_or(MediaError::InvalidMetadata)?;
        // SAFETY: `tb_nn` is non-null and owned by `track`.
        let tb = unsafe { *tb_nn.as_ref() };

        let raw_fps_num = i64::from(props.FPSNumerator);
        let raw_fps_den = i64::from(props.FPSDenominator);
        let mut grid = super::IndexedCfr::new(raw_fps_num, raw_fps_den, tb.Num, tb.Den);
        let mut keyframes = Vec::new();
        let mut frame_pts_ms = Vec::new();
        frame_pts_ms
            .try_reserve_exact(num_frames)
            .map_err(|_| MediaError::InvalidMetadata)?;
        for idx in 0..num_frames {
            let frame_c = c_int::try_from(idx).unwrap_or(c_int::MAX);
            // SAFETY: `track` is valid and `idx < num_frames`.
            let finfo_ptr = unsafe { FFMS_GetFrameInfo(track, frame_c) };
            if finfo_ptr.is_null() {
                grid.observe(idx, i64::MIN);
                frame_pts_ms.push(0);
            } else {
                // SAFETY: `finfo_ptr` is non-null and owned by `track`.
                let finfo = unsafe { *finfo_ptr };
                if finfo.KeyFrame != 0 {
                    keyframes.push(idx);
                }
                grid.observe(idx, finfo.PTS);
                let pts_ms = super::pts_to_ms_rounded(finfo.PTS, tb.Num, tb.Den);
                frame_pts_ms.push(pts_ms);
            }
        }

        tags.verified_cfr = grid.finish(num_frames);
        let (fps_num, fps_den) = super::normalize_fps_pair(raw_fps_num, raw_fps_den);
        super::sanitize_frame_pts_ms(&mut frame_pts_ms, fps_num, fps_den);
        let (fps, duration_ms) = super::compute_ffms_fps_and_duration(
            raw_fps_num,
            raw_fps_den,
            props.LastEndTime,
            frame_pts_ms.last().copied(),
        );

        Ok(VideoInfo {
            width,
            height,
            num_frames,
            fps_num,
            fps_den,
            fps,
            duration_ms,
            keyframes,
            frame_pts_ms,
            sar_num: u32::try_from(props.SARNum).unwrap_or(0),
            sar_den: u32::try_from(props.SARDen).unwrap_or(0),
            source: tags,
        })
    }
}

/// Converts an FFMS2 track PTS (with millisecond-scaled timebase `tb_num / tb_den`)
/// to the nearest millisecond, returning `0` for `AV_NOPTS_VALUE` (`i64::MIN`) or invalid timebases.
#[must_use]
pub(crate) fn pts_to_ms_rounded(pts: i64, tb_num: i64, tb_den: i64) -> i64 {
    if pts == i64::MIN || tb_den <= 0 {
        return 0;
    }
    let num = i128::from(pts) * i128::from(tb_num);
    let den = i128::from(tb_den);
    let half = den / 2;
    let rounded = if num >= 0 {
        (num + half) / den
    } else {
        (num - half) / den
    };
    i64::try_from(rounded).unwrap_or(0)
}

/// Safe FFMS2 video decoder producing tightly-packed RGBA8 frames.
pub struct FfmsVideo {
    inner: ffi::RawVideoSource,
}

impl FfmsVideo {
    /// Returns the runtime FFMS2 version integer.
    #[must_use]
    pub fn ffms_version() -> i32 {
        ffi::RawVideoSource::version()
    }

    /// Opens and indexes a video file, reporting `(current_bytes, total_bytes)` progress.
    pub fn open_with_progress(
        path: &Path,
        cancel: &AtomicBool,
        on_progress: impl FnMut(i64, i64),
    ) -> Result<Self, MediaError> {
        Self::open_track_with_progress(path, -1, cancel, on_progress)
    }

    /// Opens and indexes a specific video `track` (`>= 0` stream index, `-1` first video track,
    /// `< -1` nth video track), reporting `(current_bytes, total_bytes)` progress.
    pub fn open_track_with_progress(
        path: &Path,
        track: i32,
        cancel: &AtomicBool,
        on_progress: impl FnMut(i64, i64),
    ) -> Result<Self, MediaError> {
        let inner =
            ffi::RawVideoSource::open_track_with_progress(path, track, cancel, on_progress)?;
        Ok(Self { inner })
    }

    /// Returns static video metadata, timestamps, and keyframe indices.
    #[must_use]
    pub fn info(&self) -> &VideoInfo {
        self.inner.info()
    }

    /// Returns the absolute container stream index selected by `FFMS2`.
    #[must_use]
    pub const fn selected_track(&self) -> Option<i32> {
        self.inner.selected_track()
    }

    /// Returns stream-level colorimetry, HDR metadata, interlacing, and display rotation.
    #[must_use]
    pub const fn stream_metadata(&self) -> VideoStreamMetadata {
        self.inner.stream_metadata()
    }

    /// Returns metadata captured from the most recently decoded frame.
    #[must_use]
    pub const fn last_frame_props(&self) -> VideoFrameProps {
        self.inner.last_frame_props()
    }

    /// Decodes frame `frame_index` to tightly-packed RGBA8 (`width * height * 4`) in `out_rgba`.
    /// Returns the frame's presentation timestamp in milliseconds.
    pub fn decode_frame_into(
        &mut self,
        frame_index: usize,
        out_rgba: &mut Vec<u8>,
    ) -> Result<i64, MediaError> {
        self.inner.decode_frame_into(frame_index, out_rgba)
    }

    /// Finds the next keyframe strictly after `current`.
    #[must_use]
    pub fn next_keyframe(&self, current: usize) -> Option<usize> {
        self.inner.info().next_keyframe(current)
    }

    /// Finds the previous keyframe strictly before `current`.
    #[must_use]
    pub fn prev_keyframe(&self, current: usize) -> Option<usize> {
        self.inner.info().prev_keyframe(current)
    }
}

/// Copies a decoded RGBA8 plane (`src` with byte stride `linesize`) into a tightly packed
/// `width * height * 4` buffer `out_rgba`, reusing `out_rgba`'s existing allocation when sized.
#[inline]
pub fn copy_rgba_plane(
    src: &[u8],
    linesize: usize,
    width: u32,
    height: u32,
    out_rgba: &mut Vec<u8>,
) -> Result<(), MediaError> {
    let row_bytes = (width as usize)
        .checked_mul(4)
        .ok_or(MediaError::InvalidMetadata)?;
    let height_usize = height as usize;
    if row_bytes == 0 || height_usize == 0 || linesize < row_bytes {
        return Err(MediaError::InvalidMetadata);
    }
    let total_bytes = checked_rgba_frame_bytes(width, height)?;
    let required_src = (height_usize - 1)
        .checked_mul(linesize)
        .and_then(|n| n.checked_add(row_bytes))
        .ok_or(MediaError::InvalidMetadata)?;
    if src.len() < required_src {
        return Err(MediaError::InvalidMetadata);
    }

    ffi::copy_rgba_rows(
        src,
        linesize,
        row_bytes,
        height_usize,
        total_bytes,
        out_rgba,
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ffms_version_is_nonzero() {
        assert!(FfmsVideo::ffms_version() > 0);
    }

    #[test]
    fn ffms_fps_and_duration_reject_non_positive_fps_and_non_finite_end_time() {
        let (fps, dur) = compute_ffms_fps_and_duration(0, 1001, f64::INFINITY, Some(1000));
        assert!((fps - 23.976).abs() < 1e-6);
        assert!(dur.is_finite() && dur > 1000.0);

        let (fps_neg, dur_nan) = compute_ffms_fps_and_duration(-24000, 1001, f64::NAN, Some(500));
        assert!((fps_neg - 23.976).abs() < 1e-6);
        assert!(dur_nan.is_finite() && dur_nan > 500.0);

        let (fps_ok, dur_ok) = compute_ffms_fps_and_duration(24000, 1001, 10.5, Some(10_400));
        assert!((fps_ok - 24000.0 / 1001.0).abs() < 1e-6);
        assert!((dur_ok - 10_500.0).abs() < 1e-6);
    }

    #[test]
    fn w23_microdvd_only_raw_zero_origin_complete_cadence_is_verified() {
        fn rate(n: i64, d: i64, pts: &[i64]) -> Option<(u64, u64)> {
            let mut grid = IndexedCfr::new(n, d, 1, 1);
            for (i, &tick) in pts.iter().enumerate() {
                grid.observe(i, tick);
            }
            grid.finish(pts.len())
        }
        let rounded = [0, 42, 83, 125, 167];
        assert_eq!(rate(24000, 1001, &rounded), Some((24000, 1001)));
        assert_eq!(rate(0, 0, &rounded), None);
        assert_eq!(rate(25, 1, &[0, 40]), None);
        for pts in [
            [0, 0, 0, 0],
            [0, 40, 40, 120],
            [0, 40, i64::MIN, 120],
            [1000, 1040, 1080, 1120],
            [-40, 0, 40, 80],
            [0, 40, 80, 124],
        ] {
            assert_eq!(rate(25, 1, &pts), None, "{pts:?}");
        }
        // Rounded milliseconds cannot distinguish true 24 from 24000/1001
        // over a few frames; require agreement with the whole source index.
        let hour: Vec<_> = (0..86400).map(|i| (i * 1000 + 12) / 24).collect();
        assert_eq!(rate(24, 1, &hour), Some((24, 1)));
        assert_eq!(rate(24000, 1001, &hour), None);
        let mut dropped = hour;
        dropped[86_399] += 42;
        assert_eq!(rate(24, 1, &dropped), None);
    }

    #[test]
    fn keyframe_navigation_works() {
        let info = VideoInfo {
            width: 1920,
            height: 1080,
            num_frames: 200,
            fps_num: 24000,
            fps_den: 1001,
            fps: 23.976,
            duration_ms: 8341.0,
            keyframes: vec![0, 48, 96, 150],
            frame_pts_ms: vec![0; 200],
            sar_num: 0,
            sar_den: 0,
            source: crate::SourceVideoMetadata::default(),
        };

        assert!(info.is_keyframe(48));
        assert!(!info.is_keyframe(49));
        assert_eq!(info.next_keyframe(0), Some(48));
        assert_eq!(info.next_keyframe(47), Some(48));
        assert_eq!(info.next_keyframe(48), Some(96));
        assert_eq!(info.next_keyframe(150), None);
        assert_eq!(info.prev_keyframe(0), None);
        assert_eq!(info.prev_keyframe(48), Some(0));
        assert_eq!(info.prev_keyframe(49), Some(48));
        assert_eq!(info.prev_keyframe(199), Some(150));
    }

    #[test]
    fn pts_to_ms_rounds_at_24000_1001_and_handles_nopts() {
        // FFMS2 timebase for 24000/1001 fps: 1001/24 ms per frame tick.
        assert_eq!(pts_to_ms_rounded(0, 1001, 24), 0);
        // 41.7083... ms -> rounds to 42 ms (not truncated 41 ms).
        assert_eq!(pts_to_ms_rounded(1, 1001, 24), 42);
        // 83.4166... ms -> rounds to 83 ms.
        assert_eq!(pts_to_ms_rounded(2, 1001, 24), 83);
        // 125.125 ms -> rounds to 125 ms.
        assert_eq!(pts_to_ms_rounded(3, 1001, 24), 125);
        // 24 frames = exact 1001 ms.
        assert_eq!(pts_to_ms_rounded(24, 1001, 24), 1001);
        // 999.99 ms -> rounds to 1000 ms instead of missing a 0:00:01.00 subtitle.
        assert_eq!(pts_to_ms_rounded(99_999, 1, 100), 1000);
        // Negative timestamps round half away from zero.
        assert_eq!(pts_to_ms_rounded(-1, 1001, 24), -42);
        // AV_NOPTS_VALUE (i64::MIN) and invalid timebase return 0 safely.
        assert_eq!(pts_to_ms_rounded(i64::MIN, 1001, 24), 0);
        assert_eq!(pts_to_ms_rounded(10, 1001, 0), 0);
        assert_eq!(pts_to_ms_rounded(10, 1001, -24), 0);
    }

    #[test]
    fn copy_rgba_plane_handles_padded_unpadded_and_invalid_inputs() {
        let mut dst = Vec::new();
        // Padded 2x2 frame (stride 12, row_bytes 8, exact required_src = 20).
        let src: Vec<u8> = (0u8..20).collect();
        copy_rgba_plane(&src, 12, 2, 2, &mut dst).expect("padded copy");
        assert_eq!(
            dst,
            vec![0, 1, 2, 3, 4, 5, 6, 7, 12, 13, 14, 15, 16, 17, 18, 19]
        );
        // Unpadded 2x2 frame reusing existing allocation.
        let tight: Vec<u8> = (10u8..26).collect();
        copy_rgba_plane(&tight, 8, 2, 2, &mut dst).expect("tight copy");
        assert_eq!(dst, tight);
        // Invalid dimensions / short buffer rejected.
        assert!(matches!(
            copy_rgba_plane(&src, 12, 0, 2, &mut dst),
            Err(MediaError::InvalidMetadata)
        ));
        assert!(matches!(
            copy_rgba_plane(&src[..19], 12, 2, 2, &mut dst),
            Err(MediaError::InvalidMetadata)
        ));
    }

    #[test]
    fn optional_env_video_opens_and_decodes_frame_zero() {
        let Ok(path_str) = std::env::var("HLOUIS_TEST_VIDEO") else {
            return;
        };
        let cancel = AtomicBool::new(false);
        let mut saw_progress = false;
        let mut video = FfmsVideo::open_with_progress(Path::new(&path_str), &cancel, |cur, tot| {
            if tot > 0 && cur >= 0 {
                saw_progress = true;
            }
        })
        .expect("open HLOUIS_TEST_VIDEO");
        assert!(saw_progress);
        let info = video.info().clone();
        assert!(info.width > 0 && info.height > 0 && info.num_frames > 0);
        let mut rgba = Vec::new();
        let _pts = video
            .decode_frame_into(0, &mut rgba)
            .expect("decode frame 0");
        assert_eq!(
            rgba.len(),
            (info.width as usize) * (info.height as usize) * 4
        );
    }

    #[test]
    fn media_error_classifies_permanent_hardware_errors_and_unsupported_codecs() {
        let unsupported = MediaError::BestSource(
            "Codec msmpeg4v3 does not support device type d3d11va".to_owned(),
        );
        assert!(unsupported.is_permanent_hardware_error());
        assert!(unsupported.is_unsupported_hardware_codec());

        let first_frame_fail =
            MediaError::BestSource("could not decode the first D3D11VA preview frame".to_owned());
        assert!(first_frame_fail.is_permanent_hardware_error());
        assert!(!first_frame_fail.is_unsupported_hardware_codec());

        let create_fail =
            MediaError::BestSource("Failed to create a D3D11VA decoder context".to_owned());
        assert!(create_fail.is_permanent_hardware_error());
        assert!(!create_fail.is_unsupported_hardware_codec());

        let readback_fail = MediaError::BestSource("D3D11VA frame readback failed".to_owned());
        assert!(readback_fail.is_permanent_hardware_error());
        assert!(!readback_fail.is_unsupported_hardware_codec());

        let transient = MediaError::BestSource("D3D11VA transient frame seek mismatch".to_owned());
        assert!(!transient.is_permanent_hardware_error());
        assert!(!transient.is_unsupported_hardware_codec());
    }

    #[test]
    fn audio_track_desc_display_label_formats_cleanly_with_and_without_optional_fields() {
        let full = AudioTrackDesc {
            stream_index: 1,
            channels: 6,
            sample_rate: 48_000,
            is_default: true,
            codec: "opus".to_owned(),
            language: "jpn".to_owned(),
            title: "Japanese - Opus 5.1".to_owned(),
        };
        assert_eq!(
            full.display_label(1),
            "#1: Japanese - Opus 5.1 [jpn] (opus, 6ch, 48 kHz)"
        );

        let minimal = AudioTrackDesc {
            stream_index: 2,
            channels: 0,
            sample_rate: 0,
            is_default: false,
            codec: "aac".to_owned(),
            language: String::new(),
            title: String::new(),
        };
        assert_eq!(minimal.display_label(2), "#2 (aac)");

        let fractional_rate = AudioTrackDesc {
            stream_index: 3,
            channels: 2,
            sample_rate: 44_100,
            is_default: false,
            codec: String::new(),
            language: "eng".to_owned(),
            title: String::new(),
        };
        assert_eq!(fractional_rate.display_label(3), "#3 [eng] (2ch, 44.1 kHz)");
    }

    #[test]
    fn w14_p0_copy_rgba_plane_rejects_oversized_65535_frame_bytes_without_oom() {
        assert!(matches!(
            checked_rgba_frame_bytes(65_535, 65_535),
            Err(MediaError::InvalidMetadata)
        ));
        assert!(checked_rgba_frame_bytes(7680, 4320).is_ok());
        let mut out = Vec::new();
        let src = [0u8; 64];
        assert!(matches!(
            copy_rgba_plane(&src, 65_535 * 4, 65_535, 65_535, &mut out),
            Err(MediaError::InvalidMetadata)
        ));
        assert_eq!(out.capacity(), 0);
    }

    #[test]
    fn w14_p1_sanitize_frame_pts_ms_replaces_all_nopts_zeros_and_normalizes_zero_fps() {
        assert_eq!(normalize_fps_pair(0, 1001), (24_000, 1_001));
        assert_eq!(normalize_fps_pair(-24, 1), (24_000, 1_001));
        assert_eq!(normalize_fps_pair(60_000, 1_001), (60_000, 1_001));

        let mut pts_ms: Vec<i64> = [i64::MIN; 5]
            .into_iter()
            .map(|t| pts_to_ms_rounded(t, 1000, 1000))
            .collect();
        assert_eq!(pts_ms, vec![0, 0, 0, 0, 0]);
        let (num, den) = normalize_fps_pair(0, 0);
        assert!(sanitize_frame_pts_ms(&mut pts_ms, num, den));
        assert_eq!(pts_ms, vec![0, 42, 83, 125, 167]);
    }

    fn split_mp4_boxes(buf: &[u8]) -> Vec<([u8; 4], &[u8])> {
        let mut boxes = Vec::new();
        let mut pos = 0usize;
        while pos + 8 <= buf.len() {
            let raw_size = u32::from_be_bytes([buf[pos], buf[pos + 1], buf[pos + 2], buf[pos + 3]]);
            let size = if raw_size == 0 {
                buf.len() - pos
            } else {
                usize::try_from(raw_size).expect("box size")
            };
            assert!(size >= 8 && pos + size <= buf.len());
            let kind = [buf[pos + 4], buf[pos + 5], buf[pos + 6], buf[pos + 7]];
            boxes.push((kind, &buf[pos..pos + size]));
            pos += size;
        }
        boxes
    }

    fn move_udta_before_trak_in_mp4(bytes: &[u8]) -> Vec<u8> {
        let mut reordered = Vec::with_capacity(bytes.len());
        for (kind, box_bytes) in split_mp4_boxes(bytes) {
            if &kind == b"moov" {
                let children = split_mp4_boxes(&box_bytes[8..]);
                let mut body = Vec::with_capacity(box_bytes.len() - 8);
                for (ck, cb) in &children {
                    if ck == b"mvhd" || ck == b"udta" {
                        body.extend_from_slice(cb);
                    }
                }
                for (ck, cb) in &children {
                    if ck != b"mvhd" && ck != b"udta" {
                        body.extend_from_slice(cb);
                    }
                }
                let total = u32::try_from(body.len() + 8).expect("moov size");
                reordered.extend_from_slice(&total.to_be_bytes());
                reordered.extend_from_slice(b"moov");
                reordered.extend_from_slice(&body);
            } else {
                reordered.extend_from_slice(box_bytes);
            }
        }
        reordered
    }

    #[test]
    fn h13_07_raw_video_source_guards_i32_min_and_skips_attached_pics() {
        let ffmpeg = std::env::var_os("HLOUIS_FFMPEG")
            .map(std::path::PathBuf::from)
            .filter(|p| p.is_file())
            .or_else(|| {
                let native = std::env::var("HLOUIS_NATIVE_DIR").map_or_else(
                    |_| std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.native"),
                    std::path::PathBuf::from,
                );
                let exe = native.join("tools").join("ffmpeg.exe");
                exe.exists().then_some(exe)
            });
        let Some(ffmpeg) = ffmpeg else {
            return;
        };
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!(
            "hlouis-w17-raw-track-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let cover = dir.join("cover.png");
        let raw_mp4 = dir.join("attached_raw.mp4");
        let clip = dir.join("attached_first.mp4");
        let s1 = std::process::Command::new(&ffmpeg)
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=red:s=32x32:d=0.04",
                "-frames:v",
                "1",
            ])
            .arg(&cover)
            .status()
            .expect("generate cover");
        assert!(s1.success());
        let s2 = std::process::Command::new(&ffmpeg)
            .args(["-y", "-v", "error", "-i"])
            .arg(&cover)
            .args([
                "-f",
                "lavfi",
                "-i",
                "color=c=green:s=64x48:r=24:d=0.1",
                "-map",
                "0:v",
                "-map",
                "1:v",
                "-disposition:v:0",
                "attached_pic",
                "-c:v:0",
                "png",
                "-c:v:1",
                "mpeg4",
            ])
            .arg(&raw_mp4)
            .status()
            .expect("mux clip with attached_pic");
        assert!(s2.success());

        // MP4 muxers place `udta` (`covr` attached_pic) after `trak`; move `udta` ahead of `trak`
        // inside `moov` so stream 0 is truly `AV_DISPOSITION_ATTACHED_PIC` and stream 1 is 64x48.
        let bytes = std::fs::read(&raw_mp4).expect("read raw mp4");
        let reordered = move_udta_before_trak_in_mp4(&bytes);
        std::fs::write(&clip, &reordered).expect("write reordered mp4");
        let tracks = crate::list_video_tracks(&clip).expect("list tracks");
        assert_eq!(tracks.len(), 1, "expected attached_pic skipped: {tracks:?}");
        assert_eq!(tracks[0].stream_index, 1);

        let cancel = std::sync::atomic::AtomicBool::new(false);
        assert!(matches!(
            FfmsVideo::open_track_with_progress(&clip, i32::MIN, &cancel, |_, _| {}),
            Err(MediaError::InvalidMetadata)
        ));
        assert!(matches!(
            FfmsVideo::open_track_with_progress(&clip, 0, &cancel, |_, _| {}),
            Err(MediaError::InvalidMetadata)
        ));
        let v = FfmsVideo::open_track_with_progress(&clip, -1, &cancel, |_, _| {})
            .expect("open real video track skipping attached picture");
        assert_eq!((v.info().width, v.info().height), (64, 48));
        drop(v);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn find_media_test_ffmpeg() -> Option<std::path::PathBuf> {
        std::env::var_os("HLOUIS_FFMPEG")
            .map(std::path::PathBuf::from)
            .filter(|p| p.is_file())
            .or_else(|| {
                let native = std::env::var("HLOUIS_NATIVE_DIR").map_or_else(
                    |_| std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.native"),
                    std::path::PathBuf::from,
                );
                let exe = native.join("tools").join("ffmpeg.exe");
                exe.exists().then_some(exe)
            })
    }

    #[test]
    fn media_05_and_12_ffms2_selected_track_hdr_and_field_order() {
        let Some(ffmpeg) = find_media_test_ffmpeg() else {
            return;
        };
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir =
            std::env::temp_dir().join(format!("hlouis-media12-05-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");

        let clip_mkv = dir.join("multi_hdr_interlaced.mkv");
        let s_mkv = std::process::Command::new(&ffmpeg)
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=red:s=64x48:r=24:d=0.15",
                "-f",
                "lavfi",
                "-i",
                "color=c=blue:s=80x60:r=24:d=0.15",
                "-map",
                "0:v",
                "-map",
                "1:v",
                "-c:v:0",
                "ffv1",
                "-c:v:1",
                "ffv1",
                "-level:v:1",
                "3",
                "-vf:v:1",
                "setfield=tff,setparams=color_primaries=bt2020:color_trc=smpte2084:colorspace=bt2020nc:range=tv",
                "-flags:v:1",
                "+ilme+ildct",
                "-field_order:v:1",
                "tt",
                "-color_primaries:v:1",
                "bt2020",
                "-color_trc:v:1",
                "smpte2084",
                "-colorspace:v:1",
                "bt2020nc",
                "-color_range:v:1",
                "tv",
                "-disposition:v:0",
                "-default",
                "-disposition:v:1",
                "default",
            ])
            .arg(&clip_mkv)
            .status()
            .expect("mux multi-track mkv");
        assert!(s_mkv.success(), "ffmpeg failed generating multi-track mkv");

        let tracks = crate::list_video_tracks(&clip_mkv).expect("list mkv tracks");
        assert_eq!(tracks.len(), 2);
        let cancel = AtomicBool::new(false);
        let mut ffms = crate::open_video(
            crate::ProviderKind::Ffms2,
            &clip_mkv,
            &crate::BestSourceOptions {
                track: tracks[1].stream_index,
                cache: crate::IndexCache::Disabled,
                ..crate::BestSourceOptions::default()
            },
            &cancel,
            |_, _| {},
        )
        .expect("open explicit FFMS2 track");

        assert_eq!((ffms.info().width, ffms.info().height), (80, 60));
        assert_eq!(ffms.selected_track(), Some(tracks[1].stream_index));
        let stream_meta = ffms.stream_metadata();
        assert_eq!(stream_meta.colorspace, bestsource_sys::AVCOL_SPC_BT2020_NCL);
        assert_eq!(stream_meta.primaries, bestsource_sys::AVCOL_PRI_BT2020);
        assert_eq!(stream_meta.transfer, bestsource_sys::AVCOL_TRC_SMPTE2084);
        assert!(stream_meta.is_hdr());

        let mut rgba = Vec::new();
        let _ = ffms
            .decode_frame_into(0, &mut rgba)
            .expect("decode ffms2 frame 0");
        let frame_props = ffms.last_frame_props();
        assert!(frame_props.interlaced_frame);
        assert!(frame_props.top_field_first);
        assert_eq!(frame_props.primaries, bestsource_sys::AVCOL_PRI_BT2020);
        assert_eq!(frame_props.transfer, bestsource_sys::AVCOL_TRC_SMPTE2084);
        drop(ffms);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn media_12_ffms2_mp4_display_rotation() {
        let Some(ffmpeg) = find_media_test_ffmpeg() else {
            return;
        };
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir =
            std::env::temp_dir().join(format!("hlouis-media12-rot-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");

        let base_mp4 = dir.join("base.mp4");
        let rot_mp4 = dir.join("rot_90.mp4");
        let s_base = std::process::Command::new(&ffmpeg)
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=48x32:r=24:d=0.15",
                "-c:v",
                "mpeg4",
            ])
            .arg(&base_mp4)
            .status()
            .expect("encode base mp4");
        assert!(s_base.success());
        let s_rot = std::process::Command::new(&ffmpeg)
            .args(["-y", "-v", "error", "-display_rotation:v:0", "-90", "-i"])
            .arg(&base_mp4)
            .args(["-c", "copy"])
            .arg(&rot_mp4)
            .status()
            .expect("mux rotated mp4");
        assert!(s_rot.success());

        let cancel = AtomicBool::new(false);
        let mut rgba = Vec::new();
        let mut ffms_rot = crate::open_video(
            crate::ProviderKind::Ffms2,
            &rot_mp4,
            &crate::BestSourceOptions {
                cache: crate::IndexCache::Disabled,
                ..crate::BestSourceOptions::default()
            },
            &cancel,
            |_, _| {},
        )
        .expect("open rotated mp4 with FFMS2");
        assert_eq!(ffms_rot.stream_metadata().rotation_deg, 90);
        let _ = ffms_rot
            .decode_frame_into(0, &mut rgba)
            .expect("decode rotated frame");
        assert_eq!(ffms_rot.last_frame_props().rotation_deg, 90);
        assert_eq!(ffms_rot.selected_track(), Some(0));
        drop(ffms_rot);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn media_12_ffms_props_mapping_handles_rotation_field_order_and_hdr() {
        let mut vp = ffms2_sys::FFMS_VideoProperties {
            Rotation: -91,
            ColorSpace: bestsource_sys::AVCOL_SPC_BT709,
            TopFieldFirst: 1,
            ..Default::default()
        };
        let mut frame = ffms2_sys::FFMS_Frame {
            InterlacedFrame: 1,
            TopFieldFirst: 0,
            ColorSpace: bestsource_sys::AVCOL_SPC_BT2020_NCL,
            ColorPrimaries: bestsource_sys::AVCOL_PRI_BT2020,
            TransferCharateristics: bestsource_sys::AVCOL_TRC_SMPTE2084,
            HasContentLightLevel: 1,
            ContentLightLevelMax: 1000,
            ContentLightLevelAverage: 400,
            HasMasteringDisplayLuminance: 1,
            MasteringDisplayMaxLuminance: 4000.0,
            ..Default::default()
        };

        let meta = ffi::ffms_stream_metadata_from_props(&vp, Some(&frame));
        assert_eq!(meta.rotation_deg, 270);
        assert!(meta.interlaced_frame);
        assert!(!meta.top_field_first);
        assert_eq!(meta.colorspace, bestsource_sys::AVCOL_SPC_BT2020_NCL);
        assert_eq!(meta.primaries, bestsource_sys::AVCOL_PRI_BT2020);
        assert_eq!(meta.transfer, bestsource_sys::AVCOL_TRC_SMPTE2084);
        assert_eq!(meta.max_cll, 1000);
        assert_eq!(meta.max_fall, 400);
        assert!((meta.mastering_max_nits - 4000.0).abs() < 1e-3);
        assert!(meta.is_hdr());

        frame.TopFieldFirst = 1;
        let updated = ffi::ffms_frame_props_from_frame(&frame, &meta);
        assert!(updated.interlaced_frame);
        assert!(updated.top_field_first);
        assert_eq!(updated.rotation_deg, 270);

        vp.Rotation = 90;
        let stream_only = ffi::ffms_stream_metadata_from_props(&vp, None);
        assert_eq!(stream_only.rotation_deg, 90);
        assert!(stream_only.top_field_first);
    }
}
