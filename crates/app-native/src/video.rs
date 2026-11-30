//! [`NativeVideo`]: asynchronous `VideoProvider` over the background video worker
//! (`BestSource` with instant fast-open, FFMS2 fallback, libass compositing).

use crate::video_player::{PlaybackDrive, PlayerCmd, PlayerEvent, ReadyFrame, VideoPlayerHandle};
use app_core::media::{MediaEvent, VideoMeta, VideoProvider};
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
    revision: u64,
    playing: bool,
    last_pct: i64,
    last_ass_error: Option<String>,
    subtitle_epoch: Option<u64>,
    playback_snapshot: bool,
}

struct GpuPreview {
    state: egui_wgpu::RenderState,
    texture: Option<(render::yuv::VideoTexture, egui::TextureId)>,
}

impl GpuPreview {
    fn upload(&mut self, frame: &ReadyFrame) {
        let Some(yuv) = &frame.yuv else { return };
        let _trace = perf_metrics::frame_trace::span("ui.yuv_upload");
        let state = &self.state;
        if !self
            .texture
            .as_ref()
            .is_some_and(|(tex, _)| tex.matches(frame.width, frame.height, yuv.depth))
        {
            let texture =
                render::yuv::VideoTexture::new(&state.device, frame.width, frame.height, yuv.depth);
            let view = texture
                .output()
                .create_view(&egui_wgpu::wgpu::TextureViewDescriptor::default());
            let mut renderer = state.renderer.write();
            if let Some((_, id)) = self.texture.take() {
                renderer.free_texture(&id);
            }
            let id = renderer.register_native_texture(
                &state.device,
                &view,
                egui_wgpu::wgpu::FilterMode::Linear,
            );
            self.texture = Some((texture, id));
        }
        if let Some((texture, _)) = &mut self.texture {
            let len_y = yuv.strides[0] as usize * frame.height as usize;
            let (luma, chroma) = frame.rgba.split_at(len_y);
            texture.upload(
                &state.device,
                &state.queue,
                [luma, chroma],
                yuv.strides,
                yuv.overlay.as_ref(),
                yuv.color,
            );
        }
    }
}

impl Drop for GpuPreview {
    fn drop(&mut self) {
        if let Some((_, id)) = self.texture.take() {
            self.state.renderer.write().free_texture(&id);
        }
    }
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
        let handle = VideoPlayerHandle::spawn_inner(
            ass_text,
            index_preferences.0,
            index_preferences.1,
            ctx.clone(),
            gpu.is_some(),
            instant_open,
            PlaybackDrive::Transport,
        )
        .map_err(|e| e.to_string())?;
        handle.open_video(path.to_path_buf())?;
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
            gpu: gpu.map(|state| GpuPreview {
                state,
                texture: None,
            }),
            revision: 0,
            playing: false,
            last_pct: -100,
            last_ass_error: None,
            subtitle_epoch: None,
            playback_snapshot: false,
        })
    }

    fn adopt_frame(&mut self, frame: ReadyFrame) {
        self.handle.release_frame_slots(1);
        if let Some(buffer) = self.latest.replace(frame).and_then(ReadyFrame::into_buffer) {
            self.handle.recycle_buffer(buffer);
        }
        self.revision += 1;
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
        self.gpu.as_ref()?.texture.as_ref().map(|(_, id)| *id)
    }

    fn revision(&self, _frame: u32) -> u64 {
        self.revision
    }
    fn request_frame(&mut self, frame: u32) {
        let _ = self.handle.send(PlayerCmd::SeekFrame(frame as usize));
    }
    fn request_playback_frame(&mut self, frame: u32) {
        if self.gpu.is_some() {
            let _ = self.handle.send(PlayerCmd::PlaybackFrame(frame as usize));
        } else {
            self.request_frame(frame);
        }
    }
    fn set_subtitles(&mut self, ass_text: String) {
        if self.handle.send(PlayerCmd::LoadAssMemory(ass_text)).is_ok() {
            self.playback_snapshot = false;
        }
    }
    fn set_subtitles_with_epoch(&mut self, ass_text: String, epoch: u64) {
        if self.subtitle_epoch.is_none_or(|last| epoch > last)
            && self.handle.send(PlayerCmd::LoadAssMemory(ass_text)).is_ok()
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
        let cmd = if reuse_snapshot && self.playback_snapshot {
            PlayerCmd::EditAssText(edit)
        } else {
            PlayerCmd::LoadAssScript(Box::new(script.clone()), edit)
        };
        if self.handle.send(cmd).is_err() {
            return false;
        }
        self.subtitle_epoch = Some(epoch);
        self.playback_snapshot = true;
        true
    }
    fn last_subtitle_epoch(&self) -> u64 {
        self.subtitle_epoch.unwrap_or(0)
    }
    fn poll(&mut self, out: &mut Vec<MediaEvent>) {
        let previous_revision = self.revision;
        for evt in self.handle.drain_events() {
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
                PlayerEvent::Frame(frame) => self.adopt_frame(frame),
                PlayerEvent::AssError(e) => {
                    if self.last_ass_error.as_deref() != Some(e.as_str()) {
                        out.push(MediaEvent::Error(format!("Subtitle rendering: {e}")));
                        self.last_ass_error = Some(e);
                    }
                }
                PlayerEvent::Error(e) => out.push(MediaEvent::Error(e)),
            }
        }
        if self.revision != previous_revision
            && let (Some(gpu), Some(frame)) = (&mut self.gpu, &self.latest)
        {
            gpu.upload(frame);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
