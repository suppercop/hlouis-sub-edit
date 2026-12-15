//! `BestSource` video/audio providers (safe layer over `ffi::bestsource`).

pub use crate::ffi::bestsource::OwnedPlane;
use crate::ffi::bestsource::{self as raw, OpenArgs, PartialIndex, RawBsAudio, RawBsVideo};
use crate::provider::{AudioInfo, AudioProvider, ProviderKind, VideoProvider};
use crate::{MediaError, VideoFrameProps, VideoInfo, VideoStreamMetadata, pts_to_ms_rounded};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

/// Where `BestSource` keeps its on-disk index.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum IndexCache {
    /// Never read or write an index file (index in memory every time).
    Disabled,
    /// `BestSource`'s per-user cache tree (`%LOCALAPPDATA%\bsindex`), written for >= 100 frames.
    #[default]
    Default,
    /// Always write, under this directory (mirrors the source path below it).
    Dir(PathBuf),
    /// Always write, to `<this path>.<track>.bsindex`.
    File(PathBuf),
}

impl IndexCache {
    fn mode_and_path(&self) -> (i32, Option<&Path>) {
        match self {
            Self::Disabled => (bestsource_sys::BS_CACHE_DISABLE, None),
            Self::Default => (bestsource_sys::BS_CACHE_AUTO_SUBTREE, None),
            Self::Dir(p) => (bestsource_sys::BS_CACHE_ALWAYS_SUBTREE, Some(p.as_path())),
            Self::File(p) => (bestsource_sys::BS_CACHE_ALWAYS_ABSOLUTE, Some(p.as_path())),
        }
    }
}

/// Options for opening a `BestSource` track.
#[derive(Debug, Clone)]
pub struct BestSourceOptions {
    /// Absolute stream index, or negative for the n-th track of the kind (-1 = first).
    pub track: i32,
    /// Decoder threads; 0 = automatic.
    pub threads: i32,
    pub cache: IndexCache,
}

impl Default for BestSourceOptions {
    fn default() -> Self {
        Self {
            track: -1,
            threads: 0,
            cache: IndexCache::Default,
        }
    }
}

/// Pixel layout of [`BestSourceProvider::decode_planar_into`] output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlanarFormat {
    /// 1 gray, 2 RGB, 3 YUV.
    pub color_family: i32,
    pub bits: i32,
    pub bytes_per_sample: usize,
    pub sub_sampling_w: u32,
    pub sub_sampling_h: u32,
    /// Width/height of each of the three planes in samples.
    pub plane_dims: [(u32, u32); 3],
}

/// One decoded frame as three planes in their native sample format.
#[derive(Debug, Default)]
pub struct PlanarFrame {
    pub planes: [Vec<u8>; 3],
    /// Byte stride of each plane (tightly packed).
    pub strides: [usize; 3],
    /// Frame-level colorimetry, HDR, interlacing, and rotation metadata.
    pub props: VideoFrameProps,
}

/// Frame-accurate `BestSource` video provider producing RGBA8 or native planar frames.
pub struct BestSourceProvider {
    raw: RawBsVideo,
    info: VideoInfo,
    time_map: keyframes::FrameTimeMap,
    planar: PlanarFormat,
    track: i32,
    stream_meta: VideoStreamMetadata,
    cancel: Arc<AtomicBool>,
    last_d3d11_frame: Option<usize>,
}

/// Planning metadata for a D3D11VA frame request against the indexed keyframe table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct D3d11SeekPlan {
    /// True when `target` immediately follows `last_frame` (`last_frame + 1 == target`).
    pub is_sequential: bool,
    /// Nearest indexed keyframe at or before `target`.
    pub nearest_keyframe: usize,
    /// Number of frames from `nearest_keyframe` to `target` within the GOP.
    pub gop_offset: usize,
}

/// Plans a D3D11VA decode/seek using binary search over sorted keyframe indices.
#[must_use]
pub(crate) fn plan_d3d11_seek(
    keyframes: &[usize],
    last_frame: Option<usize>,
    target: usize,
) -> D3d11SeekPlan {
    let is_sequential = last_frame.is_some_and(|prev| prev.checked_add(1) == Some(target));
    let pos = keyframes.partition_point(|&kf| kf <= target);
    let nearest_keyframe = pos.checked_sub(1).map_or(0, |i| keyframes[i]);
    D3d11SeekPlan {
        is_sequential,
        nearest_keyframe,
        gop_offset: target.saturating_sub(nearest_keyframe),
    }
}

/// A D3D11VA readback in NV12 (8-bit) or P010 (10-bit, high bits).
pub struct DisplayFrame<'a> {
    pub planes: [crate::DisplayPlane<'a>; 2],
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    /// The swscale matrix ID selected by the software preview.
    pub matrix: i32,
    pub coefficients: [i32; 4],
    pub full_range: bool,
    /// `FFmpeg` color primaries and transfer enums, including BT.2020 and PQ.
    pub primaries: i32,
    pub transfer: i32,
    pub pts_ms: i64,
    /// Fraction of decoder-adapter memory headroom available to size the readback queue.
    pub lookahead_budget: u64,
    pub interlaced_frame: bool,
    pub top_field_first: bool,
    /// Raw `FFmpeg` `AVColorSpace` enum (`15` = Dolby Vision Profile 5 `IPT_C2`).
    pub colorspace: i32,
    pub max_cll: u32,
    pub max_fall: u32,
    pub mastering_max_nits: f32,
    /// Clockwise display rotation normalized to `{0, 90, 180, 270}` degrees.
    pub rotation_deg: i32,
}

impl DisplayFrame<'_> {
    /// Extracts normalized per-frame properties for GPU shader / UI inspection.
    #[must_use]
    pub const fn frame_props(&self) -> VideoFrameProps {
        VideoFrameProps {
            interlaced_frame: self.interlaced_frame,
            top_field_first: self.top_field_first,
            colorspace: self.colorspace,
            primaries: self.primaries,
            transfer: self.transfer,
            max_cll: self.max_cll,
            max_fall: self.max_fall,
            mastering_max_nits: self.mastering_max_nits,
            rotation_deg: self.rotation_deg,
        }
    }
}

/// Owned D3D11VA readback frame backed by reference-counted pooled CPU planes (`#175`).
///
/// Cloning shares the immutable decoded planes with `O(1)` atomic refcount increments so
/// temporal references (such as BWDIF deinterlacing) never duplicate 4K buffers.
#[derive(Clone)]
pub struct OwnedDisplayFrame {
    pub planes: [OwnedPlane; 2],
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    pub matrix: i32,
    pub coefficients: [i32; 4],
    pub full_range: bool,
    pub primaries: i32,
    pub transfer: i32,
    pub pts_ms: i64,
    pub lookahead_budget: u64,
    pub interlaced_frame: bool,
    pub top_field_first: bool,
    pub colorspace: i32,
    pub max_cll: u32,
    pub max_fall: u32,
    pub mastering_max_nits: f32,
    pub rotation_deg: i32,
}

impl OwnedDisplayFrame {
    /// Borrows this owned readback frame as a non-owning [`DisplayFrame`] view.
    #[must_use]
    pub fn as_display_frame(&self) -> DisplayFrame<'_> {
        DisplayFrame {
            planes: [
                self.planes[0].as_display_plane(),
                self.planes[1].as_display_plane(),
            ],
            width: self.width,
            height: self.height,
            depth: self.depth,
            matrix: self.matrix,
            coefficients: self.coefficients,
            full_range: self.full_range,
            primaries: self.primaries,
            transfer: self.transfer,
            pts_ms: self.pts_ms,
            lookahead_budget: self.lookahead_budget,
            interlaced_frame: self.interlaced_frame,
            top_field_first: self.top_field_first,
            colorspace: self.colorspace,
            max_cll: self.max_cll,
            max_fall: self.max_fall,
            mastering_max_nits: self.mastering_max_nits,
            rotation_deg: self.rotation_deg,
        }
    }

    /// Extracts normalized per-frame properties for GPU shader / UI inspection.
    #[must_use]
    pub const fn frame_props(&self) -> VideoFrameProps {
        VideoFrameProps {
            interlaced_frame: self.interlaced_frame,
            top_field_first: self.top_field_first,
            colorspace: self.colorspace,
            primaries: self.primaries,
            transfer: self.transfer,
            max_cll: self.max_cll,
            max_fall: self.max_fall,
            mastering_max_nits: self.mastering_max_nits,
            rotation_deg: self.rotation_deg,
        }
    }

    /// Combined backing byte footprint of Y + UV planes (for cache budget accounting).
    #[must_use]
    pub fn byte_len(&self) -> usize {
        self.planes[0]
            .byte_len()
            .saturating_add(self.planes[1].byte_len())
    }
}

#[allow(clippy::cast_possible_truncation)]
pub(crate) fn duration_ms_to_ns(ms: f64) -> i64 {
    if !ms.is_finite() || ms <= 0.0 {
        return 0;
    }
    let ns = (ms * 1_000_000.0).round();
    if !ns.is_finite() || ns <= 0.0 {
        0
    } else {
        ns.min(i64::MAX as f64) as i64
    }
}

pub(crate) fn compute_bestsource_duration_ms(
    first_ms: i64,
    last_ms: i64,
    duration: i64,
    tb_num_ms: i64,
    tb_den: i64,
    fps: f64,
) -> f64 {
    if duration > 0 && tb_num_ms > 0 && tb_den > 0 {
        let dur = first_ms as f64 + (duration as f64 * tb_num_ms as f64 / tb_den as f64);
        if dur.is_finite() && dur > 0.0 {
            return dur;
        }
    }
    let safe_fps = if fps.is_finite() && fps > 0.0 {
        fps.max(1.0)
    } else {
        23.976
    };
    last_ms as f64 + 1000.0 / safe_fps
}

pub(crate) fn compute_planar_layout(
    plane_dims: [(u32, u32); 3],
    bytes_per_sample: usize,
) -> Result<([usize; 3], [usize; 3]), MediaError> {
    let mut strides = [0usize; 3];
    let mut min_lens = [0usize; 3];
    for i in 0..3 {
        let (w, h) = plane_dims[i];
        let stride = (w as usize)
            .checked_mul(bytes_per_sample)
            .ok_or(MediaError::InvalidMetadata)?;
        let min_len = stride
            .checked_mul(h as usize)
            .ok_or(MediaError::InvalidMetadata)?;
        strides[i] = stride;
        min_lens[i] = min_len;
    }
    Ok((strides, min_lens))
}

impl BestSourceProvider {
    /// `BestSource` release number times 100 (R23 -> 2300).
    #[must_use]
    pub fn version() -> i32 {
        RawBsVideo::version()
    }

    /// Pre-warms the shared D3D11VA hardware device on any thread (idempotent).
    pub fn prewarm_d3d11() {
        raw::prewarm_d3d11();
    }

    /// Sets the `FFmpeg` log level used by `BestSource` (`AV_LOG_*`, e.g. 16 = error).
    pub fn set_ffmpeg_log_level(level: i32) {
        raw::set_ffmpeg_log_level(level);
    }

    /// Opens the configured video track in `path` using default no-op progress/cancellation.
    pub fn open(path: &Path, opts: &BestSourceOptions) -> Result<Self, MediaError> {
        Self::open_with_progress(path, opts, &AtomicBool::new(false), |_, _| {})
    }

    /// Opens a specific `track` stream index (or negative relative track) with `opts`.
    pub fn open_track(
        path: &Path,
        track: i32,
        opts: &BestSourceOptions,
    ) -> Result<Self, MediaError> {
        let mut track_opts = opts.clone();
        track_opts.track = track;
        Self::open(path, &track_opts)
    }

    /// Indexes (or loads the cached index of) the selected video track, reporting
    /// `(current_bytes, total_bytes)` progress. Setting `cancel` aborts indexing.
    pub fn open_with_progress(
        path: &Path,
        opts: &BestSourceOptions,
        cancel: &AtomicBool,
        on_progress: impl FnMut(i64, i64),
    ) -> Result<Self, MediaError> {
        Self::open_with_partial_and_progress(path, opts, None, cancel, on_progress)
    }

    /// Indexes (or loads the cached index of) the selected video track while streaming frame PTS
    /// and keyframe flags into `partial` as frames are indexed.
    pub fn open_with_partial_and_progress(
        path: &Path,
        opts: &BestSourceOptions,
        partial: Option<&PartialIndex>,
        cancel: &AtomicBool,
        mut on_progress: impl FnMut(i64, i64),
    ) -> Result<Self, MediaError> {
        let (cache_mode, cache_path) = opts.cache.mode_and_path();
        let args = OpenArgs {
            path,
            track: opts.track,
            threads: opts.threads,
            cache_mode,
            cache_path,
        };
        let raw = RawBsVideo::open(&args, partial, cancel, &mut on_progress)?;
        Self::from_raw(raw)
    }

    /// Indexes the selected video track while streaming both progressive `partial` updates and
    /// 4x4 downscaled Y8 luma frames to `on_scene_frame` (return `false` to detach the scene tap
    /// without cancelling indexing).
    pub fn open_with_partial_progress_and_scene(
        path: &Path,
        opts: &BestSourceOptions,
        partial: Option<&PartialIndex>,
        cancel: &AtomicBool,
        mut on_progress: impl FnMut(i64, i64),
        mut on_scene_frame: impl FnMut(u32, &[u8], usize, usize) -> bool,
    ) -> Result<Self, MediaError> {
        let (cache_mode, cache_path) = opts.cache.mode_and_path();
        let args = OpenArgs {
            path,
            track: opts.track,
            threads: opts.threads,
            cache_mode,
            cache_path,
        };
        let raw = RawBsVideo::open_with_scene(
            &args,
            partial,
            cancel,
            &mut on_progress,
            &mut on_scene_frame,
        )?;
        Self::from_raw(raw)
    }

    /// Opens the selected video track strictly from an existing valid on-disk index cache.
    /// Fails immediately without indexing if the cache is missing, stale, or corrupted.
    pub fn open_cached_only(path: &Path, opts: &BestSourceOptions) -> Result<Self, MediaError> {
        let (cache_mode, cache_path) = opts.cache.mode_and_path();
        let args = OpenArgs {
            path,
            track: opts.track,
            threads: opts.threads,
            cache_mode,
            cache_path,
        };
        let raw = RawBsVideo::open_cached(&args)?;
        Self::from_raw(raw)
    }

    /// Caps `BestSource`'s internal decoded-frame cache and open decoder instance count.
    pub fn set_limits(&mut self, max_cache_bytes: usize, max_decoders: i32) {
        self.raw.set_limits(max_cache_bytes, max_decoders);
    }

    fn from_raw(mut raw: RawBsVideo) -> Result<Self, MediaError> {
        let flag = Arc::new(AtomicBool::new(false));
        raw.set_cancel(Arc::clone(&flag));
        let p = raw.props();
        let width = u32::try_from(p.width).map_err(|_| MediaError::InvalidMetadata)?;
        let height = u32::try_from(p.height).map_err(|_| MediaError::InvalidMetadata)?;
        let _ = crate::checked_rgba_frame_bytes(width, height)?;
        let num_frames = usize::try_from(p.num_frames).map_err(|_| MediaError::InvalidMetadata)?;
        if num_frames == 0 {
            return Err(MediaError::InvalidMetadata);
        }
        let (pts, key) = raw.frame_table(num_frames)?;
        let (info, time_map) = build_bestsource_timeline(&p, width, height, &pts, &key)?;
        let planar = planar_format(&p, width, height)?;
        let stream_meta = VideoStreamMetadata::from_video_props(&p);
        Ok(Self {
            raw,
            info,
            time_map,
            planar,
            track: p.track,
            stream_meta,
            cancel: flag,
            last_d3d11_frame: None,
        })
    }

    /// The absolute stream index that was opened.
    #[must_use]
    pub fn track(&self) -> i32 {
        self.track
    }

    /// Stream-level colorimetry, HDR, interlacing, and rotation metadata.
    #[must_use]
    pub const fn stream_metadata(&self) -> VideoStreamMetadata {
        self.stream_meta
    }

    /// Metadata extracted from the most recently decoded frame (falls back to stream metadata).
    #[must_use]
    pub fn last_frame_props(&self) -> VideoFrameProps {
        VideoFrameProps::from_raw(&self.raw.last_frame_props())
    }

    /// Flag that abandons an in-flight seek/decode when set from another thread
    /// (the call then returns [`MediaError::Cancelled`]). Reset it before the next call.
    #[must_use]
    pub fn cancel_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancel)
    }

    pub(crate) fn share_cancel(&mut self, flag: Arc<AtomicBool>) {
        self.raw.set_cancel(Arc::clone(&flag));
        self.cancel = flag;
    }

    /// Layout of [`Self::decode_planar_into`] output.
    #[must_use]
    pub fn planar_format(&self) -> PlanarFormat {
        self.planar
    }

    /// Decodes frame `n` as planar data in its native format (no colour conversion).
    pub fn decode_planar_into(
        &mut self,
        frame_index: usize,
        out: &mut PlanarFrame,
    ) -> Result<(), MediaError> {
        self.check_range(frame_index)?;
        let (strides, min_lens) =
            compute_planar_layout(self.planar.plane_dims, self.planar.bytes_per_sample)?;
        let total_planar = min_lens
            .iter()
            .try_fold(0usize, |acc, &len| acc.checked_add(len))
            .ok_or(MediaError::InvalidMetadata)?;
        if total_planar > crate::MAX_FRAME_BYTES {
            return Err(MediaError::InvalidMetadata);
        }
        out.strides = strides;
        for i in 0..3 {
            let needed = min_lens[i].max(1);
            if out.planes[i].capacity() < needed {
                out.planes[i].clear();
                out.planes[i]
                    .try_reserve_exact(needed)
                    .map_err(|_| MediaError::InvalidMetadata)?;
            }
            out.planes[i].resize(needed, 0);
        }
        let [a, b, c] = &mut out.planes;
        self.raw.frame_planar(
            i64::try_from(frame_index).map_err(|_| MediaError::InvalidMetadata)?,
            [a.as_mut_slice(), b.as_mut_slice(), c.as_mut_slice()],
            out.strides,
            min_lens,
        )?;
        out.props = self.last_frame_props();
        Ok(())
    }

    /// Decodes frame `frame_index` to RGBA8 (`width * height * 4`), optionally applying
    /// software CPU HDR LUT tone-mapping (`BT.2408` + `BT.2390`) for PQ/HLG/Dolby Vision Profile 5.
    pub fn decode_frame_rgba_with_options(
        &mut self,
        frame_index: usize,
        out_rgba: &mut Vec<u8>,
        tone_map_hdr: bool,
    ) -> Result<i64, MediaError> {
        self.check_range(frame_index)?;
        let total = crate::checked_rgba_frame_bytes(self.info.width, self.info.height)?;
        crate::try_reserve_and_zero_rgba(out_rgba, total)?;
        let n = i64::try_from(frame_index).map_err(|_| MediaError::InvalidMetadata)?;
        self.raw
            .frame_rgba_opt(n, out_rgba, self.info.width, self.info.height, tone_map_hdr)?;
        Ok(self.info.frame_pts_ms[frame_index])
    }

    /// Decodes an indexed frame using D3D11VA. The returned planes borrow this source
    /// until the next decode. Call the software method after a hardware failure.
    pub fn decode_d3d11(&mut self, frame_index: usize) -> Result<DisplayFrame<'_>, MediaError> {
        self.decode_d3d11_for(frame_index, false)
    }

    /// Decodes an indexed frame using D3D11VA returning owned reference-counted planes.
    pub fn decode_d3d11_owned(
        &mut self,
        frame_index: usize,
    ) -> Result<OwnedDisplayFrame, MediaError> {
        self.decode_d3d11_owned_for(frame_index, false)
    }

    fn decode_d3d11_for(
        &mut self,
        frame_index: usize,
        playback: bool,
    ) -> Result<DisplayFrame<'_>, MediaError> {
        self.check_range(frame_index)?;
        let plan = plan_d3d11_seek(&self.info.keyframes, self.last_d3d11_frame, frame_index);
        let effective_playback = playback || plan.is_sequential;
        let n = i64::try_from(frame_index).map_err(|_| MediaError::InvalidMetadata)?;
        let res = self
            .raw
            .frame_d3d11(n, self.info.frame_pts_ms[frame_index], effective_playback);
        self.last_d3d11_frame = if res.is_ok() { Some(frame_index) } else { None };
        res
    }

    fn decode_d3d11_owned_for(
        &mut self,
        frame_index: usize,
        playback: bool,
    ) -> Result<OwnedDisplayFrame, MediaError> {
        self.check_range(frame_index)?;
        let plan = plan_d3d11_seek(&self.info.keyframes, self.last_d3d11_frame, frame_index);
        let effective_playback = playback || plan.is_sequential;
        let n = i64::try_from(frame_index).map_err(|_| MediaError::InvalidMetadata)?;
        let res =
            self.raw
                .frame_d3d11_owned(n, self.info.frame_pts_ms[frame_index], effective_playback);
        self.last_d3d11_frame = if res.is_ok() { Some(frame_index) } else { None };
        res
    }

    fn check_range(&self, frame_index: usize) -> Result<(), MediaError> {
        if frame_index >= self.info.num_frames {
            return Err(MediaError::FrameOutOfRange {
                frame: frame_index,
                total: self.info.num_frames,
            });
        }
        Ok(())
    }
}

fn build_bestsource_timeline(
    p: &bestsource_sys::bs_video_props,
    width: u32,
    height: u32,
    pts: &[i64],
    key: &[u8],
) -> Result<(VideoInfo, keyframes::FrameTimeMap), MediaError> {
    let num_frames = pts.len();
    let tb_num = i64::from(p.time_base_num) * 1000;
    let tb_den = i64::from(p.time_base_den);
    let raw_first_pts = pts.iter().copied().find(|&t| t != i64::MIN);
    let pts_origin = p
        .pts_origin
        .max(raw_first_pts.filter(|&t| t > 0).unwrap_or(0))
        .max(0);
    let mut frame_pts_ms = Vec::new();
    frame_pts_ms
        .try_reserve_exact(num_frames)
        .map_err(|_| MediaError::InvalidMetadata)?;
    let mut pts_ns = Vec::new();
    pts_ns
        .try_reserve_exact(num_frames)
        .map_err(|_| MediaError::InvalidMetadata)?;
    let mut keyframes = Vec::new();
    let mut grid =
        crate::IndexedCfr::new(i64::from(p.fps_num), i64::from(p.fps_den), tb_num, tb_den);
    for (i, (&t, &k)) in pts.iter().zip(key.iter()).enumerate() {
        grid.observe(i, t);
        let norm_t = if t == i64::MIN || pts_origin == 0 {
            t
        } else {
            t.saturating_sub(pts_origin)
        };
        frame_pts_ms.push(pts_to_ms_rounded(norm_t, tb_num, tb_den));
        pts_ns.push(crate::timestamp_ns(
            norm_t,
            p.time_base_num,
            p.time_base_den,
        ));
        if k != 0 {
            keyframes.push(i);
        }
    }
    let raw_fps_num = i64::from(p.fps_num);
    let raw_fps_den = i64::from(p.fps_den);
    let (fps_num, fps_den) = crate::normalize_fps_pair(raw_fps_num, raw_fps_den);
    let fps = fps_num as f64 / fps_den as f64;
    let replaced_constant = crate::sanitize_frame_pts_ms(&mut frame_pts_ms, fps_num, fps_den);
    if replaced_constant {
        rebuild_bestsource_cfr_ns(&mut pts_ns, fps_num, fps_den);
    }
    let first = frame_pts_ms.first().copied().unwrap_or(0);
    let last = frame_pts_ms.last().copied().unwrap_or(0);
    let duration_ms = compute_bestsource_duration_ms(first, last, p.duration, tb_num, tb_den, fps);
    let pts_first = raw_first_pts.map_or(i64::MIN, |t| {
        if pts_origin == 0 {
            t
        } else {
            t.saturating_sub(pts_origin)
        }
    });
    let time_map_keyframes = keyframes.clone();
    let info = VideoInfo {
        width,
        height,
        num_frames,
        fps_num,
        fps_den,
        fps,
        duration_ms,
        keyframes,
        frame_pts_ms,
        sar_num: u32::try_from(p.sar_num).unwrap_or(0),
        sar_den: u32::try_from(p.sar_den).unwrap_or(0),
        source: crate::SourceVideoMetadata {
            verified_cfr: if pts_origin == 0 && key.len() == num_frames {
                grid.finish(num_frames)
            } else {
                None
            },
            rotation_deg: p.rotation_deg,
            colorspace: p.colorspace,
            color_range: p.color_range,
        },
    };
    let map_duration_ns = bestsource_map_duration_ns(p, pts_first, duration_ms, replaced_constant);
    Ok((
        info,
        keyframes::FrameTimeMap {
            pts_ns,
            keyframes: time_map_keyframes,
            duration_ns: map_duration_ns,
        },
    ))
}

fn rebuild_bestsource_cfr_ns(pts_ns: &mut [i64], fps_num: i64, fps_den: i64) {
    let first_ns = pts_ns
        .first()
        .copied()
        .filter(|&ns| ns != i64::MIN)
        .unwrap_or(0);
    for (i, slot) in pts_ns.iter_mut().enumerate() {
        let num = i128::try_from(i).unwrap_or(i128::MAX) * i128::from(fps_den) * 1_000_000_000;
        let den = i128::from(fps_num);
        let delta = i64::try_from((num + den / 2) / den).unwrap_or(i64::MAX);
        *slot = first_ns.saturating_add(delta);
    }
}

fn bestsource_map_duration_ns(
    p: &bestsource_sys::bs_video_props,
    pts_first: i64,
    duration_ms: f64,
    replaced_constant: bool,
) -> i64 {
    if !replaced_constant
        && p.duration > 0
        && p.time_base_num > 0
        && p.time_base_den > 0
        && pts_first != i64::MIN
    {
        crate::timestamp_ns(
            pts_first.saturating_add(p.duration),
            p.time_base_num,
            p.time_base_den,
        )
    } else {
        duration_ms_to_ns(duration_ms)
    }
}

fn planar_bytes_per_sample(bits: i32) -> Result<usize, MediaError> {
    match bits {
        1..=8 => Ok(1),
        9..=16 => Ok(2),
        17..=32 => Ok(4),
        33..=64 => Ok(8),
        _ => Err(MediaError::InvalidMetadata),
    }
}

fn planar_format(
    p: &bestsource_sys::bs_video_props,
    width: u32,
    height: u32,
) -> Result<PlanarFormat, MediaError> {
    let ssw = u32::try_from(p.sub_sampling_w.clamp(0, 4)).unwrap_or(0);
    let ssh = u32::try_from(p.sub_sampling_h.clamp(0, 4)).unwrap_or(0);
    // ExportAsPlanar writes SSMod dimensions (largest multiple of the subsampling).
    let w = width - width % (1 << ssw);
    let h = height - height % (1 << ssh);
    let chroma = if p.color_family == 1 {
        (0, 0)
    } else {
        (w >> ssw, h >> ssh)
    };
    let bytes_per_sample = planar_bytes_per_sample(p.bits)?;
    Ok(PlanarFormat {
        color_family: p.color_family,
        bits: p.bits,
        bytes_per_sample,
        sub_sampling_w: ssw,
        sub_sampling_h: ssh,
        plane_dims: [(w, h), chroma, chroma],
    })
}

impl VideoProvider for BestSourceProvider {
    fn selected_track(&self) -> Option<i32> {
        Some(self.track())
    }

    fn time_map(&self) -> Option<&keyframes::FrameTimeMap> {
        Some(&self.time_map)
    }
    fn decode_d3d11(&mut self, frame_index: usize) -> Result<Option<DisplayFrame<'_>>, MediaError> {
        Self::decode_d3d11(self, frame_index).map(Some)
    }

    fn decode_d3d11_playback(
        &mut self,
        frame_index: usize,
    ) -> Result<Option<DisplayFrame<'_>>, MediaError> {
        self.decode_d3d11_for(frame_index, true).map(Some)
    }

    fn decode_d3d11_owned(
        &mut self,
        frame_index: usize,
    ) -> Result<Option<OwnedDisplayFrame>, MediaError> {
        Self::decode_d3d11_owned(self, frame_index).map(Some)
    }

    fn decode_d3d11_playback_owned(
        &mut self,
        frame_index: usize,
    ) -> Result<Option<OwnedDisplayFrame>, MediaError> {
        self.decode_d3d11_owned_for(frame_index, true).map(Some)
    }

    fn set_limits(&mut self, max_cache_bytes: usize, max_decoders: i32) {
        Self::set_limits(self, max_cache_bytes, max_decoders);
    }

    fn kind(&self) -> ProviderKind {
        ProviderKind::BestSource
    }

    fn info(&self) -> &VideoInfo {
        &self.info
    }

    fn stream_metadata(&self) -> VideoStreamMetadata {
        self.stream_meta
    }

    fn last_frame_props(&self) -> VideoFrameProps {
        BestSourceProvider::last_frame_props(self)
    }

    fn decode_frame_into(
        &mut self,
        frame_index: usize,
        out_rgba: &mut Vec<u8>,
    ) -> Result<i64, MediaError> {
        self.decode_frame_rgba_with_options(frame_index, out_rgba, false)
    }

    fn decode_frame_with_options_into(
        &mut self,
        frame_index: usize,
        out_rgba: &mut Vec<u8>,
        tone_map_hdr: bool,
    ) -> Result<i64, MediaError> {
        self.decode_frame_rgba_with_options(frame_index, out_rgba, tone_map_hdr)
    }
}

/// Sample-accurate `BestSource` audio provider.
pub struct BestSourceAudio {
    raw: RawBsAudio,
    info: AudioInfo,
    cancel: Arc<AtomicBool>,
}

impl BestSourceAudio {
    /// Indexes (or loads the cached index of) the selected audio track.
    pub fn open_with_progress(
        path: &Path,
        opts: &BestSourceOptions,
        cancel: &AtomicBool,
        mut on_progress: impl FnMut(i64, i64),
    ) -> Result<Self, MediaError> {
        let (cache_mode, cache_path) = opts.cache.mode_and_path();
        let args = OpenArgs {
            path,
            track: opts.track,
            threads: opts.threads,
            cache_mode,
            cache_path,
        };
        let raw = RawBsAudio::open(&args, cancel, &mut on_progress)?;
        Self::from_raw(raw)
    }

    /// Opens the selected audio track strictly from an existing valid on-disk index cache.
    pub fn open_cached_only(path: &Path, opts: &BestSourceOptions) -> Result<Self, MediaError> {
        let (cache_mode, cache_path) = opts.cache.mode_and_path();
        let args = OpenArgs {
            path,
            track: opts.track,
            threads: opts.threads,
            cache_mode,
            cache_path,
        };
        let raw = RawBsAudio::open_cached(&args)?;
        Self::from_raw(raw)
    }

    fn from_raw(mut raw: RawBsAudio) -> Result<Self, MediaError> {
        let flag = Arc::new(AtomicBool::new(false));
        raw.set_cancel(Arc::clone(&flag));
        let p = raw.props();
        let info = AudioInfo {
            track: p.track,
            sample_rate: u32::try_from(p.sample_rate).map_err(|_| MediaError::InvalidMetadata)?,
            channels: u32::try_from(p.channels).map_err(|_| MediaError::InvalidMetadata)?,
            bits_per_sample: u32::try_from(p.bits_per_sample)
                .map_err(|_| MediaError::InvalidMetadata)?,
            bytes_per_sample: u32::try_from(p.bytes_per_sample)
                .map_err(|_| MediaError::InvalidMetadata)?,
            is_float: p.is_float != 0,
            num_samples: u64::try_from(p.num_samples).map_err(|_| MediaError::InvalidMetadata)?,
            start_time_s: p.start_time,
            channel_layout: p.channel_layout,
            downmix_info: crate::AudioDownmixInfo::from_ffmpeg_props(
                p.has_downmix_info != 0,
                p.center_mix_level,
                p.surround_mix_level,
                p.lfe_mix_level,
            ),
        };
        if info.sample_rate == 0 || info.channels == 0 || info.bytes_per_sample == 0 {
            return Err(MediaError::InvalidMetadata);
        }
        Ok(Self {
            raw,
            info,
            cancel: flag,
        })
    }

    /// Flag that abandons an in-flight decode when set from another thread.
    #[must_use]
    pub fn cancel_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancel)
    }
}

impl AudioProvider for BestSourceAudio {
    fn kind(&self) -> ProviderKind {
        ProviderKind::BestSource
    }

    fn audio_info(&self) -> &AudioInfo {
        &self.info
    }

    fn samples_into(
        &mut self,
        start: u64,
        count: usize,
        out: &mut Vec<u8>,
    ) -> Result<(), MediaError> {
        let frame_bytes = self.info.frame_bytes();
        let bytes = count
            .checked_mul(frame_bytes)
            .ok_or(MediaError::InvalidMetadata)?;
        out.resize(bytes, 0);
        if count == 0 {
            return Ok(());
        }
        let s = i64::try_from(start).map_err(|_| MediaError::InvalidMetadata)?;
        let c = i64::try_from(count).map_err(|_| MediaError::InvalidMetadata)?;
        self.raw.packed(out, s, c, frame_bytes)
    }
}

/// Media type of every stream in `path` (`0` video, `1` audio, `3` subtitle, ... as in `FFmpeg`).
pub fn track_types(path: &Path) -> Result<Vec<i32>, MediaError> {
    raw::track_types(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duration_ms_to_ns_handles_non_finite_negative_and_overflow() {
        assert_eq!(duration_ms_to_ns(f64::NAN), 0);
        assert_eq!(duration_ms_to_ns(f64::INFINITY), 0);
        assert_eq!(duration_ms_to_ns(f64::NEG_INFINITY), 0);
        assert_eq!(duration_ms_to_ns(-5.0), 0);
        assert_eq!(duration_ms_to_ns(0.0), 0);
        assert_eq!(duration_ms_to_ns(12.5), 12_500_000);
        assert_eq!(duration_ms_to_ns(1e30), i64::MAX);
    }

    #[test]
    fn bestsource_duration_rejects_non_positive_time_base_num() {
        // Non-positive time_base_num falls back to last_ms + 1 frame duration.
        let dur = compute_bestsource_duration_ms(0, 1000, 5000, 0, 1000, 25.0);
        assert!((dur - 1040.0).abs() < 1e-6);
        let dur_neg = compute_bestsource_duration_ms(0, 1000, 5000, -1000, 1000, 25.0);
        assert!((dur_neg - 1040.0).abs() < 1e-6);
        let dur_ok = compute_bestsource_duration_ms(100, 1000, 5000, 1000, 1000, 25.0);
        assert!((dur_ok - 5100.0).abs() < 1e-6);
    }

    #[test]
    fn planar_layout_rejects_overflow() {
        let ok = compute_planar_layout([(1920, 1080), (960, 540), (960, 540)], 2).unwrap();
        assert_eq!(ok.0, [3840, 1920, 1920]);
        assert_eq!(ok.1, [3840 * 1080, 1920 * 540, 1920 * 540]);
        assert!(matches!(
            compute_planar_layout([(u32::MAX, u32::MAX), (0, 0), (0, 0)], usize::MAX),
            Err(MediaError::InvalidMetadata)
        ));
    }

    #[test]
    fn planar_format_sizes_high_bit_depth_and_float_samples_without_overflow() {
        let mut props = bestsource_sys::bs_video_props {
            color_family: 2,
            bits: 32,
            ..Default::default()
        };
        let fmt32 = planar_format(&props, 64, 32).expect("32-bit planar must succeed");
        assert_eq!(fmt32.bytes_per_sample, 4);
        let (strides, lens) =
            compute_planar_layout(fmt32.plane_dims, fmt32.bytes_per_sample).unwrap();
        assert_eq!(strides, [256, 256, 256]);
        assert_eq!(lens, [256 * 32; 3]);

        props.bits = 64;
        assert_eq!(planar_format(&props, 16, 16).unwrap().bytes_per_sample, 8);

        props.bits = 0;
        assert!(matches!(
            planar_format(&props, 16, 16),
            Err(MediaError::InvalidMetadata)
        ));
        props.bits = 65;
        assert!(matches!(
            planar_format(&props, 16, 16),
            Err(MediaError::InvalidMetadata)
        ));
    }

    #[test]
    fn plan_d3d11_seek_detects_sequential_and_nearest_keyframe() {
        let kfs = [0, 48, 120, 240];
        let p0 = plan_d3d11_seek(&kfs, None, 135);
        assert!(!p0.is_sequential);
        assert_eq!(p0.nearest_keyframe, 120);
        assert_eq!(p0.gop_offset, 15);
        let p1 = plan_d3d11_seek(&kfs, Some(135), 136);
        assert!(p1.is_sequential);
        assert_eq!(p1.nearest_keyframe, 120);
    }

    #[test]
    fn w14_p1_bestsource_constant_pts_and_zero_fps_fall_back_to_24000_1001_cfr() {
        let props = bestsource_sys::bs_video_props {
            width: 640,
            height: 360,
            num_frames: 5,
            fps_num: 0,
            fps_den: 0,
            time_base_num: 1,
            time_base_den: 1000,
            duration: 0,
            ..Default::default()
        };
        let pts = [i64::MIN; 5];
        let key = [1u8, 0, 0, 0, 0];
        let (info, tmap) = build_bestsource_timeline(&props, 640, 360, &pts, &key).unwrap();
        assert_eq!((info.fps_num, info.fps_den), (24_000, 1_001));
        assert_eq!(info.frame_pts_ms, vec![0, 42, 83, 125, 167]);
        assert!(tmap.pts_ns.windows(2).all(|w| w[1] > w[0]));
    }

    #[test]
    fn h13_07_bestsource_selected_track_reports_open_stream_index() {
        let ffmpeg = std::env::var_os("HLOUIS_FFMPEG")
            .map(PathBuf::from)
            .filter(|p| p.is_file())
            .or_else(|| {
                let native = std::env::var("HLOUIS_NATIVE_DIR").map_or_else(
                    |_| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.native"),
                    PathBuf::from,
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
            "hlouis-w17-bs-track-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let clip = dir.join("multi_video.mkv");
        let status = std::process::Command::new(&ffmpeg)
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=red:s=32x32:r=24:d=0.1",
                "-f",
                "lavfi",
                "-i",
                "color=c=blue:s=32x32:r=24:d=0.1",
                "-map",
                "0:v",
                "-map",
                "1:v",
                "-c:v",
                "ffv1",
            ])
            .arg(&clip)
            .status()
            .expect("run ffmpeg");
        assert!(status.success(), "ffmpeg failed generating clip");
        let cancel = AtomicBool::new(false);
        let opts = BestSourceOptions {
            track: 1,
            threads: 1,
            cache: IndexCache::Disabled,
        };
        let provider = BestSourceProvider::open_with_progress(&clip, &opts, &cancel, |_, _| {})
            .expect("open track 1");
        assert_eq!(provider.selected_track(), Some(1));
        drop(provider);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
