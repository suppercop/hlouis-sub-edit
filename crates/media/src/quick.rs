//! Index-free video for an instant first frame (plain libavformat/libavcodec through
//! `BestSource`'s decoder), with progressive frame-exact seeking as the shared partial index
//! grows in the background.

use crate::ffi::bestsource::{PartialIndex, RawBsQuick};
use crate::provider::{ProviderKind, VideoProvider};
use crate::{MediaError, VideoFrameProps, VideoInfo, VideoStreamMetadata, pts_to_ms_rounded};
use std::path::Path;

/// Approximate, index-free video provider that upgrades frame-by-frame to exact seeking as a
/// shared [`PartialIndex`] fills.
pub struct QuickVideo {
    raw: RawBsQuick,
    info: VideoInfo,
    tb_num_ms: i64,
    tb_den: i64,
    pts_origin: i64,
    partial: Option<PartialIndex>,
    packet_map: Option<keyframes::FrameTimeMap>,
    stream_meta: VideoStreamMetadata,
    last_pts_ns: Option<i64>,
    last_hardware_frame: Option<usize>,
    keyframe_preview: bool,
}

/// Caps pre-allocated synthetic timeline entries in [`QuickVideo`] (`~16 MiB` at `8` bytes/entry)
/// so corrupt container `Duration` / `FPS` headers never allocate >80 GiB.
pub const MAX_QUICK_FRAMES: usize = 2_000_000;

pub(crate) fn validate_quick_props(
    p: &bestsource_sys::bs_quick_props,
) -> Result<(u32, u32, f64, f64, usize), MediaError> {
    let width = u32::try_from(p.width).map_err(|_| MediaError::InvalidMetadata)?;
    let height = u32::try_from(p.height).map_err(|_| MediaError::InvalidMetadata)?;
    let _ = crate::checked_rgba_frame_bytes(width, height)?;
    if p.fps_num <= 0 || p.fps_den <= 0 || p.time_base_num <= 0 || p.time_base_den <= 0 {
        return Err(MediaError::InvalidMetadata);
    }
    let fps_num = i64::from(p.fps_num);
    let fps_den = i64::from(p.fps_den);
    let fps = fps_num as f64 / fps_den as f64;
    if !fps.is_finite() || fps <= 0.0 {
        return Err(MediaError::InvalidMetadata);
    }
    let tb_num_ms = i64::from(p.time_base_num) * 1000;
    let tb_den = i64::from(p.time_base_den);
    let raw_duration_ms = if p.duration > 0 {
        let d = p.duration as f64 * tb_num_ms as f64 / tb_den as f64;
        if d.is_finite() && d > 0.0 { d } else { 0.0 }
    } else {
        0.0
    };
    let estimate = if p.num_frames_estimate > 0 {
        p.num_frames_estimate
    } else if raw_duration_ms > 0.0 {
        // Truncation is intended: whole frames that fit in the duration.
        #[allow(clippy::cast_possible_truncation)]
        let n = (raw_duration_ms * fps / 1000.0)
            .floor()
            .clamp(0.0, i64::MAX as f64) as i64;
        n
    } else {
        0
    };
    let num_frames = usize::try_from(estimate.max(1))
        .unwrap_or(MAX_QUICK_FRAMES)
        .min(MAX_QUICK_FRAMES);
    let duration_ms = if raw_duration_ms > 0.0 {
        raw_duration_ms
    } else {
        num_frames as f64 * 1000.0 / fps
    };
    Ok((width, height, fps, duration_ms, num_frames))
}

impl QuickVideo {
    /// Opens a specific `track` stream index (or negative relative track) without indexing.
    pub fn open_track(path: &Path, track: i32, threads: i32) -> Result<Self, MediaError> {
        Self::open_with_partial(path, track, threads, None)
    }

    /// Opens `path` and decodes frame 0 (no indexing). `track < 0` = n-th video track.
    pub fn open(path: &Path, track: i32, threads: i32) -> Result<Self, MediaError> {
        Self::open_with_partial(path, track, threads, None)
    }

    /// Opens `path` attached to a shared [`PartialIndex`] for progressive exact seeking.
    pub fn open_with_partial(
        path: &Path,
        track: i32,
        threads: i32,
        partial: Option<PartialIndex>,
    ) -> Result<Self, MediaError> {
        let mut raw = RawBsQuick::open(path, track, threads)?;
        if let Some(p) = partial.as_ref() {
            raw.set_partial_index(Some(p));
        }
        let p = raw.props();
        let (width, height, fps, duration_ms, num_frames) = validate_quick_props(&p)?;
        let fps_num = i64::from(p.fps_num);
        let fps_den = i64::from(p.fps_den);
        let tb_num_ms = i64::from(p.time_base_num) * 1000;
        let tb_den = i64::from(p.time_base_den);
        let mut pts_origin = p.pts_origin.max(0);
        if p.first_pts != i64::MIN && p.first_pts > pts_origin {
            pts_origin = p.first_pts;
        }
        let first_norm = if p.first_pts == i64::MIN || pts_origin == 0 {
            p.first_pts
        } else {
            p.first_pts.saturating_sub(pts_origin)
        };
        let first_ms = pts_to_ms_rounded(first_norm, tb_num_ms, tb_den);
        let frame_pts_ms = crate::build_cfr_pts_ms(num_frames, first_ms, fps_num, fps_den)?;
        let stream_meta = VideoStreamMetadata::from_quick_props(&p);
        Ok(Self {
            raw,
            info: VideoInfo {
                width,
                height,
                num_frames,
                fps_num,
                fps_den,
                fps,
                duration_ms,
                keyframes: Vec::new(),
                frame_pts_ms,
                sar_num: u32::try_from(p.sar_num).unwrap_or(0),
                sar_den: u32::try_from(p.sar_den).unwrap_or(0),
                source: crate::SourceVideoMetadata {
                    // Initial PTS are synthetic; a packet scan is still provisional.
                    verified_cfr: None,
                    rotation_deg: p.rotation_deg,
                    colorspace: p.colorspace,
                    color_range: p.color_range,
                },
            },
            tb_num_ms,
            tb_den,
            pts_origin,
            partial,
            packet_map: None,
            stream_meta,
            last_pts_ns: None,
            last_hardware_frame: None,
            keyframe_preview: false,
        })
    }

    /// Stream-level colorimetry, HDR, interlacing, and rotation metadata.
    #[must_use]
    pub const fn stream_metadata(&self) -> VideoStreamMetadata {
        self.stream_meta
    }

    /// Metadata extracted from the most recently decoded frame.
    #[must_use]
    pub fn last_frame_props(&self) -> VideoFrameProps {
        VideoFrameProps::from_raw(&self.raw.last_frame_props())
    }

    /// Decodes frame `frame_index` to RGBA8 with optional software HDR LUT tone-mapping.
    pub fn decode_frame_rgba_with_options(
        &mut self,
        frame_index: usize,
        out_rgba: &mut Vec<u8>,
        tone_map_hdr: bool,
    ) -> Result<i64, MediaError> {
        if frame_index >= self.info.num_frames {
            return Err(MediaError::FrameOutOfRange {
                frame: frame_index,
                total: self.info.num_frames,
            });
        }
        let total = crate::checked_rgba_frame_bytes(self.info.width, self.info.height)?;
        crate::try_reserve_and_zero_rgba(out_rgba, total)?;
        let n = i64::try_from(frame_index).map_err(|_| MediaError::InvalidMetadata)?;
        let pts = self.raw.frame_rgba_opt(
            n,
            out_rgba,
            self.info.width,
            self.info.height,
            tone_map_hdr,
        )?;
        self.last_hardware_frame = None;
        let props = self.raw.props();
        let norm_pts = if pts == i64::MIN || self.pts_origin == 0 {
            pts
        } else {
            pts.saturating_sub(self.pts_origin)
        };
        let ns = crate::timestamp_ns(norm_pts, props.time_base_num, props.time_base_den);
        self.last_pts_ns = (ns != i64::MIN).then_some(ns);
        Ok(pts_to_ms_rounded(norm_pts, self.tb_num_ms, self.tb_den))
    }

    /// Replaces or detaches the shared [`PartialIndex`].
    pub fn set_partial_index(&mut self, partial: Option<PartialIndex>) {
        self.raw.set_partial_index(partial.as_ref());
        self.partial = partial;
    }

    /// Number of frames indexed so far in the attached partial index (0 when detached).
    #[must_use]
    pub fn indexed_frames(&self) -> usize {
        self.partial.as_ref().map_or(0, PartialIndex::len)
    }
}

impl VideoProvider for QuickVideo {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Quick
    }

    fn presentation_ns(&self, frame: usize) -> Option<i64> {
        if self.last_hardware_frame.is_some() {
            return self.packet_map.as_ref()?.pts_ns.get(frame).copied();
        }
        self.last_pts_ns
    }
    fn selected_track(&self) -> Option<i32> {
        Some(self.raw.props().track)
    }
    fn enable_keyframe_preview(&mut self) -> Result<(), MediaError> {
        self.raw.enable_keyframe_preview()?;
        self.keyframe_preview = true;
        Ok(())
    }
    fn time_map(&self) -> Option<&keyframes::FrameTimeMap> {
        self.packet_map.as_ref()
    }
    fn apply_packet_map(
        &mut self,
        mut map: keyframes::FrameTimeMap,
        raw_pts: &[i64],
        time_base: (i32, i32),
    ) -> Result<bool, MediaError> {
        if (i64::from(time_base.0) * 1000, i64::from(time_base.1)) != (self.tb_num_ms, self.tb_den)
        {
            return Err(MediaError::InvalidMetadata);
        }
        let keys: Vec<_> = map
            .keyframes
            .iter()
            .map(|&k| i64::try_from(k).map_err(|_| MediaError::InvalidMetadata))
            .collect::<Result<_, _>>()?;
        let partial = PartialIndex::new()?;
        partial.replace(raw_pts, &keys)?;
        self.set_partial_index(Some(partial));
        let raw_first = raw_pts.iter().copied().find(|&t| t != i64::MIN);
        let origin = self
            .pts_origin
            .max(raw_first.filter(|&t| t > 0).unwrap_or(0))
            .max(0);
        self.pts_origin = origin;
        self.info.num_frames = raw_pts.len();
        self.info.frame_pts_ms = raw_pts
            .iter()
            .map(|&t| {
                let norm = if t == i64::MIN || origin == 0 {
                    t
                } else {
                    t.saturating_sub(origin)
                };
                pts_to_ms_rounded(norm, self.tb_num_ms, self.tb_den)
            })
            .collect();
        crate::sanitize_frame_pts_ms(
            &mut self.info.frame_pts_ms,
            self.info.fps_num,
            self.info.fps_den,
        );
        if origin != 0 {
            map.pts_ns = raw_pts
                .iter()
                .map(|&t| {
                    let norm = if t == i64::MIN {
                        t
                    } else {
                        t.saturating_sub(origin)
                    };
                    crate::timestamp_ns(norm, time_base.0, time_base.1)
                })
                .collect();
        }
        self.info.duration_ms = map.duration_ns as f64 / 1_000_000.0;
        self.info.keyframes.clone_from(&map.keyframes);
        self.last_hardware_frame = None;
        self.packet_map = Some(map);
        Ok(true)
    }
    fn is_frame_exact(&self) -> bool {
        self.packet_map.is_some()
    }

    fn is_frame_exact_at(&self, frame: usize) -> bool {
        frame < self.info.num_frames
            && (self.packet_map.is_some() || self.decoded_frame_exact(frame))
    }

    fn decoded_frame_exact(&self, frame: usize) -> bool {
        if let Some(last) = self.last_hardware_frame {
            return frame == last;
        }
        if self.keyframe_preview {
            self.raw.last_exact(frame)
        } else {
            self.partial.as_ref().is_some_and(|p| p.is_exact_at(frame))
        }
    }

    fn decode_d3d11(
        &mut self,
        frame_index: usize,
    ) -> Result<Option<crate::bestsource::DisplayFrame<'_>>, MediaError> {
        if self.packet_map.is_none() {
            return Ok(None);
        }
        let pts_ms =
            *self
                .info
                .frame_pts_ms
                .get(frame_index)
                .ok_or(MediaError::FrameOutOfRange {
                    frame: frame_index,
                    total: self.info.num_frames,
                })?;
        let n = i64::try_from(frame_index).map_err(|_| MediaError::InvalidMetadata)?;
        let display = self.raw.frame_d3d11(n, pts_ms)?;
        if display.is_some() {
            self.last_hardware_frame = Some(frame_index);
        }
        Ok(display)
    }

    fn decode_d3d11_owned(
        &mut self,
        frame_index: usize,
    ) -> Result<Option<crate::bestsource::OwnedDisplayFrame>, MediaError> {
        if self.packet_map.is_none() {
            return Ok(None);
        }
        let pts_ms =
            *self
                .info
                .frame_pts_ms
                .get(frame_index)
                .ok_or(MediaError::FrameOutOfRange {
                    frame: frame_index,
                    total: self.info.num_frames,
                })?;
        let n = i64::try_from(frame_index).map_err(|_| MediaError::InvalidMetadata)?;
        let display = self.raw.frame_d3d11_owned(n, pts_ms)?;
        if display.is_some() {
            self.last_hardware_frame = Some(frame_index);
        }
        Ok(display)
    }

    fn info(&self) -> &VideoInfo {
        &self.info
    }

    fn stream_metadata(&self) -> VideoStreamMetadata {
        self.stream_meta
    }

    fn last_frame_props(&self) -> VideoFrameProps {
        QuickVideo::last_frame_props(self)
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

    fn next_keyframe(&self, current: usize) -> Option<usize> {
        self.partial
            .as_ref()
            .and_then(|p| p.next_keyframe(current))
            .filter(|&kf| kf < self.info.num_frames)
    }

    fn prev_keyframe(&self, current: usize) -> Option<usize> {
        self.partial
            .as_ref()
            .and_then(|p| p.prev_keyframe(current))
            .filter(|&kf| kf < self.info.num_frames)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bestsource_sys::bs_quick_props;

    fn valid_props() -> bs_quick_props {
        bs_quick_props {
            track: 0,
            width: 1920,
            height: 1080,
            num_frames_estimate: 240,
            fps_num: 24000,
            fps_den: 1001,
            time_base_num: 1,
            time_base_den: 1000,
            first_pts: 0,
            duration: 10_010,
            sar_num: 1,
            sar_den: 1,
            ..Default::default()
        }
    }

    #[test]
    fn quick_props_rejects_non_positive_time_base_num_and_fps() {
        assert!(validate_quick_props(&valid_props()).is_ok());
        let mut bad_tb = valid_props();
        bad_tb.time_base_num = 0;
        assert!(matches!(
            validate_quick_props(&bad_tb),
            Err(MediaError::InvalidMetadata)
        ));
        bad_tb.time_base_num = -1;
        assert!(matches!(
            validate_quick_props(&bad_tb),
            Err(MediaError::InvalidMetadata)
        ));
        let mut bad_fps = valid_props();
        bad_fps.fps_num = 0;
        assert!(matches!(
            validate_quick_props(&bad_fps),
            Err(MediaError::InvalidMetadata)
        ));
    }

    #[test]
    fn w14_p0_quick_rejects_65535_frame_bytes_and_caps_huge_duration_without_oom() {
        let mut oom_frame = valid_props();
        oom_frame.width = 65_535;
        oom_frame.height = 65_535;
        assert!(matches!(
            validate_quick_props(&oom_frame),
            Err(MediaError::InvalidMetadata)
        ));

        let mut huge = valid_props();
        huge.num_frames_estimate = 0;
        huge.duration = 1_000_000_000_000_000;
        huge.fps_num = 1_000_000;
        huge.fps_den = 1;
        let (_, _, _, _, num_frames) = validate_quick_props(&huge).unwrap();
        assert_eq!(num_frames, MAX_QUICK_FRAMES);

        // Verify CFR timeline builder does not overflow at `i64::MAX` base PTS.
        let cfr = crate::build_cfr_pts_ms(16, i64::MAX - 10, 24_000, 1_001).unwrap();
        assert_eq!(cfr.len(), 16);
        assert_eq!(cfr[15], i64::MAX);
    }
}
