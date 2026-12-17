//! Raw `BestSource` handles (through `bestsource-sys`). Every `unsafe` block of the
//! `BestSource` provider lives here; `crate::bestsource` is the safe layer on top.

use crate::MediaError;
use bestsource_sys as sys;
use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int, c_void};
use std::path::Path;
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

const ERR_LEN: usize = 1024;

fn err_string(buf: &[c_char; ERR_LEN]) -> String {
    // SAFETY: the buffer is zero-initialised and the shim always NUL-terminates what it writes
    // (snprintf), so a NUL lies within `ERR_LEN` bytes.
    let s = unsafe { CStr::from_ptr(buf.as_ptr()) };
    s.to_string_lossy().into_owned()
}

fn map_rc(rc: c_int, buf: &[c_char; ERR_LEN]) -> Result<(), MediaError> {
    match rc {
        sys::BS_OK => Ok(()),
        sys::BS_CANCELLED => Err(MediaError::Cancelled),
        _ => Err(MediaError::BestSource(err_string(buf))),
    }
}

fn c_path(path: &Path) -> Result<CString, MediaError> {
    let s = path.to_str().ok_or(MediaError::InvalidPath)?;
    Ok(CString::new(s)?)
}

struct ProgressState<'a> {
    cancel: &'a AtomicBool,
    on_progress: &'a mut dyn FnMut(i64, i64),
}

// SAFETY: called synchronously by `bs_video_open` / `bs_audio_open` on the calling thread while
// the `ProgressState` passed as `user` is alive on that thread's stack.
unsafe extern "C" fn progress_trampoline(
    user: *mut c_void,
    _track: c_int,
    current: i64,
    total: i64,
) -> c_int {
    if user.is_null() {
        return 0;
    }
    // SAFETY: `user` is the `&mut ProgressState` handed to the open call, see above.
    let state = unsafe { &mut *user.cast::<ProgressState<'_>>() };
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        (state.on_progress)(current, total);
    }))
    .is_err();
    c_int::from(panicked || state.cancel.load(Ordering::Relaxed))
}

pub(crate) type SceneFrameCallback<'a> = &'a mut dyn FnMut(u32, &[u8], usize, usize) -> bool;

struct SceneCallbackState<'a> {
    on_frame: SceneFrameCallback<'a>,
}

// SAFETY: called synchronously by `bs_video_open_with_partial_and_scene` on the calling thread
// while `SceneCallbackState` lives on that thread's stack.
unsafe extern "C" fn scene_frame_trampoline(
    user: *mut c_void,
    frame_index: u32,
    y_downscaled: *const u8,
    width: c_int,
    height: c_int,
) -> c_int {
    if user.is_null() || y_downscaled.is_null() || width <= 0 || height <= 0 {
        return 1;
    }
    let Ok(w) = usize::try_from(width) else {
        return 1;
    };
    let Ok(h) = usize::try_from(height) else {
        return 1;
    };
    let Some(len) = w.checked_mul(h) else {
        return 1;
    };
    // SAFETY: `user` points to the stack-pinned `SceneCallbackState` during the synchronous open.
    let state = unsafe { &mut *user.cast::<SceneCallbackState<'_>>() };
    // SAFETY: The shim passes a tightly packed `w * h` downscaled luma buffer valid for this call.
    let plane = unsafe { std::slice::from_raw_parts(y_downscaled, len) };
    let keep_going = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        (state.on_frame)(frame_index, plane, w, h)
    }))
    .unwrap_or(false);
    c_int::from(!keep_going)
}

// SAFETY: `user` is the `Arc<AtomicBool>` pointer owned by the handle that registered this
// callback; the handle unregisters it before dropping the `Arc` (see `Drop` impls).
unsafe extern "C" fn cancel_trampoline(user: *mut c_void) -> c_int {
    if user.is_null() {
        return 0;
    }
    // SAFETY: see above; the pointee outlives every call.
    let flag = unsafe { &*user.cast::<AtomicBool>() };
    c_int::from(flag.load(Ordering::Relaxed))
}

/// Shared open arguments for video and audio.
pub(crate) struct OpenArgs<'a> {
    pub path: &'a Path,
    pub track: i32,
    pub threads: i32,
    pub cache_mode: i32,
    pub cache_path: Option<&'a Path>,
}

pub(crate) struct Packet {
    pub pts: i64,
    // Preserve demux order and seek diagnostics separately from presentation order.
    pub dts: i64,
    pub position: i64,
    pub key: bool,
}

pub(crate) struct PacketScan {
    pub packets: Vec<Packet>,
    pub time_base: (i32, i32),
    pub duration_ns: i64,
    pub trusted: bool,
}

/// Upper bound on scanned packets buffered during `bs_scan_packets` to prevent unbounded OOM
/// on malformed/flooded containers (~640 MiB at 32 bytes/Packet).
pub(crate) const MAX_SCANNED_PACKETS: usize = 20_000_000;

struct ScanState<'a> {
    cancel: &'a AtomicBool,
    packets: Vec<Packet>,
    packet_limit_hit: bool,
}

#[inline]
fn push_scanned_packet(packets: &mut Vec<Packet>, limit: usize, packet: Packet) -> bool {
    if packets.len() >= limit {
        return false;
    }
    if packets.capacity() == packets.len() && packets.try_reserve(1).is_err() {
        return false;
    }
    packets.push(packet);
    true
}

unsafe extern "C" fn on_packet(
    user: *mut c_void,
    pts: i64,
    dts: i64,
    position: i64,
    key: c_int,
) -> c_int {
    if user.is_null() {
        return 1;
    }
    // SAFETY: user points to the live ScanState on the synchronous caller's stack.
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // SAFETY: `user` is non-null and uniquely borrowed on the calling thread for this callback.
        let state = unsafe { &mut *user.cast::<ScanState<'_>>() };
        if state.cancel.load(Ordering::Relaxed) {
            return 1;
        }
        if key >= 0
            && !push_scanned_packet(
                &mut state.packets,
                MAX_SCANNED_PACKETS,
                Packet {
                    pts,
                    dts,
                    position,
                    key: key != 0,
                },
            )
        {
            state.packet_limit_hit = true;
            return 1;
        }
        0
    }));
    res.unwrap_or(1)
}

pub(crate) fn scan_packets(
    path: &Path,
    track: i32,
    cancel: &AtomicBool,
) -> Result<PacketScan, MediaError> {
    let path = c_path(path)?;
    let mut state = ScanState {
        cancel,
        packets: Vec::new(),
        packet_limit_hit: false,
    };
    let (mut num, mut den, mut duration_ns, mut trusted) = (0, 0, 0, 0);
    let mut err = [0; ERR_LEN];
    // SAFETY: all output pointers and callback state are live for the synchronous call.
    let rc = unsafe {
        sys::bs_scan_packets(
            path.as_ptr(),
            track,
            on_packet,
            (&raw mut state).cast(),
            &raw mut num,
            &raw mut den,
            &raw mut duration_ns,
            &raw mut trusted,
            err.as_mut_ptr(),
            err.len(),
        )
    };
    if state.packet_limit_hit {
        return Err(MediaError::BestSource(format!(
            "packet scan exceeded {MAX_SCANNED_PACKETS} packet limit"
        )));
    }
    map_rc(rc, &err)?;
    Ok(PacketScan {
        packets: state.packets,
        time_base: (num, den),
        duration_ns,
        trusted: trusted != 0,
    })
}

fn fixed_cstr(buf: &[c_char]) -> String {
    // SAFETY: `c_char` and `u8` have identical layout and alignment (`1` byte).
    let bytes: &[u8] = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), buf.len()) };
    let len = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..len]).into_owned()
}

/// Container-level audio stream metadata discovered without reading media packets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioTrackDesc {
    pub stream_index: i32,
    pub channels: u32,
    pub sample_rate: u32,
    pub is_default: bool,
    pub codec: String,
    pub language: String,
    pub title: String,
}

impl AudioTrackDesc {
    /// Human-readable track label for the Audio Track selection menu.
    #[must_use]
    pub fn display_label(&self, ordinal_1based: usize) -> String {
        use std::fmt::Write;

        let mut out = format!("#{ordinal_1based}");
        let title = self.title.trim();
        if !title.is_empty() {
            let _ = write!(out, ": {title}");
        }
        let lang = self.language.trim();
        if !lang.is_empty() {
            let _ = write!(out, " [{lang}]");
        }
        let mut has_detail = false;
        let codec = self.codec.trim();
        if !codec.is_empty() {
            out.push_str(" (");
            out.push_str(codec);
            has_detail = true;
        }
        if self.channels > 0 {
            out.push_str(if has_detail { ", " } else { " (" });
            let _ = write!(out, "{}ch", self.channels);
            has_detail = true;
        }
        if self.sample_rate > 0 {
            out.push_str(if has_detail { ", " } else { " (" });
            if self.sample_rate.is_multiple_of(1_000) {
                let _ = write!(out, "{} kHz", self.sample_rate / 1_000);
            } else {
                let _ = write!(out, "{:.1} kHz", f64::from(self.sample_rate) / 1_000.0);
            }
            has_detail = true;
        }
        if has_detail {
            out.push(')');
        }
        out
    }
}

/// Lists every audio track in `path` from container metadata in stream order.
pub fn list_audio_tracks(path: &Path) -> Result<Vec<AudioTrackDesc>, MediaError> {
    let path = c_path(path)?;
    let mut raw = vec![sys::bs_audio_track_info::default(); 32];
    let mut err = [0; ERR_LEN];
    // SAFETY: `path` is NUL-terminated and `raw` holds `raw.len()` initialized entries.
    let mut total = unsafe {
        sys::bs_audio_track_list(
            path.as_ptr(),
            raw.as_mut_ptr(),
            c_int::try_from(raw.len()).unwrap_or(c_int::MAX),
            err.as_mut_ptr(),
            err.len(),
        )
    };
    if total < 0 {
        return Err(MediaError::BestSource(err_string(&err)));
    }
    let count = usize::try_from(total).unwrap_or(0);
    if count > raw.len() {
        raw.resize(count, sys::bs_audio_track_info::default());
        err = [0; ERR_LEN];
        // SAFETY: resized buffer holds `count` entries for the full track list.
        total = unsafe {
            sys::bs_audio_track_list(
                path.as_ptr(),
                raw.as_mut_ptr(),
                c_int::try_from(raw.len()).unwrap_or(c_int::MAX),
                err.as_mut_ptr(),
                err.len(),
            )
        };
        if total < 0 {
            return Err(MediaError::BestSource(err_string(&err)));
        }
    }
    let filled = usize::try_from(total).unwrap_or(0).min(raw.len());
    Ok(raw[..filled]
        .iter()
        .map(|entry| AudioTrackDesc {
            stream_index: entry.stream_index,
            channels: u32::try_from(entry.channels).unwrap_or(0),
            sample_rate: u32::try_from(entry.sample_rate).unwrap_or(0),
            is_default: entry.is_default != 0,
            codec: fixed_cstr(&entry.codec),
            language: fixed_cstr(&entry.language),
            title: fixed_cstr(&entry.title),
        })
        .collect())
}

/// Container-level video stream metadata discovered without reading media packets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoTrackEntry {
    pub stream_index: i32,
    pub width: u32,
    pub height: u32,
    pub is_default: bool,
    pub is_forced: bool,
    /// Clockwise display rotation normalized to `{0, 90, 180, 270}` degrees.
    pub rotation_deg: i32,
    pub codec: String,
    pub language: String,
    pub title: String,
}

/// Alias kept for symmetry with [`AudioTrackDesc`].
pub type VideoTrackDesc = VideoTrackEntry;

impl VideoTrackEntry {
    /// Human-readable track label for the Video Track selection menu.
    #[must_use]
    pub fn display_label(&self, ordinal_1based: usize) -> String {
        use std::fmt::Write;

        let mut out = format!("#{ordinal_1based}");
        let title = self.title.trim();
        if !title.is_empty() {
            let _ = write!(out, ": {title}");
        }
        let lang = self.language.trim();
        if !lang.is_empty() {
            let _ = write!(out, " [{lang}]");
        }
        let mut has_detail = false;
        let codec = self.codec.trim();
        if !codec.is_empty() {
            out.push_str(" (");
            out.push_str(codec);
            has_detail = true;
        }
        if self.width > 0 && self.height > 0 {
            out.push_str(if has_detail { ", " } else { " (" });
            let _ = write!(out, "{}x{}", self.width, self.height);
            has_detail = true;
        }
        if self.rotation_deg != 0 {
            out.push_str(if has_detail { ", " } else { " (" });
            let _ = write!(out, "{}deg", self.rotation_deg);
            has_detail = true;
        }
        if has_detail {
            out.push(')');
        }
        out
    }
}

/// Lists non-attached-picture video tracks in `path` from container metadata in stream order.
pub fn list_video_tracks(path: &Path) -> Result<Vec<VideoTrackEntry>, MediaError> {
    let path = c_path(path)?;
    let mut raw = vec![sys::bs_video_track_info::default(); 32];
    let mut err = [0; ERR_LEN];
    // SAFETY: `path` is NUL-terminated and `raw` holds `raw.len()` initialized entries.
    let mut total = unsafe {
        sys::bs_video_track_list(
            path.as_ptr(),
            raw.as_mut_ptr(),
            c_int::try_from(raw.len()).unwrap_or(c_int::MAX),
            err.as_mut_ptr(),
            err.len(),
        )
    };
    if total < 0 {
        return Err(MediaError::BestSource(err_string(&err)));
    }
    let count = usize::try_from(total).unwrap_or(0);
    if count > raw.len() {
        raw.resize(count, sys::bs_video_track_info::default());
        err = [0; ERR_LEN];
        // SAFETY: resized buffer holds `count` entries for the full track list.
        total = unsafe {
            sys::bs_video_track_list(
                path.as_ptr(),
                raw.as_mut_ptr(),
                c_int::try_from(raw.len()).unwrap_or(c_int::MAX),
                err.as_mut_ptr(),
                err.len(),
            )
        };
        if total < 0 {
            return Err(MediaError::BestSource(err_string(&err)));
        }
    }
    let filled = usize::try_from(total).unwrap_or(0).min(raw.len());
    Ok(raw[..filled]
        .iter()
        .map(|entry| VideoTrackEntry {
            stream_index: entry.stream_index,
            width: u32::try_from(entry.width).unwrap_or(0),
            height: u32::try_from(entry.height).unwrap_or(0),
            is_default: entry.is_default != 0,
            is_forced: entry.is_forced != 0,
            rotation_deg: entry.rotation_deg,
            codec: fixed_cstr(&entry.codec),
            language: fixed_cstr(&entry.language),
            title: fixed_cstr(&entry.title),
        })
        .collect())
}

/// Sequential decoder for progressively filling the PCM cache.
pub struct StreamingAudio {
    handle: NonNull<sys::bs_stream_audio>,
    info: crate::AudioInfo,
}

impl StreamingAudio {
    pub fn open(path: &Path) -> Result<Self, MediaError> {
        Self::open_track(path, -1)
    }

    pub fn open_track(path: &Path, track: i32) -> Result<Self, MediaError> {
        let path = c_path(path)?;
        let mut handle = std::ptr::null_mut();
        let mut p = sys::bs_audio_props::default();
        let mut err = [0; ERR_LEN];
        // SAFETY: the input string and output buffers live through the call.
        let rc = unsafe {
            sys::bs_stream_audio_open_track(
                path.as_ptr(),
                track,
                &raw mut handle,
                &raw mut p,
                err.as_mut_ptr(),
                err.len(),
            )
        };
        map_rc(rc, &err)?;
        let handle = NonNull::new(handle).ok_or(MediaError::InvalidMetadata)?;
        let mut audio = Self {
            handle,
            info: crate::AudioInfo {
                track: p.track,
                sample_rate: 0,
                channels: 0,
                bits_per_sample: 0,
                bytes_per_sample: 0,
                is_float: p.is_float != 0,
                num_samples: 0,
                start_time_s: p.start_time,
                channel_layout: p.channel_layout,
                downmix_info: crate::AudioDownmixInfo::from_ffmpeg_props(
                    p.has_downmix_info != 0,
                    p.center_mix_level,
                    p.surround_mix_level,
                    p.lfe_mix_level,
                ),
            },
        };
        audio.info.sample_rate =
            u32::try_from(p.sample_rate).map_err(|_| MediaError::InvalidMetadata)?;
        audio.info.channels = u32::try_from(p.channels).map_err(|_| MediaError::InvalidMetadata)?;
        audio.info.bits_per_sample =
            u32::try_from(p.bits_per_sample).map_err(|_| MediaError::InvalidMetadata)?;
        audio.info.bytes_per_sample =
            u32::try_from(p.bytes_per_sample).map_err(|_| MediaError::InvalidMetadata)?;
        audio.info.num_samples =
            u64::try_from(p.num_samples).map_err(|_| MediaError::InvalidMetadata)?;
        if audio.info.sample_rate == 0
            || audio.info.channels == 0
            || audio.info.bytes_per_sample == 0
        {
            return Err(MediaError::InvalidMetadata);
        }
        Ok(audio)
    }

    #[must_use]
    pub fn info(&self) -> &crate::AudioInfo {
        &self.info
    }

    /// Seeks to a sample on the container timeline and primes the decoder before that sample.
    pub fn seek(&mut self, frame: u64) -> Result<(), MediaError> {
        let frame = i64::try_from(frame).map_err(|_| MediaError::InvalidMetadata)?;
        let mut err = [0; ERR_LEN];
        // SAFETY: the decoder is exclusively owned and the error buffer is writable.
        let rc = unsafe {
            sys::bs_stream_audio_seek(self.handle.as_ptr(), frame, err.as_mut_ptr(), err.len())
        };
        map_rc(rc, &err)
    }

    pub fn read(&mut self, frames: usize, out: &mut Vec<u8>) -> Result<usize, MediaError> {
        let stride = self.info.frame_bytes();
        out.resize(
            frames
                .checked_mul(stride)
                .ok_or(MediaError::InvalidMetadata)?,
            0,
        );
        let mut count = 0;
        let mut err = [0; ERR_LEN];
        // SAFETY: handle is owned, and out has capacity for frames interleaved samples.
        let rc = unsafe {
            sys::bs_stream_audio_read(
                self.handle.as_ptr(),
                out.as_mut_ptr(),
                frames,
                &raw mut count,
                err.as_mut_ptr(),
                err.len(),
            )
        };
        map_rc(rc, &err)?;
        if count > frames {
            return Err(MediaError::InvalidMetadata);
        }
        out.truncate(count.saturating_mul(stride));
        Ok(count)
    }
}

impl Drop for StreamingAudio {
    fn drop(&mut self) {
        // SAFETY: the successful open gave us sole ownership of this handle.
        unsafe { sys::bs_stream_audio_close(self.handle.as_ptr()) };
    }
}

pub(crate) fn verify_video_meta(
    path: &Path,
    track: i32,
) -> Result<(u32, u32, crate::verify_scheduler::VideoCodecClass), MediaError> {
    let path = c_path(path)?;
    let (mut width, mut height, mut codec) = (0, 0, std::ptr::null());
    let mut err = [0; ERR_LEN];
    // SAFETY: all pointer arguments refer to live inputs and output buffers.
    let rc = unsafe {
        sys::bs_verify_video_meta(
            path.as_ptr(),
            track,
            &raw mut width,
            &raw mut height,
            &raw mut codec,
            err.as_mut_ptr(),
            err.len(),
        )
    };
    map_rc(rc, &err)?;
    if codec.is_null() {
        return Err(MediaError::InvalidMetadata);
    }
    // SAFETY: a successful probe returns a non-null static NUL-terminated FFmpeg codec name.
    let codec = unsafe { std::ffi::CStr::from_ptr(codec) }.to_string_lossy();
    Ok((
        width.max(0).cast_unsigned(),
        height.max(0).cast_unsigned(),
        crate::verify_scheduler::VideoCodecClass::from_codec_name(&codec),
    ))
}

struct RawPartialIndex(NonNull<sys::bs_partial_index>);

// SAFETY: the C++ `bs_partial_index` guards all mutable state (`Pts` and `Keyframes`) with an
// internal `std::mutex`, so sharing and querying across threads is data-race free.
unsafe impl Send for RawPartialIndex {}
// SAFETY: same internal mutex protection for shared `&` queries.
unsafe impl Sync for RawPartialIndex {}

impl Drop for RawPartialIndex {
    fn drop(&mut self) {
        // SAFETY: `self.0` was allocated by `bs_partial_index_create` and is uniquely owned by the
        // `Arc<RawPartialIndex>`.
        unsafe { sys::bs_partial_index_free(self.0.as_ptr()) };
    }
}

/// Thread-safe handle to a progressively populated video frame index.
#[derive(Clone)]
pub struct PartialIndex(Arc<RawPartialIndex>);

impl PartialIndex {
    /// Creates an empty shared partial index.
    pub fn new() -> Result<Self, MediaError> {
        // SAFETY: no preconditions.
        let ptr = unsafe { sys::bs_partial_index_create() };
        let nn = NonNull::new(ptr)
            .ok_or_else(|| MediaError::BestSource("failed to allocate partial index".to_owned()))?;
        Ok(Self(Arc::new(RawPartialIndex(nn))))
    }

    pub(crate) fn read_batch(&self, start: usize, batch: &mut Vec<(i64, bool)>) {
        let mut pts = [0; 512];
        let mut keys = [0; 512];
        // SAFETY: both output arrays are writable for the supplied capacity.
        let count = unsafe {
            sys::bs_partial_index_read(
                self.as_ptr(),
                start,
                pts.as_mut_ptr(),
                keys.as_mut_ptr(),
                pts.len(),
            )
        };
        batch.clear();
        batch.extend((0..count).map(|i| (pts[i], keys[i] != 0)));
    }

    pub(crate) fn append(&self, start: usize, pts: &[i64], keys: &[i64]) -> Result<(), MediaError> {
        // SAFETY: both slices are live through the call, and the shim holds its index mutex.
        let rc = unsafe {
            sys::bs_partial_index_append(
                self.as_ptr(),
                start,
                pts.as_ptr(),
                pts.len(),
                keys.as_ptr(),
                keys.len(),
            )
        };
        if rc == sys::BS_OK {
            Ok(())
        } else {
            Err(MediaError::BestSource(
                "cannot extend the verified frame prefix".to_owned(),
            ))
        }
    }

    pub(crate) fn replace(&self, pts: &[i64], keys: &[i64]) -> Result<(), MediaError> {
        // SAFETY: the slices remain live for the call and the shim replaces its table under a mutex.
        let rc = unsafe {
            sys::bs_partial_index_replace(
                self.as_ptr(),
                pts.as_ptr(),
                pts.len(),
                keys.as_ptr(),
                keys.len(),
            )
        };
        if rc == sys::BS_OK {
            Ok(())
        } else {
            Err(MediaError::BestSource(
                "cannot allocate the packet time map".to_owned(),
            ))
        }
    }

    /// Number of frames indexed so far.
    #[must_use]
    pub fn len(&self) -> usize {
        // SAFETY: `self.0` is valid for the lifetime of `Arc`.
        let n = unsafe { sys::bs_partial_index_len(self.0.0.as_ptr()) };
        usize::try_from(n.max(0)).unwrap_or(0)
    }

    /// Whether no frames have been indexed yet.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Whether frame `frame_index` is already covered by the partial index with a valid PTS.
    #[must_use]
    pub fn is_exact_at(&self, frame_index: usize) -> bool {
        let Ok(n) = i64::try_from(frame_index) else {
            return false;
        };
        // SAFETY: `self.0` is valid.
        unsafe { sys::bs_partial_index_is_exact_at(self.0.0.as_ptr(), n) != 0 }
    }

    /// Next indexed keyframe strictly after `current`, if discovered so far.
    #[must_use]
    pub fn next_keyframe(&self, current: usize) -> Option<usize> {
        let cur = i64::try_from(current).ok()?;
        // SAFETY: `self.0` is valid.
        let kf = unsafe { sys::bs_partial_index_next_keyframe(self.0.0.as_ptr(), cur) };
        usize::try_from(kf).ok()
    }

    /// Previous indexed keyframe strictly before `current`, if discovered so far.
    #[must_use]
    pub fn prev_keyframe(&self, current: usize) -> Option<usize> {
        let cur = i64::try_from(current).ok()?;
        // SAFETY: `self.0` is valid.
        let kf = unsafe { sys::bs_partial_index_prev_keyframe(self.0.0.as_ptr(), cur) };
        usize::try_from(kf).ok()
    }

    pub(crate) fn as_ptr(&self) -> *mut sys::bs_partial_index {
        self.0.0.as_ptr()
    }
}

pub(crate) struct RawBsVideo {
    handle: NonNull<sys::bs_video>,
    cancel: Option<Arc<AtomicBool>>,
}

// SAFETY: the BestSource video object is only touched through `&mut self` (or `&self` for
// read-only property queries) by whichever single thread currently owns this handle; BestSource
// keeps no thread-affine state.
unsafe impl Send for RawBsVideo {}

impl Drop for RawBsVideo {
    fn drop(&mut self) {
        // SAFETY: `handle` was returned by `bs_video_open` and is uniquely owned; unregistering
        // the cancel callback first means no pointer to `self.cancel` survives it.
        unsafe {
            sys::bs_video_set_cancel(self.handle.as_ptr(), None, std::ptr::null_mut());
            sys::bs_video_close(self.handle.as_ptr());
        }
    }
}

pub(crate) struct RetainedFrameGuard(NonNull<sys::bs_retained_display_frame>);

// SAFETY: `bs_retained_display_frame` owns an `AVFrame` whose `AVBufferRef` reference counting is
// atomic across threads in FFmpeg and whose decoded plane bytes are immutable until drop.
unsafe impl Send for RetainedFrameGuard {}
// SAFETY: Shared references never mutate the underlying `AVFrame`; dropping only decrements atomic
// `AVBufferRef` refcounts and returns pooled CPU staging buffers cleanly.
unsafe impl Sync for RetainedFrameGuard {}

impl Drop for RetainedFrameGuard {
    fn drop(&mut self) {
        // SAFETY: `self.0` came from `bs_*_get_frame_d3d11_retained` and is uniquely owned by this guard.
        unsafe { sys::bs_retained_display_frame_free(self.0.as_ptr()) };
    }
}

#[derive(Clone)]
enum OwnedPlaneBacking {
    Retained {
        _guard: Arc<RetainedFrameGuard>,
        data: NonNull<u8>,
        byte_len: usize,
    },
    Packed(Arc<Vec<u8>>),
}

// SAFETY: `Retained` points into immutable decoded `AVFrame` memory kept alive by `Arc<RetainedFrameGuard>`;
// `Packed` wraps immutable `Arc<Vec<u8>>`.
unsafe impl Send for OwnedPlaneBacking {}
// SAFETY: Both variants are shared read-only plane buffers with `Send`/`Sync` atomic ownership.
unsafe impl Sync for OwnedPlaneBacking {}

/// An owned D3D11VA readback plane holding either a zero-copy reference-counted pooled `AVFrame`
/// plane or a packed fallback byte buffer.
#[derive(Clone)]
pub struct OwnedPlane {
    backing: OwnedPlaneBacking,
    stride: usize,
    row_bytes: usize,
    rows: usize,
}

impl OwnedPlane {
    /// Creates an [`OwnedPlane`] backed by an already tightly packed `Vec<u8>`.
    pub fn from_packed_vec(
        bytes: Vec<u8>,
        row_bytes: usize,
        rows: usize,
    ) -> Result<Self, MediaError> {
        let required = row_bytes
            .checked_mul(rows)
            .filter(|&n| n > 0 && n <= crate::MAX_FRAME_BYTES)
            .ok_or(MediaError::InvalidMetadata)?;
        if bytes.len() < required {
            return Err(MediaError::InvalidMetadata);
        }
        Ok(Self {
            backing: OwnedPlaneBacking::Packed(Arc::new(bytes)),
            stride: row_bytes,
            row_bytes,
            rows,
        })
    }

    #[must_use]
    pub const fn stride(&self) -> usize {
        self.stride
    }

    #[must_use]
    pub const fn row_bytes(&self) -> usize {
        self.row_bytes
    }

    #[must_use]
    pub const fn rows(&self) -> usize {
        self.rows
    }

    #[must_use]
    pub const fn is_packed(&self) -> bool {
        self.stride == self.row_bytes
    }

    /// Total backing memory footprint in bytes (used for frame cache memory accounting).
    #[must_use]
    pub fn byte_len(&self) -> usize {
        match &self.backing {
            OwnedPlaneBacking::Retained { byte_len, .. } => *byte_len,
            OwnedPlaneBacking::Packed(v) => v.len(),
        }
    }

    /// Returns the raw plane slice (`rows * stride` minus trailing padding, i.e. at least
    /// `(rows - 1) * stride + row_bytes` bytes) without copying.
    #[must_use]
    pub fn raw_slice(&self) -> &[u8] {
        match &self.backing {
            OwnedPlaneBacking::Retained { data, byte_len, .. } => {
                // SAFETY: `RetainedFrameGuard` validated `byte_len <= isize::MAX` and keeps the
                // underlying immutable `AVBufferRef` allocation alive for `&self`.
                unsafe { std::slice::from_raw_parts(data.as_ptr(), *byte_len) }
            }
            OwnedPlaneBacking::Packed(v) => v.as_slice(),
        }
    }

    /// Borrows a tightly packed byte slice directly when `stride == row_bytes`, avoiding any copy.
    #[must_use]
    pub fn packed_slice(&self) -> Option<&[u8]> {
        if self.stride != self.row_bytes {
            return None;
        }
        let needed = self.rows.checked_mul(self.row_bytes)?;
        self.raw_slice().get(..needed)
    }

    /// Borrows this plane directly when tightly packed, otherwise packs rows into `scratch`.
    #[must_use]
    pub fn packed_cow<'a>(&'a self, scratch: &'a mut Vec<u8>) -> &'a [u8] {
        if let Some(direct) = self.packed_slice() {
            return direct;
        }
        scratch.clear();
        self.copy_packed_to(scratch);
        scratch.as_slice()
    }

    /// Borrows this plane as a non-owning [`DisplayPlane`] for rendering.
    #[must_use]
    pub fn as_display_plane(&self) -> DisplayPlane<'_> {
        let data = match &self.backing {
            OwnedPlaneBacking::Retained { data, .. } => *data,
            OwnedPlaneBacking::Packed(v) => {
                // `from_packed_vec` enforces `required > 0`, so `v.as_ptr()` is non-null.
                NonNull::new(v.as_ptr().cast_mut()).unwrap_or(NonNull::dangling())
            }
        };
        DisplayPlane {
            data,
            stride: self.stride,
            row_bytes: self.row_bytes,
            rows: self.rows,
            borrow: std::marker::PhantomData,
        }
    }

    /// Appends visible rows in order without stride padding.
    pub fn copy_packed_to(&self, out: &mut Vec<u8>) {
        self.as_display_plane().copy_packed_to(out);
    }
}

/// A borrowed readback plane. Row padding may be uninitialized, so only the
/// visible bytes of each row are exposed or copied.
pub struct DisplayPlane<'a> {
    data: NonNull<u8>,
    stride: usize,
    row_bytes: usize,
    rows: usize,
    borrow: std::marker::PhantomData<&'a [u8]>,
}

impl DisplayPlane<'_> {
    /// Appends the visible rows in order without stride padding.
    pub fn copy_packed_to(&self, out: &mut Vec<u8>) {
        if self.stride == self.row_bytes {
            // SAFETY: the native frame is alive for this borrow and the checked,
            // tightly packed range contains only initialized visible pixels.
            let bytes = unsafe {
                std::slice::from_raw_parts(self.data.as_ptr(), self.rows * self.row_bytes)
            };
            out.extend_from_slice(bytes);
        } else {
            for row in 0..self.rows {
                // SAFETY: each checked row fits the retained frame, and the
                // slice excludes the native decoder's padding.
                let bytes = unsafe {
                    std::slice::from_raw_parts(
                        self.data.as_ptr().add(row * self.stride),
                        self.row_bytes,
                    )
                };
                out.extend_from_slice(bytes);
            }
        }
    }
}

impl RawBsVideo {
    pub(crate) fn version() -> i32 {
        // SAFETY: no preconditions.
        unsafe { sys::bs_version() }
    }

    pub(crate) fn open(
        args: &OpenArgs<'_>,
        partial: Option<&PartialIndex>,
        cancel: &AtomicBool,
        on_progress: &mut dyn FnMut(i64, i64),
    ) -> Result<Self, MediaError> {
        let path = c_path(args.path)?;
        let cache = args.cache_path.map(c_path).transpose()?;
        let mut state = ProgressState {
            cancel,
            on_progress,
        };
        let mut out: *mut sys::bs_video = std::ptr::null_mut();
        let mut err = [0 as c_char; ERR_LEN];
        let partial_ptr = partial.map_or(std::ptr::null_mut(), PartialIndex::as_ptr);
        // SAFETY: all pointers are valid for the duration of the call; `state` outlives it and
        // is only used synchronously by the progress trampoline, and `partial_ptr` (when non-null)
        // stays alive for the call and C++ stores only a shared copy of its `PartialIndexData`.
        let rc = unsafe {
            sys::bs_video_open_with_partial(
                path.as_ptr(),
                args.track,
                args.threads,
                args.cache_mode,
                cache.as_ref().map_or(std::ptr::null(), |c| c.as_ptr()),
                partial_ptr,
                Some(progress_trampoline),
                (&raw mut state).cast::<c_void>(),
                &raw mut out,
                err.as_mut_ptr(),
                ERR_LEN,
            )
        };
        if cancel.load(Ordering::Relaxed) {
            if let Some(h) = NonNull::new(out) {
                drop(Self {
                    handle: h,
                    cancel: None,
                });
            }
            return Err(MediaError::Cancelled);
        }
        map_rc(rc, &err)?;
        let handle =
            NonNull::new(out).ok_or_else(|| MediaError::BestSource("null handle".to_owned()))?;
        Ok(Self {
            handle,
            cancel: None,
        })
    }

    pub(crate) fn open_with_scene(
        args: &OpenArgs<'_>,
        partial: Option<&PartialIndex>,
        cancel: &AtomicBool,
        on_progress: &mut dyn FnMut(i64, i64),
        on_scene_frame: SceneFrameCallback<'_>,
    ) -> Result<Self, MediaError> {
        let path = c_path(args.path)?;
        let cache = args.cache_path.map(c_path).transpose()?;
        let mut state = ProgressState {
            cancel,
            on_progress,
        };
        let mut scene_state = SceneCallbackState {
            on_frame: on_scene_frame,
        };
        let mut out: *mut sys::bs_video = std::ptr::null_mut();
        let mut err = [0 as c_char; ERR_LEN];
        let partial_ptr = partial.map_or(std::ptr::null_mut(), PartialIndex::as_ptr);
        // SAFETY: all pointers and callback states live on the calling thread's stack for the
        // entire synchronous `bs_video_open_with_partial_and_scene` call.
        let rc = unsafe {
            sys::bs_video_open_with_partial_and_scene(
                path.as_ptr(),
                args.track,
                args.threads,
                args.cache_mode,
                cache.as_ref().map_or(std::ptr::null(), |c| c.as_ptr()),
                partial_ptr,
                Some(progress_trampoline),
                (&raw mut state).cast::<c_void>(),
                Some(scene_frame_trampoline),
                (&raw mut scene_state).cast::<c_void>(),
                &raw mut out,
                err.as_mut_ptr(),
                ERR_LEN,
            )
        };
        if cancel.load(Ordering::Relaxed) {
            if let Some(h) = NonNull::new(out) {
                drop(Self {
                    handle: h,
                    cancel: None,
                });
            }
            return Err(MediaError::Cancelled);
        }
        map_rc(rc, &err)?;
        let handle =
            NonNull::new(out).ok_or_else(|| MediaError::BestSource("null handle".to_owned()))?;
        Ok(Self {
            handle,
            cancel: None,
        })
    }

    pub(crate) fn open_cached(args: &OpenArgs<'_>) -> Result<Self, MediaError> {
        let path = c_path(args.path)?;
        let cache = args.cache_path.map(c_path).transpose()?;
        let mut out: *mut sys::bs_video = std::ptr::null_mut();
        let mut err = [0 as c_char; ERR_LEN];
        // SAFETY: all pointers are valid for the duration of the call.
        let rc = unsafe {
            sys::bs_video_open_cached(
                path.as_ptr(),
                args.track,
                args.threads,
                args.cache_mode,
                cache.as_ref().map_or(std::ptr::null(), |c| c.as_ptr()),
                &raw mut out,
                err.as_mut_ptr(),
                ERR_LEN,
            )
        };
        map_rc(rc, &err)?;
        let handle =
            NonNull::new(out).ok_or_else(|| MediaError::BestSource("null handle".to_owned()))?;
        Ok(Self {
            handle,
            cancel: None,
        })
    }

    pub(crate) fn set_limits(&mut self, max_cache_bytes: usize, max_decoders: i32) {
        // SAFETY: `self.handle` is valid.
        unsafe {
            sys::bs_video_set_limits(self.handle.as_ptr(), max_cache_bytes, max_decoders);
        }
    }

    /// Lets `flag` abandon in-flight seeks/decodes on this handle.
    pub(crate) fn set_cancel(&mut self, flag: Arc<AtomicBool>) {
        let ptr = Arc::as_ptr(&flag).cast_mut().cast::<c_void>();
        // SAFETY: `ptr` stays valid while `self.cancel` holds the `Arc`; `Drop` unregisters
        // the callback before the `Arc` is released, and replacing it re-registers first.
        unsafe {
            sys::bs_video_set_cancel(self.handle.as_ptr(), Some(cancel_trampoline), ptr);
        }
        self.cancel = Some(flag);
    }

    pub(crate) fn props(&self) -> sys::bs_video_props {
        let mut p = sys::bs_video_props::default();
        // SAFETY: `handle` is valid and `p` is a valid out pointer.
        unsafe { sys::bs_video_get_props(self.handle.as_ptr(), &raw mut p) };
        p
    }

    pub(crate) fn last_frame_props(&self) -> sys::bs_frame_props {
        let mut p = sys::bs_frame_props::default();
        // SAFETY: `handle` is valid and `p` is a valid out pointer.
        unsafe { sys::bs_video_get_frame_props(self.handle.as_ptr(), &raw mut p) };
        p
    }

    pub(crate) fn frame_table(&self, count: usize) -> Result<(Vec<i64>, Vec<u8>), MediaError> {
        let mut pts = vec![0i64; count];
        let mut key = vec![0u8; count];
        let n = i64::try_from(count).map_err(|_| MediaError::InvalidMetadata)?;
        // SAFETY: both buffers hold `count` elements, which is what the shim writes at most.
        let rc = unsafe {
            sys::bs_video_frame_table(self.handle.as_ptr(), pts.as_mut_ptr(), key.as_mut_ptr(), n)
        };
        if rc == sys::BS_OK {
            Ok((pts, key))
        } else {
            Err(MediaError::BestSource("frame table unavailable".to_owned()))
        }
    }

    /// Decodes frame `n` into `dst` as RGBA8 (`width * height * 4` bytes, tightly packed).
    pub(crate) fn frame_d3d11(
        &mut self,
        n: i64,
        pts_ms: i64,
        playback: bool,
    ) -> Result<crate::bestsource::DisplayFrame<'_>, MediaError> {
        let mut raw = sys::bs_display_frame::default();
        let mut err = [0 as c_char; ERR_LEN];
        // SAFETY: the handle is live and the stack-allocated outputs are writable.
        let rc = unsafe {
            sys::bs_video_get_frame_d3d11(
                self.handle.as_ptr(),
                n,
                c_int::from(playback),
                &raw mut raw,
                err.as_mut_ptr(),
                ERR_LEN,
            )
        };
        map_rc(rc, &err)?;
        display_frame(self, &raw, pts_ms)
    }

    pub(crate) fn frame_d3d11_owned(
        &mut self,
        n: i64,
        pts_ms: i64,
        playback: bool,
    ) -> Result<crate::bestsource::OwnedDisplayFrame, MediaError> {
        let mut raw = sys::bs_display_frame::default();
        let mut retained: *mut sys::bs_retained_display_frame = std::ptr::null_mut();
        let mut err = [0 as c_char; ERR_LEN];
        // SAFETY: the handle is live and stack outputs (`raw`, `retained`, `err`) are writable.
        let rc = unsafe {
            sys::bs_video_get_frame_d3d11_retained(
                self.handle.as_ptr(),
                n,
                c_int::from(playback),
                &raw mut raw,
                &raw mut retained,
                err.as_mut_ptr(),
                ERR_LEN,
            )
        };
        let guard = NonNull::new(retained).map(RetainedFrameGuard);
        map_rc(rc, &err)?;
        let guard = guard.ok_or(MediaError::InvalidMetadata)?;
        retained_display_frame(guard, &raw, pts_ms)
    }
}

struct ParsedPlaneMeta {
    data: NonNull<u8>,
    stride: usize,
    row_bytes: usize,
    rows: usize,
    byte_len: usize,
}

struct ParsedDisplayMeta {
    planes: [ParsedPlaneMeta; 2],
    width: u32,
    height: u32,
    depth: u32,
    mastering_max_nits: f32,
}

fn parse_display_meta(raw: &sys::bs_display_frame) -> Result<ParsedDisplayMeta, MediaError> {
    let positive = |value| u32::try_from(value).map_err(|_| MediaError::InvalidMetadata);
    let width = positive(raw.width)?;
    let height = positive(raw.height)?;
    let _ = crate::checked_rgba_frame_bytes(width, height)?;
    let depth = positive(raw.depth)?;
    let strides = [positive(raw.strides[0])?, positive(raw.strides[1])?];
    let sample_bytes = if depth == 10 { 2 } else { 1 };
    let luma_bytes = width
        .checked_mul(sample_bytes)
        .ok_or(MediaError::InvalidMetadata)?;
    let chroma_bytes = width
        .div_ceil(2)
        .checked_mul(2 * sample_bytes)
        .ok_or(MediaError::InvalidMetadata)?;
    let plane = |i: usize, rows: u32, row_bytes: u32| -> Result<ParsedPlaneMeta, MediaError> {
        let data = NonNull::new(raw.planes[i].cast_mut()).ok_or(MediaError::InvalidMetadata)?;
        let stride = strides[i];
        if rows == 0 || row_bytes == 0 || stride < row_bytes {
            return Err(MediaError::InvalidMetadata);
        }
        let len = u64::from(rows - 1) * u64::from(stride) + u64::from(row_bytes);
        if len > crate::MAX_FRAME_BYTES as u64 {
            return Err(MediaError::InvalidMetadata);
        }
        let byte_len = usize::try_from(len).map_err(|_| MediaError::InvalidMetadata)?;
        isize::try_from(len).map_err(|_| MediaError::InvalidMetadata)?;
        Ok(ParsedPlaneMeta {
            data,
            stride: stride as usize,
            row_bytes: row_bytes as usize,
            rows: rows as usize,
            byte_len,
        })
    };
    #[allow(clippy::cast_possible_truncation)]
    let mastering_max_nits = if raw.mastering_max_nits.is_finite() && raw.mastering_max_nits > 0.0 {
        raw.mastering_max_nits as f32
    } else {
        0.0
    };
    Ok(ParsedDisplayMeta {
        planes: [
            plane(0, height, luma_bytes)?,
            plane(1, height.div_ceil(2), chroma_bytes)?,
        ],
        width,
        height,
        depth,
        mastering_max_nits,
    })
}

// Native plane storage belongs to `owner` until its next mutable decode.
fn display_frame<'a, T>(
    _owner: &'a T,
    raw: &sys::bs_display_frame,
    pts_ms: i64,
) -> Result<crate::bestsource::DisplayFrame<'a>, MediaError> {
    let meta = parse_display_meta(raw)?;
    let [p0, p1] = meta.planes;
    Ok(crate::bestsource::DisplayFrame {
        planes: [
            DisplayPlane {
                data: p0.data,
                stride: p0.stride,
                row_bytes: p0.row_bytes,
                rows: p0.rows,
                borrow: std::marker::PhantomData,
            },
            DisplayPlane {
                data: p1.data,
                stride: p1.stride,
                row_bytes: p1.row_bytes,
                rows: p1.rows,
                borrow: std::marker::PhantomData,
            },
        ],
        width: meta.width,
        height: meta.height,
        depth: meta.depth,
        matrix: raw.matrix,
        coefficients: raw.coefficients,
        full_range: raw.full_range != 0,
        primaries: raw.primaries,
        transfer: raw.transfer,
        pts_ms,
        lookahead_budget: raw.lookahead_budget,
        interlaced_frame: raw.interlaced_frame != 0,
        top_field_first: raw.top_field_first != 0,
        colorspace: raw.colorspace,
        max_cll: raw.max_cll,
        max_fall: raw.max_fall,
        mastering_max_nits: meta.mastering_max_nits,
        rotation_deg: raw.rotation_deg,
    })
}

fn retained_display_frame(
    guard: RetainedFrameGuard,
    raw: &sys::bs_display_frame,
    pts_ms: i64,
) -> Result<crate::bestsource::OwnedDisplayFrame, MediaError> {
    let meta = parse_display_meta(raw)?;
    let guard = Arc::new(guard);
    let [p0, p1] = meta.planes;
    let make_plane = |p: ParsedPlaneMeta| OwnedPlane {
        backing: OwnedPlaneBacking::Retained {
            _guard: Arc::clone(&guard),
            data: p.data,
            byte_len: p.byte_len,
        },
        stride: p.stride,
        row_bytes: p.row_bytes,
        rows: p.rows,
    };
    Ok(crate::bestsource::OwnedDisplayFrame {
        planes: [make_plane(p0), make_plane(p1)],
        width: meta.width,
        height: meta.height,
        depth: meta.depth,
        matrix: raw.matrix,
        coefficients: raw.coefficients,
        full_range: raw.full_range != 0,
        primaries: raw.primaries,
        transfer: raw.transfer,
        pts_ms,
        lookahead_budget: raw.lookahead_budget,
        interlaced_frame: raw.interlaced_frame != 0,
        top_field_first: raw.top_field_first != 0,
        colorspace: raw.colorspace,
        max_cll: raw.max_cll,
        max_fall: raw.max_fall,
        mastering_max_nits: meta.mastering_max_nits,
        rotation_deg: raw.rotation_deg,
    })
}

impl RawBsVideo {
    pub(crate) fn frame_rgba_opt(
        &mut self,
        n: i64,
        dst: &mut [u8],
        width: u32,
        height: u32,
        tone_map_hdr: bool,
    ) -> Result<i64, MediaError> {
        let stride = (width as usize)
            .checked_mul(4)
            .ok_or(MediaError::InvalidMetadata)?;
        let total = stride
            .checked_mul(height as usize)
            .ok_or(MediaError::InvalidMetadata)?;
        if width == 0 || height == 0 || dst.len() < total {
            return Err(MediaError::InvalidMetadata);
        }
        let w = c_int::try_from(width).map_err(|_| MediaError::InvalidMetadata)?;
        let h = c_int::try_from(height).map_err(|_| MediaError::InvalidMetadata)?;
        let s = isize::try_from(stride).map_err(|_| MediaError::InvalidMetadata)?;
        let mut pts = 0i64;
        let mut err = [0 as c_char; ERR_LEN];
        // SAFETY: `dst` holds at least `stride * height` writable bytes (checked above), which is
        // what sws_scale or HDR LUT conversion writes for a `width x height` RGBA image at that stride.
        let rc = unsafe {
            sys::bs_video_get_frame_rgba_opt(
                self.handle.as_ptr(),
                n,
                dst.as_mut_ptr(),
                s,
                w,
                h,
                c_int::from(tone_map_hdr),
                &raw mut pts,
                err.as_mut_ptr(),
                ERR_LEN,
            )
        };
        map_rc(rc, &err)?;
        Ok(pts)
    }

    /// Decodes frame `n` into three planes (`planes[i]` with byte stride `strides[i]`).
    /// The caller sizes the planes from [`Self::props`]; this re-checks the minimum sizes.
    pub(crate) fn frame_planar(
        &mut self,
        n: i64,
        planes: [&mut [u8]; 3],
        strides: [usize; 3],
        min_lens: [usize; 3],
    ) -> Result<(), MediaError> {
        for i in 0..3 {
            if planes[i].len() < min_lens[i] {
                return Err(MediaError::InvalidMetadata);
            }
        }
        let [p0, p1, p2] = planes;
        let dst = [p0.as_mut_ptr(), p1.as_mut_ptr(), p2.as_mut_ptr()];
        let mut st = [0isize; 3];
        for (o, s) in st.iter_mut().zip(strides) {
            *o = isize::try_from(s).map_err(|_| MediaError::InvalidMetadata)?;
        }
        let mut err = [0 as c_char; ERR_LEN];
        // SAFETY: each plane holds at least `min_lens[i]` bytes, which the caller computed as
        // `stride * plane_height` for the frame's format, i.e. what ExportAsPlanar writes.
        let rc = unsafe {
            sys::bs_video_get_frame_planar(
                self.handle.as_ptr(),
                n,
                dst.as_ptr(),
                st.as_ptr(),
                err.as_mut_ptr(),
                ERR_LEN,
            )
        };
        map_rc(rc, &err)
    }
}

pub(crate) struct RawBsAudio {
    handle: NonNull<sys::bs_audio>,
    cancel: Option<Arc<AtomicBool>>,
}

// SAFETY: as for `RawBsVideo`: exclusively owned, used by one thread at a time.
unsafe impl Send for RawBsAudio {}

impl Drop for RawBsAudio {
    fn drop(&mut self) {
        // SAFETY: `handle` came from `bs_audio_open` and is uniquely owned; the cancel callback
        // is unregistered before `self.cancel` is released.
        unsafe {
            sys::bs_audio_set_cancel(self.handle.as_ptr(), None, std::ptr::null_mut());
            sys::bs_audio_close(self.handle.as_ptr());
        }
    }
}

impl RawBsAudio {
    pub(crate) fn open(
        args: &OpenArgs<'_>,
        cancel: &AtomicBool,
        on_progress: &mut dyn FnMut(i64, i64),
    ) -> Result<Self, MediaError> {
        let path = c_path(args.path)?;
        let cache = args.cache_path.map(c_path).transpose()?;
        let mut state = ProgressState {
            cancel,
            on_progress,
        };
        let mut out: *mut sys::bs_audio = std::ptr::null_mut();
        let mut err = [0 as c_char; ERR_LEN];
        // SAFETY: as in `RawBsVideo::open`.
        let rc = unsafe {
            sys::bs_audio_open(
                path.as_ptr(),
                args.track,
                args.threads,
                args.cache_mode,
                cache.as_ref().map_or(std::ptr::null(), |c| c.as_ptr()),
                Some(progress_trampoline),
                (&raw mut state).cast::<c_void>(),
                &raw mut out,
                err.as_mut_ptr(),
                ERR_LEN,
            )
        };
        if cancel.load(Ordering::Relaxed) {
            if let Some(h) = NonNull::new(out) {
                drop(Self {
                    handle: h,
                    cancel: None,
                });
            }
            return Err(MediaError::Cancelled);
        }
        map_rc(rc, &err)?;
        let handle =
            NonNull::new(out).ok_or_else(|| MediaError::BestSource("null handle".to_owned()))?;
        Ok(Self {
            handle,
            cancel: None,
        })
    }

    pub(crate) fn open_cached(args: &OpenArgs<'_>) -> Result<Self, MediaError> {
        let path = c_path(args.path)?;
        let cache = args.cache_path.map(c_path).transpose()?;
        let mut out: *mut sys::bs_audio = std::ptr::null_mut();
        let mut err = [0 as c_char; ERR_LEN];
        // SAFETY: all pointers are valid for the duration of the call.
        let rc = unsafe {
            sys::bs_audio_open_cached(
                path.as_ptr(),
                args.track,
                args.threads,
                args.cache_mode,
                cache.as_ref().map_or(std::ptr::null(), |c| c.as_ptr()),
                &raw mut out,
                err.as_mut_ptr(),
                ERR_LEN,
            )
        };
        map_rc(rc, &err)?;
        let handle =
            NonNull::new(out).ok_or_else(|| MediaError::BestSource("null handle".to_owned()))?;
        Ok(Self {
            handle,
            cancel: None,
        })
    }

    pub(crate) fn set_cancel(&mut self, flag: Arc<AtomicBool>) {
        let ptr = Arc::as_ptr(&flag).cast_mut().cast::<c_void>();
        // SAFETY: as in `RawBsVideo::set_cancel`.
        unsafe {
            sys::bs_audio_set_cancel(self.handle.as_ptr(), Some(cancel_trampoline), ptr);
        }
        self.cancel = Some(flag);
    }

    pub(crate) fn props(&self) -> sys::bs_audio_props {
        let mut p = sys::bs_audio_props::default();
        // SAFETY: `handle` is valid and `p` is a valid out pointer.
        unsafe { sys::bs_audio_get_props(self.handle.as_ptr(), &raw mut p) };
        p
    }

    /// Fills `dst` (exactly `count * channels * bytes_per_sample` bytes) with packed samples.
    pub(crate) fn packed(
        &mut self,
        dst: &mut [u8],
        start: i64,
        count: i64,
        frame_bytes: usize,
    ) -> Result<(), MediaError> {
        let needed = usize::try_from(count)
            .ok()
            .and_then(|c| c.checked_mul(frame_bytes))
            .ok_or(MediaError::InvalidMetadata)?;
        if dst.len() < needed {
            return Err(MediaError::InvalidMetadata);
        }
        let mut err = [0 as c_char; ERR_LEN];
        // SAFETY: `dst` holds `count * channels * bytes_per_sample` bytes (checked above), the
        // amount GetPackedAudio writes.
        let rc = unsafe {
            sys::bs_audio_get_packed(
                self.handle.as_ptr(),
                dst.as_mut_ptr(),
                start,
                count,
                err.as_mut_ptr(),
                ERR_LEN,
            )
        };
        map_rc(rc, &err)
    }
}

/// Lists the media type (`AVMediaType`) of every track in `path`.
pub(crate) fn track_types(path: &Path) -> Result<Vec<i32>, MediaError> {
    let p = c_path(path)?;
    let mut err = [0 as c_char; ERR_LEN];
    let mut types = vec![0 as c_int; 256];
    let cap = c_int::try_from(types.len()).unwrap_or(c_int::MAX);
    // SAFETY: `types` has room for `cap` entries; `p` and `err` are valid.
    let n = unsafe {
        sys::bs_track_list(
            p.as_ptr(),
            types.as_mut_ptr(),
            cap,
            err.as_mut_ptr(),
            ERR_LEN,
        )
    };
    if n < 0 {
        return Err(MediaError::BestSource(err_string(&err)));
    }
    let n = usize::try_from(n).unwrap_or(0);
    if n > types.len() {
        types.resize(n, -1);
        let cap = c_int::try_from(n).unwrap_or(c_int::MAX);
        // SAFETY: as above with the enlarged buffer.
        let n2 = unsafe {
            sys::bs_track_list(
                p.as_ptr(),
                types.as_mut_ptr(),
                cap,
                err.as_mut_ptr(),
                ERR_LEN,
            )
        };
        if n2 < 0 {
            return Err(MediaError::BestSource(err_string(&err)));
        }
        types.truncate(usize::try_from(n2).unwrap_or(0).min(types.len()));
    } else {
        types.truncate(n);
    }
    Ok(types)
}

/// Sets `FFmpeg`'s log level for the whole process (`AV_LOG_*`).
pub(crate) fn prewarm_d3d11() {
    // SAFETY: `bs_d3d11_prewarm` is thread-safe and idempotent.
    unsafe { sys::bs_d3d11_prewarm() };
}

pub(crate) fn set_ffmpeg_log_level(level: i32) {
    // SAFETY: av_log_set_level is a plain global setter.
    unsafe { sys::bs_set_ffmpeg_log_level(level) };
}

/// Index-free decoder (instant first frame, approximate CFR frame numbering).
pub(crate) struct RawBsQuick {
    handle: NonNull<sys::bs_quick>,
}

// SAFETY: exclusively owned and only used through `&mut self` / `&self` by one thread at a time;
// the underlying decoder has no thread affinity.
unsafe impl Send for RawBsQuick {}

impl Drop for RawBsQuick {
    fn drop(&mut self) {
        // SAFETY: `handle` came from `bs_quick_open` and is uniquely owned.
        unsafe { sys::bs_quick_close(self.handle.as_ptr()) };
    }
}

impl RawBsQuick {
    pub(crate) fn frame_d3d11(
        &mut self,
        n: i64,
        pts_ms: i64,
    ) -> Result<Option<crate::bestsource::DisplayFrame<'_>>, MediaError> {
        let mut raw = sys::bs_display_frame::default();
        let mut err = [0 as c_char; ERR_LEN];
        // SAFETY: the handle is live and the stack-allocated outputs are writable.
        let rc = unsafe {
            sys::bs_quick_get_frame_d3d11(
                self.handle.as_ptr(),
                n,
                &raw mut raw,
                err.as_mut_ptr(),
                ERR_LEN,
            )
        };
        map_rc(rc, &err)?;
        if raw.planes[0].is_null() {
            return Ok(None);
        }
        display_frame(self, &raw, pts_ms).map(Some)
    }

    pub(crate) fn frame_d3d11_owned(
        &mut self,
        n: i64,
        pts_ms: i64,
    ) -> Result<Option<crate::bestsource::OwnedDisplayFrame>, MediaError> {
        let mut raw = sys::bs_display_frame::default();
        let mut retained: *mut sys::bs_retained_display_frame = std::ptr::null_mut();
        let mut err = [0 as c_char; ERR_LEN];
        // SAFETY: the handle is live and stack outputs (`raw`, `retained`, `err`) are writable.
        let rc = unsafe {
            sys::bs_quick_get_frame_d3d11_retained(
                self.handle.as_ptr(),
                n,
                &raw mut raw,
                &raw mut retained,
                err.as_mut_ptr(),
                ERR_LEN,
            )
        };
        let guard = NonNull::new(retained).map(RetainedFrameGuard);
        map_rc(rc, &err)?;
        if raw.planes[0].is_null() {
            return Ok(None);
        }
        let guard = guard.ok_or(MediaError::InvalidMetadata)?;
        retained_display_frame(guard, &raw, pts_ms).map(Some)
    }

    pub(crate) fn enable_keyframe_preview(&mut self) -> Result<(), MediaError> {
        let mut err = [0 as c_char; ERR_LEN];
        // SAFETY: this handle is exclusively owned by self and `err` is writable.
        let rc = unsafe {
            sys::bs_quick_enable_keyframe_preview(self.handle.as_ptr(), err.as_mut_ptr(), ERR_LEN)
        };
        map_rc(rc, &err)
    }

    pub(crate) fn last_exact(&self, frame: usize) -> bool {
        let Ok(frame) = i64::try_from(frame) else {
            return false;
        };
        // SAFETY: this handle is live and the query does not mutate it.
        unsafe { sys::bs_quick_last_exact(self.handle.as_ptr(), frame) != 0 }
    }
    pub(crate) fn open(path: &Path, track: i32, threads: i32) -> Result<Self, MediaError> {
        let p = c_path(path)?;
        let mut out: *mut sys::bs_quick = std::ptr::null_mut();
        let mut err = [0 as c_char; ERR_LEN];
        // SAFETY: all pointers are valid for the duration of the call.
        let rc = unsafe {
            sys::bs_quick_open(
                p.as_ptr(),
                track,
                threads,
                &raw mut out,
                err.as_mut_ptr(),
                ERR_LEN,
            )
        };
        map_rc(rc, &err)?;
        let handle =
            NonNull::new(out).ok_or_else(|| MediaError::BestSource("null handle".to_owned()))?;
        Ok(Self { handle })
    }

    pub(crate) fn set_partial_index(&mut self, partial: Option<&PartialIndex>) {
        let ptr = partial.map_or(std::ptr::null_mut(), PartialIndex::as_ptr);
        // SAFETY: `self.handle` is valid; C++ copies the shared_ptr when `ptr` is non-null.
        unsafe { sys::bs_quick_set_partial_index(self.handle.as_ptr(), ptr) };
    }

    pub(crate) fn props(&self) -> sys::bs_quick_props {
        let mut p = sys::bs_quick_props::default();
        // SAFETY: `handle` is valid and `p` is a valid out pointer.
        unsafe { sys::bs_quick_get_props(self.handle.as_ptr(), &raw mut p) };
        p
    }

    pub(crate) fn last_frame_props(&self) -> sys::bs_frame_props {
        let mut p = sys::bs_frame_props::default();
        // SAFETY: `handle` is valid and `p` is a valid out pointer.
        unsafe { sys::bs_quick_get_frame_props(self.handle.as_ptr(), &raw mut p) };
        p
    }

    pub(crate) fn frame_rgba_opt(
        &mut self,
        n: i64,
        dst: &mut [u8],
        width: u32,
        height: u32,
        tone_map_hdr: bool,
    ) -> Result<i64, MediaError> {
        let stride = (width as usize)
            .checked_mul(4)
            .ok_or(MediaError::InvalidMetadata)?;
        let total = stride
            .checked_mul(height as usize)
            .ok_or(MediaError::InvalidMetadata)?;
        if width == 0 || height == 0 || dst.len() < total {
            return Err(MediaError::InvalidMetadata);
        }
        let w = c_int::try_from(width).map_err(|_| MediaError::InvalidMetadata)?;
        let h = c_int::try_from(height).map_err(|_| MediaError::InvalidMetadata)?;
        let s = isize::try_from(stride).map_err(|_| MediaError::InvalidMetadata)?;
        let mut pts = 0i64;
        let mut err = [0 as c_char; ERR_LEN];
        // SAFETY: `dst` holds at least `stride * height` bytes (checked above), what sws_scale
        // or HDR LUT conversion writes for a `width x height` RGBA image.
        let rc = unsafe {
            sys::bs_quick_get_frame_rgba_opt(
                self.handle.as_ptr(),
                n,
                dst.as_mut_ptr(),
                s,
                w,
                h,
                c_int::from(tone_map_hdr),
                &raw mut pts,
                err.as_mut_ptr(),
                ERR_LEN,
            )
        };
        map_rc(rc, &err)?;
        Ok(pts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn w14_p0_packet_scan_limit_caps_packets_without_oom() {
        let mut packets = Vec::new();
        for i in 0..4 {
            assert!(push_scanned_packet(
                &mut packets,
                4,
                Packet {
                    pts: i,
                    dts: i,
                    position: i,
                    key: i == 0,
                }
            ));
        }
        assert!(!push_scanned_packet(
            &mut packets,
            4,
            Packet {
                pts: 4,
                dts: 4,
                position: 4,
                key: false,
            }
        ));
        assert_eq!(packets.len(), 4);
    }
}
