//! [`NativeVideo`]: asynchronous `VideoProvider` over the background video worker
//! (`BestSource` with instant fast-open, FFMS2 fallback, libass compositing).

use crate::gpu_preview::GpuPreview;
use crate::hdr_surface::HdrSurface;
use crate::video_player::{PlaybackDrive, PlayerCmd, PlayerEvent, ReadyFrame, VideoPlayerHandle};
use app_core::media::{MediaEvent, VideoMeta, VideoProvider, VideoTechDetails};
use app_core::transport::timecodes_for;
use keyframes::Timecodes;
use media::{IndexPhase, VideoInfo};
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

/// Progress of the shared exact audio index so the audio decoder knows when it may open it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateState {
    Pending,
    Ready,
    Failed(String),
}

/// Hand-off between the audio index worker and the audio decoder of the same file.
#[derive(Debug, Default)]
pub struct AudioGate(Mutex<Option<GateState>>);

impl AudioGate {
    fn set(&self, s: GateState) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(s);
    }
    /// Current state (`Pending` until the worker reports).
    #[must_use]
    pub fn state(&self) -> GateState {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .unwrap_or(GateState::Pending)
    }
}

/// Frame source + libass compositor running on a background worker thread.
pub struct NativeVideo {
    handle: VideoPlayerHandle,
    gate: Arc<AudioGate>,
    width: u32,
    height: u32,
    frame_count: u32,
    timecodes: Timecodes,
    keyframes: Vec<u32>,
    latest: Option<ReadyFrame>,
    gpu: Option<GpuPreview>,
    hdr_surface: Option<HdrSurface>,
    display_rotation_deg: i32,
    hdr_mode: settings::HdrDisplayMode,
    deinterlace_mode: settings::DeinterlaceMode,
    revision: u64,
    frame_request: u64,
    min_accepted_request: u64,
    playing: bool,
    last_pct: i64,
    last_ass_error: Option<String>,
    subtitle_epoch: Option<u64>,
    playback_snapshot: bool,
    video_path: std::path::PathBuf,
    track: i32,
    index_cache_max_mb: u64,
}

fn meta_from(info: &VideoInfo) -> Option<VideoMeta> {
    let tc = timecodes_for(
        &info.frame_pts_ms,
        u64::try_from(info.fps_num).unwrap_or(24_000),
        u64::try_from(info.fps_den).unwrap_or(1_001),
    )?;
    let keyframes: Vec<u32> = info
        .keyframes
        .iter()
        .filter_map(|&k| u32::try_from(k).ok())
        .collect();
    let frame_count = u32::try_from(info.num_frames).ok()?;
    Some(VideoMeta {
        width: info.width,
        height: info.height,
        frame_count,
        timecodes: tc,
        keyframes,
        sar: info.sar(),
    })
}

impl NativeVideo {
    /// Starts opening `path`; returns immediately.
    pub fn open(
        path: &Path,
        ctx: &egui::Context,
        ass_text: String,
        gate: Arc<AudioGate>,
    ) -> Result<Self, String> {
        Self::open_with_gpu(path, ctx, ass_text, gate, None, false, (false, 2_048))
    }

    pub(crate) fn open_with_gpu(
        path: &Path,
        ctx: &egui::Context,
        ass_text: String,
        gate: Arc<AudioGate>,
        gpu: Option<egui_wgpu::RenderState>,
        instant_open: bool,
        index_preferences: (bool, u64),
    ) -> Result<Self, String> {
        Self::open_track_with_gpu(
            path,
            -1,
            ctx,
            ass_text,
            gate,
            gpu,
            instant_open,
            index_preferences,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn open_track_with_gpu(
        path: &Path,
        track: i32,
        ctx: &egui::Context,
        ass_text: String,
        gate: Arc<AudioGate>,
        gpu: Option<egui_wgpu::RenderState>,
        instant_open: bool,
        index_preferences: (bool, u64),
    ) -> Result<Self, String> {
        let has_gpu = gpu.is_some();
        // Start the worker (cached index open + libass init + frame 0 decode) before compiling
        // the wgpu YUV pipeline so GPU pipeline setup overlaps with file and index I/O.
        let handle = VideoPlayerHandle::spawn_inner(
            ass_text,
            index_preferences.0,
            index_preferences.1,
            ctx.clone(),
            has_gpu,
            instant_open,
            PlaybackDrive::Transport,
        )
        .map_err(|e| e.to_string())?;
        handle.open_video_track(path.to_path_buf(), track)?;
        let hdr_surface = gpu.clone().map(HdrSurface::new);
        let gpu = gpu
            .map(|state| GpuPreview::new(state, ctx.clone()))
            .transpose()
            .map_err(|e| format!("could not start GPU preview: {e}"))?;
        let timecodes =
            Timecodes::from_cfr(24_000, 1_001).map_err(|e| format!("timecodes: {e}"))?;
        Ok(Self {
            handle,
            gate,
            width: 0,
            height: 0,
            frame_count: 0,
            timecodes,
            keyframes: Vec::new(),
            latest: None,
            gpu,
            hdr_surface,
            display_rotation_deg: 0,
            hdr_mode: settings::HdrDisplayMode::Auto,
            deinterlace_mode: settings::DeinterlaceMode::Auto,
            revision: 0,
            frame_request: 0,
            min_accepted_request: 0,
            playing: false,
            last_pct: -100,
            last_ass_error: None,
            subtitle_epoch: None,
            playback_snapshot: false,
            video_path: path.to_path_buf(),
            track,
            index_cache_max_mb: index_preferences.1,
        })
    }

    fn adopt_frame(&mut self, frame: ReadyFrame) {
        if let Some(buffer) = self.latest.replace(frame).and_then(ReadyFrame::into_buffer) {
            self.handle.recycle_buffer(buffer);
        }
        self.revision += 1;
    }

    fn recycle_frame(&self, frame: ReadyFrame) {
        if let Some(buffer) = frame.into_buffer() {
            self.handle.recycle_buffer(buffer);
        }
    }

    fn finish_frame(&mut self, frame: ReadyFrame, show: bool) {
        self.handle.release_frame_slots(1);
        if show {
            self.adopt_frame(frame);
        } else {
            self.recycle_frame(frame);
        }
    }

    fn invalidate_gpu_frames(&mut self, hide: bool) {
        if let Some(frame) = self.gpu.as_mut().and_then(|gpu| gpu.invalidate(hide)) {
            self.finish_frame(frame, false);
        }
    }

    fn queue_frame(&mut self, frame: ReadyFrame) {
        if frame.request < self.min_accepted_request
            || self
                .latest
                .as_ref()
                .is_some_and(|cur| frame.request < cur.request)
        {
            self.finish_frame(frame, false);
        } else if frame.yuv.is_some()
            && let Some(gpu) = &mut self.gpu
        {
            if let Some((frame, current)) = gpu.submit(frame) {
                self.finish_frame(frame, current);
            }
        } else {
            self.invalidate_gpu_frames(true);
            self.finish_frame(frame, true);
        }
    }

    fn adopt_uploaded_frame(&mut self) {
        if let Some((frame, current)) = self
            .gpu
            .as_mut()
            .and_then(|gpu| gpu.take_completed(self.min_accepted_request))
        {
            let show = current
                && self
                    .latest
                    .as_ref()
                    .is_none_or(|cur| frame.request >= cur.request);
            self.finish_frame(frame, show);
        }
    }

    fn send_frame_request(&mut self, target: u32, is_playback_tick: bool, worker_playback: bool) {
        let request = self.frame_request.wrapping_add(1);
        if self
            .handle
            .send(PlayerCmd::RequestFrame {
                target: target as usize,
                playback: worker_playback,
                request,
            })
            .is_ok()
        {
            self.frame_request = request;
            // Only explicit seeks advance the discontinuity floor and invalidate in-flight GPU
            // uploads; continuous playback clock ticks must let in-flight uploads be adopted.
            if !is_playback_tick {
                self.min_accepted_request = request;
                self.invalidate_gpu_frames(false);
            }
        }
    }

    fn report_exact_indexing(
        &mut self,
        phase: IndexPhase,
        fraction: f32,
        eta_secs: Option<u64>,
        out: &mut Vec<MediaEvent>,
    ) {
        #[allow(clippy::cast_possible_truncation)]
        let pct = (fraction * 100.0) as i64;
        if pct - self.last_pct >= 5 || pct < self.last_pct {
            self.last_pct = pct;
            let what = match phase {
                IndexPhase::Video => "video",
                IndexPhase::Audio => "audio",
            };
            let eta = eta_secs.map_or(String::new(), |s| format!(", ETA {s} s"));
            out.push(MediaEvent::Status(format!(
                "Frame-exact {what} index {pct}%{eta}"
            )));
        }
    }

    fn adopt(&mut self, info: &VideoInfo) -> Option<VideoMeta> {
        let meta = meta_from(info)?;
        self.width = meta.width;
        self.height = meta.height;
        self.frame_count = meta.frame_count;
        self.timecodes = meta.timecodes.clone();
        self.keyframes.clone_from(&meta.keyframes);
        Some(meta)
    }

    fn refine(
        &mut self,
        info: &VideoInfo,
        position: Option<(i64, u32)>,
        verified: bool,
        out: &mut Vec<MediaEvent>,
    ) {
        if let Some(meta) = self.adopt(info) {
            self.invalidate_gpu_frames(false);
            // Keep the existing pixels while the decoder confirms the frame on the new timeline.
            if let Some(frame) = &mut self.latest {
                frame.exact = false;
            }
            out.push(MediaEvent::VideoRefined {
                meta,
                position,
                verified,
            });
        }
    }

    fn handle_player_event(
        &mut self,
        evt: PlayerEvent,
        events: &mut std::iter::Peekable<std::vec::IntoIter<PlayerEvent>>,
        out: &mut Vec<MediaEvent>,
    ) {
        match evt {
            PlayerEvent::IndexingProgress { current, total } => {
                if total > 0 {
                    let pct = current * 100 / total;
                    if pct - self.last_pct >= 5 {
                        self.last_pct = pct;
                        out.push(MediaEvent::Status(format!("Indexing video {pct}%")));
                    }
                }
            }
            PlayerEvent::IndexingCancelled => {
                out.push(MediaEvent::Status("Video open cancelled".to_owned()));
            }
            PlayerEvent::VideoReady { info, file_name } => {
                if let Some(meta) = self.adopt(&info) {
                    out.push(MediaEvent::Status(format!("Opened {file_name}")));
                    out.push(MediaEvent::VideoReady(meta));
                } else {
                    out.push(MediaEvent::Error(format!(
                        "{file_name}: the video reports invalid timing information"
                    )));
                }
            }
            PlayerEvent::VideoTracks {
                entries,
                active_stream_index,
            } => {
                out.push(MediaEvent::VideoTracks {
                    entries,
                    active_stream_index,
                });
            }
            PlayerEvent::VideoDisplayRotation(deg) => {
                self.display_rotation_deg = deg;
                out.push(MediaEvent::VideoDisplayRotation(deg));
            }
            PlayerEvent::PacketReady { info, position } => {
                self.refine(&info, Some(position), false, out);
            }
            PlayerEvent::VerifiedFrameNumbersChanged => {
                out.push(MediaEvent::VideoFrameNumbersChanged);
            }
            PlayerEvent::ExactReady {
                info,
                position,
                timeline_unchanged,
            } => {
                if timeline_unchanged {
                    out.push(MediaEvent::VideoVerified);
                } else {
                    self.refine(&info, position, true, out);
                }
            }
            PlayerEvent::ExactIndexing {
                phase,
                fraction,
                eta_secs,
            } => {
                self.report_exact_indexing(phase, fraction, eta_secs, out);
            }
            PlayerEvent::ExactAudioReady => self.gate.set(GateState::Ready),
            PlayerEvent::ExactAudioFailed(msg) => {
                self.gate.set(GateState::Failed(msg.clone()));
                out.push(MediaEvent::Error(format!("Audio index failed: {msg}")));
            }
            PlayerEvent::ExactIndexFailed(msg) => {
                out.push(MediaEvent::VideoVerificationFailed(msg));
            }
            PlayerEvent::HardwareFallback(reason) => {
                out.push(MediaEvent::HardwareFallback(reason));
            }
            PlayerEvent::ProviderNotice(msg) => out.push(MediaEvent::Status(msg)),
            PlayerEvent::PreindexStatus(progress) => {
                if let Some(error) = progress.and_then(|progress| progress.last_error) {
                    out.push(MediaEvent::Status(error));
                }
            }
            PlayerEvent::PlaybackEnded => {}
            PlayerEvent::Frame(frame) => {
                if let Some(PlayerEvent::PacketReady { info, position }) =
                    events.next_if(|event| matches!(event, PlayerEvent::PacketReady { .. }))
                {
                    self.refine(&info, Some(position), false, out);
                }
                if matches!(events.peek(), Some(PlayerEvent::Frame(next)) if next.request >= frame.request)
                {
                    self.finish_frame(frame, false);
                } else {
                    self.queue_frame(frame);
                }
            }
            PlayerEvent::AssError(e) => {
                if self.last_ass_error.as_deref() != Some(e.as_str()) {
                    out.push(MediaEvent::Error(format!("Subtitle rendering: {e}")));
                    self.last_ass_error = Some(e);
                }
            }
            PlayerEvent::Error(e) => out.push(MediaEvent::Error(e)),
        }
    }
}

impl VideoProvider for NativeVideo {
    fn width(&self) -> u32 {
        self.width
    }
    fn height(&self) -> u32 {
        self.height
    }
    fn frame_count(&self) -> u32 {
        self.frame_count
    }
    fn timecodes(&self) -> &Timecodes {
        &self.timecodes
    }
    fn keyframes(&self) -> &[u32] {
        &self.keyframes
    }
    fn frame_rgba(&self, _frame: u32) -> Option<&[u8]> {
        self.latest
            .as_ref()
            .filter(|frame| frame.yuv.is_none())
            .map(ReadyFrame::software_rgba)
    }
    fn frame_image(&self, _frame: u32) -> Option<&Arc<egui::ColorImage>> {
        self.latest.as_ref()?.preview_image.as_ref()
    }
    fn presented_frame(&self) -> Option<u32> {
        u32::try_from(self.latest.as_ref()?.frame_index).ok()
    }
    fn presented_frame_exact(&self, frame: u32) -> bool {
        self.latest
            .as_ref()
            .is_some_and(|f| f.exact && f.frame_index == frame as usize)
    }
    fn note_activity(&mut self) {
        self.handle.note_activity();
    }
    fn set_playing(&mut self, playing: bool) {
        if self.playing != playing && self.handle.send(PlayerCmd::SetPlaying(playing)).is_ok() {
            self.playing = playing;
        }
    }
    fn frame_texture(&self, _frame: u32) -> Option<egui::TextureId> {
        self.latest.as_ref()?.yuv.as_ref()?;
        self.gpu.as_ref()?.visible
    }

    fn revision(&self, _frame: u32) -> u64 {
        self.revision
    }
    fn request_frame(&mut self, frame: u32) {
        self.send_frame_request(frame, false, false);
    }
    fn request_playback_frame(&mut self, frame: u32) {
        self.send_frame_request(frame, true, self.gpu.is_some());
    }
    fn set_subtitles(&mut self, ass_text: String) {
        if self.handle.queue_ass_memory(ass_text).is_ok() {
            self.playback_snapshot = false;
        }
    }
    fn set_subtitles_with_epoch(&mut self, ass_text: String, epoch: u64) {
        if self.subtitle_epoch.is_none_or(|last| epoch > last)
            && self.handle.queue_ass_memory(ass_text).is_ok()
        {
            self.subtitle_epoch = Some(epoch);
            self.playback_snapshot = false;
        }
    }
    fn set_playback_subtitles(
        &mut self,
        script: &ass_core::ScriptFile,
        edit: Option<(usize, &str)>,
        reuse_snapshot: bool,
    ) -> bool {
        let epoch = self.subtitle_epoch.map_or(0, |last| last.saturating_add(1));
        self.set_playback_subtitles_with_epoch(script, edit, reuse_snapshot, epoch)
    }
    fn set_playback_subtitles_with_epoch(
        &mut self,
        script: &ass_core::ScriptFile,
        edit: Option<(usize, &str)>,
        reuse_snapshot: bool,
        epoch: u64,
    ) -> bool {
        if self.subtitle_epoch.is_some_and(|last| epoch <= last) {
            return true;
        }
        let edit = edit.map(|(index, text)| (index, text.to_owned()));
        let res = if reuse_snapshot && self.playback_snapshot {
            self.handle.queue_ass_edit(edit)
        } else {
            self.handle.queue_ass_script(script, edit)
        };
        if res.is_err() {
            return false;
        }
        self.subtitle_epoch = Some(epoch);
        self.playback_snapshot = true;
        true
    }
    fn display_rotation_deg(&self) -> i32 {
        self.display_rotation_deg
    }
    fn set_hdr_display_mode(&mut self, mode: settings::HdrDisplayMode) {
        if self.hdr_mode != mode {
            self.hdr_mode = mode;
            let _ = self.handle.send(PlayerCmd::SetHdrMode(mode));
        }
    }
    fn set_deinterlace_mode(&mut self, mode: settings::DeinterlaceMode) {
        if self.deinterlace_mode != mode {
            self.deinterlace_mode = mode;
            let _ = self.handle.send(PlayerCmd::SetDeinterlaceMode(mode));
        }
    }
    fn technical_details(&self) -> Option<VideoTechDetails> {
        let mut details = VideoTechDetails {
            decoder_name: "BestSource",
            codec_name: String::new(),
            pixel_format: "RGBA8 (Software)".to_owned(),
            actual_color_matrix: String::new(),
            actual_color_range: "Limited".to_owned(),
            color_primaries_transfer: String::new(),
        };
        if let Some(frame) = self.latest.as_ref()
            && let Some(yuv) = frame.yuv.as_ref()
        {
            details.pixel_format = if yuv.depth >= 10 {
                "yuv420p10le (P010)".to_owned()
            } else {
                "yuv420p (NV12)".to_owned()
            };
            details.actual_color_range = if yuv.color.full_range {
                "Full".to_owned()
            } else {
                "Limited".to_owned()
            };
            match yuv.props.colorspace {
                1 => "BT.709",
                5 | 6 => "BT.601",
                9 | 10 => "BT.2020",
                15 => "Dolby Vision IPT-C2",
                _ => "",
            }
            .clone_into(&mut details.actual_color_matrix);
            let prim = match yuv.props.primaries {
                1 => "BT.709",
                5 | 6 => "BT.601",
                9 => "BT.2020",
                _ => "Unspecified",
            };
            let trc = match yuv.props.transfer {
                1 | 6 => "BT.709",
                13 => "sRGB",
                16 => "PQ (ST.2084)",
                18 => "HLG",
                _ => "Unspecified",
            };
            details.color_primaries_transfer = format!("{prim} / {trc}");
        }
        Some(details)
    }
    fn sync_hdr_surface(
        &mut self,
        parent_hwnd: isize,
        video_rect_px: Option<[i32; 4]>,
        uv_subrect: [f32; 4],
        rotation_flags: u8,
        overlay_blocked: bool,
        hdr_mode: settings::HdrDisplayMode,
    ) {
        if let Some(hdr) = &mut self.hdr_surface {
            hdr.sync(
                parent_hwnd,
                video_rect_px,
                uv_subrect,
                rotation_flags,
                overlay_blocked,
                hdr_mode,
                self.revision,
                self.latest.as_ref(),
            );
        }
    }
    fn last_subtitle_epoch(&self) -> u64 {
        self.subtitle_epoch.unwrap_or(0)
    }
    fn poll(&mut self, out: &mut Vec<MediaEvent>) {
        let mut events = self.handle.drain_events().into_iter().peekable();
        while let Some(evt) = events.next() {
            self.handle_player_event(evt, &mut events, out);
        }
        self.adopt_uploaded_frame();
    }
    fn attach_scene_consumer(
        &mut self,
        consumer: Box<dyn app_core::scene_detection::SceneFrameConsumer>,
    ) -> bool {
        self.handle
            .attach_scene_consumer(Box::new(AppCoreSceneConsumerAdapter(consumer)))
    }
    fn scene_detect_source(&self) -> Option<Box<dyn app_core::scene_detection::SceneFrameSource>> {
        if self.width == 0 || self.height == 0 || self.frame_count == 0 {
            return None;
        }
        let store = media::IndexStore::default_location().map(|mut s| {
            s.set_max_bytes(self.index_cache_max_mb.saturating_mul(1024 * 1024));
            s
        });
        let source = media::CachedLumaSource::new(
            self.video_path.clone(),
            store,
            self.track,
            self.width,
            self.height,
            self.frame_count,
        );
        Some(Box::new(NativeSceneSourceAdapter(source)))
    }
    fn raw_frame_source(&self) -> Option<Box<dyn app_core::media::RawFrameSource>> {
        if self.width == 0 || self.height == 0 || self.frame_count == 0 {
            return None;
        }
        let store = media::IndexStore::default_location().map(|mut s| {
            s.set_max_bytes(self.index_cache_max_mb.saturating_mul(1024 * 1024));
            s
        });
        let source = media::CachedRgbaSource::new(
            self.video_path.clone(),
            store,
            self.track,
            self.width,
            self.height,
            self.frame_count,
        );
        Some(Box::new(NativeRawFrameAdapter(source)))
    }
}

struct AppCoreSceneConsumerAdapter(Box<dyn app_core::scene_detection::SceneFrameConsumer>);

impl media::SceneFrameConsumer for AppCoreSceneConsumerAdapter {
    fn on_downscaled_y8(
        &mut self,
        frame_index: u32,
        y_plane: &[u8],
        width: usize,
        height: usize,
        stride: usize,
    ) -> bool {
        self.0
            .on_downscaled_y8(frame_index, y_plane, width, height, stride)
    }

    fn on_y8(
        &mut self,
        frame_index: u32,
        y_plane: &[u8],
        width: usize,
        height: usize,
        stride: usize,
    ) -> bool {
        self.0.on_y8(frame_index, y_plane, width, height, stride)
    }

    fn on_y16(
        &mut self,
        frame_index: u32,
        y_plane: &[u16],
        width: usize,
        height: usize,
        stride: usize,
        bit_depth: u8,
    ) -> bool {
        self.0
            .on_y16(frame_index, y_plane, width, height, stride, bit_depth)
    }

    fn finish(&mut self) {
        self.0.finish();
    }
}

struct NativeSceneSourceAdapter(media::CachedLumaSource);

impl app_core::scene_detection::SceneFrameSource for NativeSceneSourceAdapter {
    fn frame_count(&self) -> u32 {
        media::SceneFrameSource::frame_count(&self.0)
    }

    fn width(&self) -> usize {
        media::SceneFrameSource::width(&self.0)
    }

    fn height(&self) -> usize {
        media::SceneFrameSource::height(&self.0)
    }

    fn read_luma_frame(&mut self, frame: u32, out_y8: &mut Vec<u8>) -> bool {
        media::SceneFrameSource::read_luma_frame(&mut self.0, frame, out_y8)
    }
}

struct NativeRawFrameAdapter(media::CachedRgbaSource);

impl app_core::media::RawFrameSource for NativeRawFrameAdapter {
    fn width(&self) -> u32 {
        self.0.width()
    }

    fn height(&self) -> u32 {
        self.0.height()
    }

    fn frame_count(&self) -> u32 {
        self.0.frame_count()
    }

    fn read_raw_rgba_frame(&mut self, frame: u32, out_rgba: &mut Vec<u8>) -> bool {
        self.0.read_rgba_frame(frame, out_rgba)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn late_decodes_cannot_replace_the_frame_after_a_seek() {
        let dir = tempfile::tempdir().unwrap();
        let mut provider = NativeVideo::open(
            &dir.path().join("missing.mkv"),
            &egui::Context::default(),
            String::new(),
            Arc::default(),
        )
        .unwrap();
        let decoded = |frame_index, request| ReadyFrame {
            generation: request,
            request,
            frame_index,
            pts_ms: 0,
            source_pts: None,
            exact: true,
            width: 1,
            height: 1,
            rgba: vec![0; 4],
            preview_image: None,
            yuv: None,
            decode_ms: 0.0,
            render_ms: 0.0,
        };
        provider.queue_frame(decoded(1, 0));
        provider.request_frame(50);
        provider.queue_frame(decoded(2, 0));
        assert!(provider.presented_frame_exact(1));
        provider.request_playback_frame(51);
        // Post-seek playback frame 50 (request 1) is adopted even after clock advances to 51.
        provider.queue_frame(decoded(50, 1));
        assert!(provider.presented_frame_exact(50));
        provider.queue_frame(decoded(51, 2));
        assert!(provider.presented_frame_exact(51));
        // A new explicit seek drops any pre-seek playback frame.
        provider.request_frame(100);
        provider.queue_frame(decoded(52, 2));
        assert!(provider.presented_frame_exact(51));
        provider.queue_frame(decoded(100, 3));
        assert!(provider.presented_frame_exact(100));
    }

    #[test]
    fn subtitle_updates_share_an_epoch_and_replace_non_script_snapshots() {
        let dir = tempfile::tempdir().unwrap();
        let mut provider = NativeVideo::open(
            &dir.path().join("missing.mkv"),
            &egui::Context::default(),
            String::new(),
            Arc::default(),
        )
        .unwrap();
        let script = ass_core::parse_ass("[Script Info]\nScriptType: v4.00+\n").value;
        provider.set_subtitles_with_epoch(String::new(), 4);
        assert!(provider.set_playback_subtitles_with_epoch(&script, None, true, 4));
        assert!(provider.set_playback_subtitles_with_epoch(&script, None, true, 2));
        assert_eq!(provider.last_subtitle_epoch(), 4);
        assert!(!provider.playback_snapshot);

        assert!(provider.set_playback_subtitles_with_epoch(&script, None, true, 5));
        provider.set_subtitles_with_epoch(String::new(), 4);
        assert!(provider.playback_snapshot);
        assert_eq!(provider.last_subtitle_epoch(), 5);
        provider.set_subtitles_with_epoch(String::new(), 6);
        assert!(!provider.playback_snapshot);
        assert_eq!(provider.last_subtitle_epoch(), 6);
    }
}
