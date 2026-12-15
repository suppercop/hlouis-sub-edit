//! [`NativeVideo`]: asynchronous `VideoProvider` over the background video worker
//! (`BestSource` with instant fast-open, FFMS2 fallback, libass compositing).

use crate::gpu_preview::{GpuPreview, GpuSubmitOutcome};
use crate::hdr_surface::HdrSurface;
use crate::video_player::{PlaybackDrive, PlayerCmd, PlayerEvent, ReadyFrame, VideoPlayerHandle};
use app_core::media::{MediaEvent, VideoMeta, VideoProvider, VideoTechDetails};
use app_core::transport::timecodes_for;
use keyframes::Timecodes;
use media::{IndexPhase, VideoInfo};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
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
#[allow(clippy::struct_excessive_bools)]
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
    source: media::SourceVideoMetadata,
    manual_rotation_override: Option<i32>,
    hdr_mode: settings::HdrDisplayMode,
    deinterlace_mode: settings::DeinterlaceMode,
    sar: (u32, u32),
    revision: u64,
    frame_request: u64,
    min_accepted_request: u64,
    playing: bool,
    last_pct: i64,
    last_ass_error: Option<String>,
    subtitle_epoch: Option<u64>,
    playback_snapshot: bool,
    has_loaded_static_header: bool,
    worker_threads: u32,
    hw_accel_d3d11va: bool,
    video_provider: crate::ProviderPreference,
    video_path: std::path::PathBuf,
    track: i32,
    index_cache_max_mb: u64,
    scene_cancel: Arc<AtomicBool>,
    deferred_events: Vec<MediaEvent>,
}

impl Drop for NativeVideo {
    fn drop(&mut self) {
        self.scene_cancel.store(true, Ordering::Release);
        let latest = self.latest.take();
        let gpu = self.gpu.take();
        if latest.is_some() || gpu.is_some() {
            crate::reaper::retire((latest, gpu));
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
        Self::open_track_with_gpu_and_prefs(
            path,
            track,
            ctx,
            ass_text,
            gate,
            gpu,
            instant_open,
            index_preferences,
            0,
            true,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn open_track_with_gpu_and_prefs(
        path: &Path,
        track: i32,
        ctx: &egui::Context,
        ass_text: String,
        gate: Arc<AudioGate>,
        gpu: Option<egui_wgpu::RenderState>,
        instant_open: bool,
        index_preferences: (bool, u64),
        worker_threads: u32,
        hw_accel_d3d11va: bool,
    ) -> Result<Self, String> {
        Self::open_track_with_gpu_and_error_flag(
            path,
            track,
            ctx,
            ass_text,
            gate,
            gpu,
            None,
            instant_open,
            index_preferences,
            worker_threads,
            hw_accel_d3d11va,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn open_track_with_gpu_and_error_flag(
        path: &Path,
        track: i32,
        ctx: &egui::Context,
        ass_text: String,
        gate: Arc<AudioGate>,
        gpu: Option<egui_wgpu::RenderState>,
        gpu_error_flag: Option<Arc<AtomicBool>>,
        instant_open: bool,
        index_preferences: (bool, u64),
        worker_threads: u32,
        hw_accel_d3d11va: bool,
    ) -> Result<Self, String> {
        Self::open_track_with_gpu_error_flag_and_provider(
            path,
            track,
            ctx,
            ass_text,
            gate,
            gpu,
            gpu_error_flag,
            instant_open,
            index_preferences,
            worker_threads,
            hw_accel_d3d11va,
            crate::ProviderPreference::BestSource,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn open_track_with_gpu_error_flag_and_provider(
        path: &Path,
        track: i32,
        ctx: &egui::Context,
        ass_text: String,
        gate: Arc<AudioGate>,
        gpu: Option<egui_wgpu::RenderState>,
        gpu_error_flag: Option<Arc<AtomicBool>>,
        instant_open: bool,
        index_preferences: (bool, u64),
        worker_threads: u32,
        hw_accel_d3d11va: bool,
        video_provider: crate::ProviderPreference,
    ) -> Result<Self, String> {
        let has_gpu = gpu.is_some();
        let has_loaded_static_header = !ass_text.trim().is_empty();
        // Start the worker (cached index open + libass init + frame 0 decode) before compiling
        // the wgpu YUV pipeline so GPU pipeline setup overlaps with file and index I/O.
        let handle = VideoPlayerHandle::spawn_with_prefs_and_provider(
            ass_text,
            index_preferences.0,
            index_preferences.1,
            ctx.clone(),
            has_gpu && hw_accel_d3d11va,
            instant_open,
            PlaybackDrive::Transport,
            worker_threads,
            hw_accel_d3d11va,
            video_provider,
        )
        .map_err(|e| e.to_string())?;
        let _ = handle.set_frame_cache_max_mb(256);
        handle.open_video_track(path.to_path_buf(), track)?;
        let hdr_surface = gpu.clone().map(HdrSurface::new);
        let gpu = gpu
            .map(|state| match gpu_error_flag {
                Some(flag) => GpuPreview::with_error_flag(state, ctx.clone(), flag),
                None => GpuPreview::new(state, ctx.clone()),
            })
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
            source: media::SourceVideoMetadata::default(),
            manual_rotation_override: None,
            hdr_mode: settings::HdrDisplayMode::Auto,
            deinterlace_mode: settings::DeinterlaceMode::Auto,
            sar: (1, 1),
            revision: 0,
            frame_request: 0,
            min_accepted_request: 0,
            playing: false,
            last_pct: -100,
            last_ass_error: None,
            subtitle_epoch: None,
            playback_snapshot: false,
            has_loaded_static_header,
            worker_threads,
            hw_accel_d3d11va,
            video_provider,
            video_path: path.to_path_buf(),
            track,
            index_cache_max_mb: index_preferences.1,
            scene_cancel: Arc::new(AtomicBool::new(false)),
            deferred_events: Vec::new(),
        })
    }

    /// Configured preferred video decoder backend.
    #[must_use]
    pub const fn video_provider(&self) -> crate::ProviderPreference {
        self.video_provider
    }

    /// Configured decoder worker thread count (`0` = automatic).
    #[must_use]
    pub const fn worker_threads(&self) -> u32 {
        self.worker_threads
    }

    /// Whether D3D11VA hardware-accelerated decoding is enabled.
    #[must_use]
    pub const fn hw_accel_d3d11va(&self) -> bool {
        self.hw_accel_d3d11va
    }

    /// Sets or clears a manual clockwise display rotation override (`0/90/180/270` degrees),
    /// synchronizing both snapshots and the background subtitle compositor (`Opus #27`).
    pub fn set_manual_rotation_override(&mut self, rotation_deg: Option<i32>) {
        let normalized = rotation_deg.map(|d| d.rem_euclid(360));
        if self.manual_rotation_override != normalized {
            self.manual_rotation_override = normalized;
            self.update_presentation(PlayerCmd::SetDisplayRotationOverride(normalized));
        }
    }

    /// Effective clockwise display rotation in degrees (`0`, `90`, `180`, `270`), preferring any
    /// manual rotation override over the stream Display Matrix angle (`Opus #27`).
    #[must_use]
    pub const fn effective_rotation_deg(&self) -> i32 {
        match self.manual_rotation_override {
            Some(deg) => deg.rem_euclid(360),
            None => self.source.rotation_deg.rem_euclid(360),
        }
    }

    /// Clockwise rotation in degrees already baked into images returned by
    /// [`VideoProvider::capture_snapshot_rgba`] (`Opus #27`).
    #[must_use]
    pub const fn snapshot_applied_rotation_deg(&self) -> i32 {
        self.effective_rotation_deg()
    }

    /// Invalidates the cached static header state so the next playback subtitle update performs a
    /// full script sync (`[Script Info]`, `[V4+ Styles]`, `[Fonts]`, `[Graphics]`).
    pub fn invalidate_static_subtitle_header(&mut self) {
        self.has_loaded_static_header = false;
        self.playback_snapshot = false;
    }

    /// Epoch-guarded fast playback push updating only `[Events]` when the player already has a
    /// matching loaded static header (`true`), or returning `false` if a full script reload is
    /// required first.
    pub fn set_playback_events_raw_with_epoch(&mut self, events_raw: String, epoch: u64) -> bool {
        if self.subtitle_epoch.is_some_and(|last| epoch <= last) {
            return true;
        }
        if !self.has_loaded_static_header {
            return false;
        }
        if self
            .handle
            .queue_ass_events_raw_with_epoch(events_raw, epoch)
            .is_ok()
        {
            self.subtitle_epoch = Some(epoch);
            self.playback_snapshot = false;
            true
        } else {
            false
        }
    }

    /// Zero-clone `Arc<ScriptFile>` playback subtitle push preserving the worker's loaded static
    /// header when headers match.
    pub fn set_playback_subtitles_arc_with_epoch(
        &mut self,
        script: Arc<ass_core::ScriptFile>,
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
            self.handle.queue_ass_script_arc(script, edit)
        };
        if res.is_err() {
            return false;
        }
        self.subtitle_epoch = Some(epoch);
        self.playback_snapshot = true;
        self.has_loaded_static_header = true;
        true
    }

    /// Clears cached per-monitor HDR status and retry cooldowns on `WM_DISPLAYCHANGE` (`H14-08`).
    pub fn notify_display_change(&mut self) {
        if let Some(hdr) = &mut self.hdr_surface {
            hdr.notify_display_change();
        }
    }

    fn trigger_gpu_software_fallback(&mut self, frame: Option<ReadyFrame>, reason: String) {
        if let Some(gpu) = self.gpu.take() {
            crate::reaper::retire(gpu);
        }
        self.hdr_surface = None;
        let _ = self.handle.disable_hardware();
        self.deferred_events
            .push(MediaEvent::HardwareFallback(reason));
        let fallback_idx = frame
            .as_ref()
            .and_then(|f| u32::try_from(f.frame_index).ok())
            .or_else(|| self.presented_frame());
        if let Some(mut f) = frame {
            if let Some(ref yuv) = f.yuv
                && let (Ok(w), Ok(h)) = (usize::try_from(f.width), usize::try_from(f.height))
                && let Some(mut rgba) = render_ready_yuv_full_rgba(&f, yuv, w, h, true)
            {
                f.yuv = None;
                f.preview_image =
                    crate::video_player::prepare_preview_image(&mut rgba, f.width, f.height);
                f.rgba = rgba;
                self.finish_frame(f, true);
                return;
            }
            self.finish_frame(f, false);
        }
        if let Some(target) = fallback_idx {
            self.send_frame_request(target, false, false);
        }
    }

    /// Dynamically updates the worker paused frame cache and `BestSource` memory cap (`#91`).
    pub fn set_frame_cache_max_mb(&mut self, max_mb: u64) {
        let _ = self.handle.set_frame_cache_max_mb(max_mb);
    }

    /// Replaces only the `[Events]` section on the loaded `libass` track without re-copying
    /// `[Fonts]`/`[Graphics]` or destroying `ASS_Track`.
    pub fn set_subtitles_events_raw(&mut self, events_text: String) -> bool {
        if self.handle.queue_ass_events_raw(events_text).is_ok() {
            self.playback_snapshot = false;
            true
        } else {
            false
        }
    }

    /// Epoch-guarded variant of [`Self::set_subtitles_events_raw`].
    pub fn set_subtitles_events_raw_with_epoch(&mut self, events_text: String, epoch: u64) -> bool {
        if self.subtitle_epoch.is_some_and(|last| epoch <= last) {
            return true;
        }
        if self.handle.queue_ass_events_raw(events_text).is_ok() {
            self.subtitle_epoch = Some(epoch);
            self.playback_snapshot = false;
            true
        } else {
            false
        }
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
            match gpu.submit(frame) {
                GpuSubmitOutcome::Queued => {}
                GpuSubmitOutcome::Frame { frame, show } => self.finish_frame(frame, show),
                GpuSubmitOutcome::FallbackToSoftware { frame, reason } => {
                    self.trigger_gpu_software_fallback(Some(frame), reason);
                }
            }
        } else {
            self.invalidate_gpu_frames(true);
            self.finish_frame(frame, true);
        }
    }

    fn adopt_uploaded_frame(&mut self) {
        let Some(outcome) = self
            .gpu
            .as_mut()
            .and_then(|gpu| gpu.take_completed(self.min_accepted_request))
        else {
            return;
        };
        match outcome {
            GpuSubmitOutcome::Frame { frame, show } => {
                let accept = show
                    && self
                        .latest
                        .as_ref()
                        .is_none_or(|cur| frame.request >= cur.request);
                self.finish_frame(frame, accept);
            }
            GpuSubmitOutcome::FallbackToSoftware { frame, reason } => {
                self.trigger_gpu_software_fallback(Some(frame), reason);
            }
            GpuSubmitOutcome::Queued => {}
        }
    }

    // Display changes are non-coalescing barriers, not playback ticks. Keep the old
    // pixels for preview, but never export them (or an in-flight older upload) as exact.
    fn update_presentation(&mut self, cmd: PlayerCmd) {
        if let Some(frame) = self.latest.as_mut() {
            frame.exact = false;
        }
        self.invalidate_gpu_frames(false);
        self.frame_request = self.frame_request.wrapping_add(1);
        self.min_accepted_request = self.frame_request;
        if let Err(error) = self.handle.send(cmd) {
            self.deferred_events.push(MediaEvent::Error(error));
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
        self.sar = meta.sar;
        self.source = info.source;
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
                self.source.rotation_deg = deg;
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
                // A newly proven scalar rate needs no renderer/timeline rebuild.
                if timeline_unchanged {
                    self.source.verified_cfr = info.source.verified_cfr;
                }
                if timeline_unchanged
                    && self.source == info.source
                    && self.sar == info.sar()
                    && (self.width, self.height) == (info.width, info.height)
                {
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
            PlayerEvent::Frame(frame) => self.handle_decoded_frame_event(frame, events, out),
            PlayerEvent::AssError(e) => {
                if self.last_ass_error.as_deref() != Some(e.as_str()) {
                    out.push(MediaEvent::Error(format!("Subtitle rendering: {e}")));
                    self.last_ass_error = Some(e);
                }
            }
            PlayerEvent::Error(e) => out.push(MediaEvent::Error(e)),
        }
    }

    fn handle_decoded_frame_event(
        &mut self,
        frame: ReadyFrame,
        events: &mut std::iter::Peekable<std::vec::IntoIter<PlayerEvent>>,
        out: &mut Vec<MediaEvent>,
    ) {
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

    fn snapshot_ready(&self, frame: u32, raw: bool) -> bool {
        self.presented_frame_exact(frame) && (raw || self.snapshot_overlay_current())
    }

    fn wait_exact_frame_for_snapshot(&mut self, frame: u32, raw: bool) {
        self.send_frame_request(frame, false, false);
        let _ = self.handle.wait_frame_arrival(
            frame as usize,
            self.frame_request,
            std::time::Duration::from_millis(250),
        );
        let mut deferred = std::mem::take(&mut self.deferred_events);
        let mut events = self.handle.drain_events().into_iter().peekable();
        while let Some(evt) = events.next() {
            self.handle_player_event(evt, &mut events, &mut deferred);
        }
        self.adopt_uploaded_frame();
        self.deferred_events = deferred;
        if !self.snapshot_ready(frame, raw)
            && let Some(outcome) = self.gpu.as_mut().and_then(|gpu| {
                gpu.wait_completed(
                    self.min_accepted_request,
                    std::time::Duration::from_millis(100),
                )
            })
        {
            match outcome {
                GpuSubmitOutcome::Frame {
                    frame: uploaded,
                    show,
                } => {
                    let accept = show
                        && self
                            .latest
                            .as_ref()
                            .is_none_or(|cur| uploaded.request >= cur.request);
                    self.finish_frame(uploaded, accept);
                }
                GpuSubmitOutcome::FallbackToSoftware {
                    frame: uploaded,
                    reason,
                } => {
                    self.trigger_gpu_software_fallback(Some(uploaded), reason);
                }
                GpuSubmitOutcome::Queued => {}
            }
        }
    }

    /// Zero-allocation CPU pixel sampler for the currently presented frame at normalized `[0, 1]` UV.
    ///
    /// Samples [`ReadyFrame::software_rgba`] for software RGBA frames, or decodes the packed
    /// NV12/P010 planes of [`crate::video_player::ReadyYuv`] (including HDR tone-mapping and
    /// premultiplied subtitle overlay compositing when present). Returns `(rgba, width, height)`.
    #[must_use]
    pub fn sample_current_uv_rgba(&self, u: f32, v: f32) -> Option<([u8; 4], usize, usize)> {
        let frame = self.latest.as_ref()?;
        let (w, h, px, py) = uv_to_pixel_coords(frame.width, frame.height, u, v)?;
        if let Some(yuv) = frame.yuv.as_ref() {
            return sample_ready_yuv_rgba(frame, yuv, w, h, px, py).map(|rgba| (rgba, w, h));
        }
        let rgba = frame.software_rgba();
        let off = py.checked_mul(w)?.checked_add(px)?.checked_mul(4)?;
        let pixel = rgba.get(off..off + 4)?;
        Some(([pixel[0], pixel[1], pixel[2], pixel[3]], w, h))
    }

    /// Samples a row-major `9x9` RGBA8 pixel neighborhood centered at normalized video UV `(u, v)`
    /// on the most recently decoded frame (supporting software RGBA, NV12, and P010 HDR frames, `#93`).
    #[must_use]
    pub fn sample_current_uv_patch_9x9(&self, u: f32, v: f32) -> Option<[[u8; 4]; 81]> {
        let frame = self.latest.as_ref()?;
        let (w, h, cx, cy) = uv_to_pixel_coords(frame.width, frame.height, u, v)?;
        let mut out = [[0u8; 4]; 81];
        if let Some(yuv) = frame.yuv.as_ref() {
            sample_ready_yuv_patch_9x9(frame, yuv, w, h, cx, cy, &mut out)?;
            return Some(out);
        }
        let rgba = frame.software_rgba();
        for (dy_idx, dy) in (-4isize..=4).enumerate() {
            let py = cy.saturating_add_signed(dy).min(h - 1);
            for (dx_idx, dx) in (-4isize..=4).enumerate() {
                let px = cx.saturating_add_signed(dx).min(w - 1);
                let off = py.checked_mul(w)?.checked_add(px)?.checked_mul(4)?;
                let pixel = rgba.get(off..off + 4)?;
                out[dy_idx * 9 + dx_idx] = [pixel[0], pixel[1], pixel[2], pixel[3]];
            }
        }
        Some(out)
    }
}

fn uv_to_pixel_coords(
    width: u32,
    height: u32,
    u: f32,
    v: f32,
) -> Option<(usize, usize, usize, usize)> {
    if !u.is_finite() || !v.is_finite() {
        return None;
    }
    let w = usize::try_from(width).ok()?;
    let h = usize::try_from(height).ok()?;
    if w == 0 || h == 0 {
        return None;
    }
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss
    )]
    let px = ((u.clamp(0.0, 1.0) * (w as f32)).floor() as usize).min(w - 1);
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss
    )]
    let py = ((v.clamp(0.0, 1.0) * (h as f32)).floor() as usize).min(h - 1);
    Some((w, h, px, py))
}

fn read_luma_raw(plane: &[u8], stride: usize, px: usize, py: usize, is_10bit: bool) -> Option<u32> {
    if is_10bit {
        let off = py.checked_mul(stride)?.checked_add(px.checked_mul(2)?)?;
        let lo = *plane.get(off)?;
        let hi = *plane.get(off + 1)?;
        Some(u32::from(u16::from_le_bytes([lo, hi])))
    } else {
        let off = py.checked_mul(stride)?.checked_add(px)?;
        Some(u32::from(*plane.get(off)?))
    }
}

fn read_chroma_raw(
    plane: &[u8],
    stride: usize,
    cx: usize,
    cy: usize,
    is_10bit: bool,
) -> Option<[u32; 2]> {
    if is_10bit {
        let off = cy.checked_mul(stride)?.checked_add(cx.checked_mul(4)?)?;
        let u = u16::from_le_bytes([*plane.get(off)?, *plane.get(off + 1)?]);
        let v = u16::from_le_bytes([*plane.get(off + 2)?, *plane.get(off + 3)?]);
        Some([u32::from(u), u32::from(v)])
    } else {
        let off = cy.checked_mul(stride)?.checked_add(cx.checked_mul(2)?)?;
        Some([u32::from(*plane.get(off)?), u32::from(*plane.get(off + 1)?)])
    }
}

fn sample_overlay_rgba(overlay: &render::SubtitleOverlay, px: usize, py: usize) -> Option<[u8; 4]> {
    let coord_x = u32::try_from(px).ok()?;
    let coord_y = u32::try_from(py).ok()?;
    overlay.sample_at(coord_x, coord_y)
}

#[inline]
fn f32_to_u8(v: f32) -> u8 {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    {
        (v.clamp(0.0, 1.0) * 255.0).round() as u8
    }
}

#[inline]
fn pq_eotf_nits(n: f32) -> f32 {
    const M1: f32 = 0.159_301_76;
    const M2: f32 = 78.84375;
    const C1: f32 = 0.835_937_5;
    const C2: f32 = 18.851_563;
    const C3: f32 = 18.6875;
    let clamped = n.clamp(0.0, 1.0);
    if clamped <= 0.0 {
        return 0.0;
    }
    let p = clamped.powf(1.0 / M2);
    let num = (p - C1).max(0.0);
    let den = (C2 - C3 * p).max(1e-6);
    (num / den).powf(1.0 / M1) * 10_000.0
}

#[inline]
fn pq_oetf_from_nits(nits: f32) -> f32 {
    const M1: f32 = 0.159_301_76;
    const M2: f32 = 78.84375;
    const C1: f32 = 0.835_937_5;
    const C2: f32 = 18.851_563;
    const C3: f32 = 18.6875;
    let y = (nits / 10_000.0).clamp(0.0, 1.0).powf(M1);
    ((C1 + C2 * y) / (1.0 + C3 * y)).powf(M2)
}

#[inline]
#[allow(clippy::excessive_precision)]
fn hlg_inv_oetf(e: f32) -> f32 {
    const A: f32 = 0.178_832_77;
    const B: f32 = 0.284_668_92;
    const C: f32 = 0.559_910_73;
    let v = e.clamp(0.0, 1.0);
    if v <= 0.5 {
        (v * v) / 3.0
    } else {
        (((v - C) / A).exp() + B) / 12.0
    }
}

#[inline]
fn srgb_to_linear_chan(c: f32) -> f32 {
    let x = c.clamp(0.0, 1.0);
    if x <= 0.04045 {
        x / 12.92
    } else {
        ((x + 0.055) / 1.055).powf(2.4)
    }
}

#[inline]
fn linear_to_srgb_chan(c: f32) -> f32 {
    let x = c.clamp(0.0, 1.0);
    if x <= 0.003_130_8 {
        12.92 * x
    } else {
        1.055 * x.powf(1.0 / 2.4) - 0.055
    }
}

#[inline]
#[allow(clippy::excessive_precision)]
fn bt2020_to_bt709(v: [f32; 3]) -> [f32; 3] {
    [
        1.660_491_0 * v[0] - 0.587_641_1 * v[1] - 0.072_849_9 * v[2],
        -0.124_550_5 * v[0] + 1.132_899_9 * v[1] - 0.008_349_4 * v[2],
        -0.018_150_8 * v[0] - 0.100_578_9 * v[1] + 1.118_729_7 * v[2],
    ]
}

struct YuvPlaneView<'a> {
    luma: &'a [u8],
    chroma: &'a [u8],
    stride_y: usize,
    stride_uv: usize,
    ch_w: usize,
    ch_h: usize,
    depth: u32,
}

struct SdrParams {
    coeff10: [i32; 4],
    scale10: i32,
    offset10: i32,
    coeff8: [i32; 4],
    scale8: i32,
    offset8: i32,
}

impl SdrParams {
    fn from_config(config: &render::yuv::VideoColorConfig) -> Self {
        let [rv, bu, gu, gv] = config.coefficients;
        let coeff = [rv, bu, -gu, -gv].map(|value| {
            if config.full_range {
                #[allow(clippy::cast_possible_truncation)]
                {
                    (i64::from(value) * 224 / 255) as i32
                }
            } else {
                value
            }
        });
        let scale = if config.full_range {
            65_536
        } else {
            65_536 * 255 / 219
        };
        let coeff10 = if config.full_range {
            coeff.map(|c| {
                #[allow(clippy::cast_possible_truncation)]
                {
                    ((i64::from(c) * 1_020 + 511) / 1_023) as i32
                }
            })
        } else {
            coeff
        };
        let scale10 = if config.full_range {
            (65_536 * 1_020 + 511) / 1_023
        } else {
            scale
        };
        let offset10 = if config.full_range { 0 } else { 64 };
        let coeff8 = coeff.map(|c| (c + 4) >> 3);
        let scale8 = (scale + 4) >> 3;
        let offset8 = if config.full_range { 0 } else { 16 };
        Self {
            coeff10,
            scale10,
            offset10,
            coeff8,
            scale8,
            offset8,
        }
    }
}

fn sample_yuv_sdr_passthrough_with_params(
    planes: &YuvPlaneView<'_>,
    px: usize,
    py: usize,
    params: &SdrParams,
    overlay: Option<&render::SubtitleOverlay>,
) -> Option<[u8; 4]> {
    let code = if planes.depth == 10 {
        let y_raw = read_luma_raw(planes.luma, planes.stride_y, px, py, true)?;
        let y10 = i32::try_from(y_raw >> 6).ok()?;
        let cx = (px >> 1).min(planes.ch_w - 1);
        let py_i = i32::try_from(py).ok()?;
        let y_idx = (py_i * 2 - 1) >> 2;
        let last_row = i32::try_from(planes.ch_h - 1).ok()?;
        let row0 = usize::try_from(y_idx.max(0)).ok()?;
        let row1 = usize::try_from((y_idx + 1).min(last_row).max(0)).ok()?;
        let a_raw = read_chroma_raw(planes.chroma, planes.stride_uv, cx, row0, true)?;
        let b_raw = read_chroma_raw(planes.chroma, planes.stride_uv, cx, row1, true)?;
        let uv0 = [
            i32::try_from(a_raw[0] >> 6).ok()?,
            i32::try_from(a_raw[1] >> 6).ok()?,
        ];
        let uv1 = [
            i32::try_from(b_raw[0] >> 6).ok()?,
            i32::try_from(b_raw[1] >> 6).ok()?,
        ];
        let weight = if (py & 1) != 0 { 1 } else { 3 };
        let cb = ((uv0[0] * (4 - weight) + uv1[0] * weight + 2) >> 2).clamp(0, 1023) - 512;
        let cr = ((uv0[1] * (4 - weight) + uv1[1] * weight + 2) >> 2).clamp(0, 1023) - 512;
        let y_term = (y10 - params.offset10) * params.scale10;
        let off_r = cr * params.coeff10[0];
        let off_g = cr * params.coeff10[2] + cb * params.coeff10[3];
        let off_b = cb * params.coeff10[1];
        [
            (y_term + off_r + 131_072) >> 18,
            (y_term + off_g + 131_072) >> 18,
            (y_term + off_b + 131_072) >> 18,
        ]
    } else {
        let luma =
            i32::try_from(read_luma_raw(planes.luma, planes.stride_y, px, py, false)?).ok()?;
        let uv = read_chroma_raw(
            planes.chroma,
            planes.stride_uv,
            (px >> 1).min(planes.ch_w - 1),
            (py >> 1).min(planes.ch_h - 1),
            false,
        )?;
        let cb = i32::try_from(uv[0]).ok()? - 128;
        let cr = i32::try_from(uv[1]).ok()? - 128;
        let val = ((luma - params.offset8) * params.scale8) >> 13;
        [
            val + ((cr * params.coeff8[0]) >> 13),
            val + ((cr * params.coeff8[2]) >> 13) + ((cb * params.coeff8[3]) >> 13),
            val + ((cb * params.coeff8[1]) >> 13),
        ]
    };

    let mut rgb = code.map(|c| f32::from(u8::try_from(c.clamp(0, 255)).unwrap_or(0)) / 255.0);
    if let Some(sub) = overlay.and_then(|ov| sample_overlay_rgba(ov, px, py)) {
        let sub_a = f32::from(sub[3]) / 255.0;
        let inv_a = 1.0 - sub_a;
        rgb = [
            f32::from(sub[0]) / 255.0 + rgb[0] * inv_a,
            f32::from(sub[1]) / 255.0 + rgb[1] * inv_a,
            f32::from(sub[2]) / 255.0 + rgb[2] * inv_a,
        ];
    }
    Some([f32_to_u8(rgb[0]), f32_to_u8(rgb[1]), f32_to_u8(rgb[2]), 255])
}

#[allow(clippy::cast_precision_loss)]
fn sample_bilinear_yuv_norm(
    planes: &YuvPlaneView<'_>,
    px: usize,
    py: usize,
) -> Option<(f32, [f32; 2])> {
    let is_10 = planes.depth == 10;
    let denom = if is_10 { 1023.0 } else { 255.0 };
    let y_raw = {
        let raw = read_luma_raw(planes.luma, planes.stride_y, px, py, is_10)?;
        let val = if is_10 { raw >> 6 } else { raw };
        (val as f32) / denom
    };

    let pos_x = ((px as f32) * 0.5 - 0.25).max(0.0);
    let pos_y = ((py as f32) * 0.5 - 0.25).max(0.0);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let bx = pos_x.floor() as usize;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let by = pos_y.floor() as usize;
    let fx = pos_x - pos_x.floor();
    let fy = pos_y - pos_y.floor();
    let x0 = bx.min(planes.ch_w - 1);
    let x1 = (bx + 1).min(planes.ch_w - 1);
    let y0 = by.min(planes.ch_h - 1);
    let y1 = (by + 1).min(planes.ch_h - 1);
    let norm_uv = |pair: [u32; 2]| -> [f32; 2] {
        if is_10 {
            [
                ((pair[0] >> 6) as f32) / 1023.0,
                ((pair[1] >> 6) as f32) / 1023.0,
            ]
        } else {
            [(pair[0] as f32) / 255.0, (pair[1] as f32) / 255.0]
        }
    };
    let c00 = norm_uv(read_chroma_raw(
        planes.chroma,
        planes.stride_uv,
        x0,
        y0,
        is_10,
    )?);
    let c10 = norm_uv(read_chroma_raw(
        planes.chroma,
        planes.stride_uv,
        x1,
        y0,
        is_10,
    )?);
    let c01 = norm_uv(read_chroma_raw(
        planes.chroma,
        planes.stride_uv,
        x0,
        y1,
        is_10,
    )?);
    let c11 = norm_uv(read_chroma_raw(
        planes.chroma,
        planes.stride_uv,
        x1,
        y1,
        is_10,
    )?);
    let uv_raw = [
        (c00[0] + (c10[0] - c00[0]) * fx) * (1.0 - fy) + (c01[0] + (c11[0] - c01[0]) * fx) * fy,
        (c00[1] + (c10[1] - c00[1]) * fx) * (1.0 - fy) + (c01[1] + (c11[1] - c01[1]) * fx) * fy,
    ];
    Some((y_raw, uv_raw))
}

#[allow(clippy::cast_precision_loss)]
fn sample_yuv_hdr_to_srgb_with_params(
    planes: &YuvPlaneView<'_>,
    px: usize,
    py: usize,
    params: &HdrParams,
    overlay: Option<&render::SubtitleOverlay>,
) -> Option<[u8; 4]> {
    let (y_raw, uv_raw) = sample_bilinear_yuv_norm(planes, px, py)?;
    let sub = overlay.and_then(|ov| sample_overlay_rgba(ov, px, py));
    Some(params.yuv_to_srgb_pixel(y_raw, uv_raw, sub, px, py))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HdrTransferKind {
    Sdr,
    Dovi5,
    Pq,
    Hlg,
}

#[allow(clippy::cast_precision_loss)]
#[derive(Clone, Copy)]
struct HdrParams {
    depth: u8,
    hdr_kind: HdrTransferKind,
    is_2020_cs: bool,
    full_range: bool,
    dither: bool,
    sdr_white_nits: f32,
    kr: f32,
    kg: f32,
    kb: f32,
    red_coeff: f32,
    blue_coeff: f32,
    red_green: f32,
    blue_green: f32,
    w_luma: [f32; 3],
    bt_peak: f32,
    bt_max_lum: f32,
    bt_max_t: f32,
    bt_ks: f32,
}

impl HdrParams {
    fn from_config(config: &render::yuv::VideoColorConfig, is_10: bool) -> Self {
        let sdr_white_nits = match config.hdr_output {
            render::yuv::HdrOutputMode::ScRgbHdr { sdr_white_nits, .. } if sdr_white_nits > 0.0 => {
                sdr_white_nits
            }
            _ => 203.0,
        };
        let raw_peak = config.mastering_max_nits.max(config.max_cll as f32);
        let src_peak_nits = if raw_peak > 0.0 {
            raw_peak.clamp(203.0, 10_000.0)
        } else {
            1000.0
        };
        let effective_matrix = match config.matrix {
            render::yuv::ColorSpaceMatrix::Unspecified if config.primaries == 9 => 9u32,
            other => other.to_u32(),
        };
        let hdr_kind = if effective_matrix == 15 {
            HdrTransferKind::Dovi5
        } else if config.transfer == 16 {
            HdrTransferKind::Pq
        } else if config.transfer == 18 {
            HdrTransferKind::Hlg
        } else {
            HdrTransferKind::Sdr
        };
        let full_range = hdr_kind == HdrTransferKind::Dovi5 || config.full_range;
        let is_2020_cs = hdr_kind == HdrTransferKind::Dovi5
            || effective_matrix == 9
            || effective_matrix == 10
            || config.primaries == 9;
        let (kr, kb) = if effective_matrix == 4 || effective_matrix == 6 {
            (0.299f32, 0.114f32)
        } else if is_2020_cs {
            (0.2627f32, 0.0593f32)
        } else {
            (0.2126f32, 0.0722f32)
        };
        let kg = 1.0 - kr - kb;
        let w_luma = if is_2020_cs {
            [0.2627f32, 0.6780, 0.0593]
        } else {
            [0.2126f32, 0.7152, 0.0722]
        };
        let bt_peak = src_peak_nits.max(203.0);
        let bt_max_lum = pq_oetf_from_nits(bt_peak).max(1e-6);
        let bt_max_tgt = pq_oetf_from_nits(203.0);
        let bt_max_t = (bt_max_tgt / bt_max_lum).clamp(0.0, 1.0);
        let bt_ks = (1.5 * bt_max_t - 0.5).max(0.0);
        Self {
            depth: if is_10 { 10 } else { 8 },
            hdr_kind,
            is_2020_cs,
            full_range,
            dither: config.dither,
            sdr_white_nits,
            kr,
            kg,
            kb,
            red_coeff: 2.0 * (1.0 - kr),
            blue_coeff: 2.0 * (1.0 - kb),
            red_green: -2.0 * kr * (1.0 - kr) / kg,
            blue_green: -2.0 * kb * (1.0 - kb) / kg,
            w_luma,
            bt_peak,
            bt_max_lum,
            bt_max_t,
            bt_ks,
        }
    }

    #[inline]
    #[allow(clippy::excessive_precision)]
    fn sample_rgb_nits(&self, y_raw: f32, uv_raw: [f32; 2]) -> [f32; 3] {
        let is_10 = self.depth == 10;
        let (luma_norm, chroma_b, chroma_r) = if self.full_range {
            let uv_center = if is_10 { 512.0 / 1023.0 } else { 128.0 / 255.0 };
            (y_raw, uv_raw[0] - uv_center, uv_raw[1] - uv_center)
        } else if is_10 {
            (
                (y_raw - 64.0 / 1023.0) * (1023.0 / 876.0),
                (uv_raw[0] - 512.0 / 1023.0) * (1023.0 / 896.0),
                (uv_raw[1] - 512.0 / 1023.0) * (1023.0 / 896.0),
            )
        } else {
            (
                (y_raw - 16.0 / 255.0) * (255.0 / 219.0),
                (uv_raw[0] - 128.0 / 255.0) * (255.0 / 224.0),
                (uv_raw[1] - 128.0 / 255.0) * (255.0 / 224.0),
            )
        };
        if self.hdr_kind == HdrTransferKind::Dovi5 {
            let i_v = luma_norm.clamp(0.0, 1.0);
            let lp = (i_v + 0.097_569 * chroma_b + 0.205_226 * chroma_r).clamp(0.0, 1.0);
            let mp = (i_v - 0.113_876 * chroma_b + 0.133_217 * chroma_r).clamp(0.0, 1.0);
            let sp = (i_v + 0.032_615 * chroma_b - 0.676_887 * chroma_r).clamp(0.0, 1.0);
            let lms_l = pq_eotf_nits(lp);
            let lms_m = pq_eotf_nits(mp);
            let lms_s = pq_eotf_nits(sp);
            return [
                3.436_606_7 * lms_l - 2.506_452_1 * lms_m + 0.069_845_4 * lms_s,
                -0.791_329_6 * lms_l + 1.983_600_5 * lms_m - 0.192_270_9 * lms_s,
                -0.025_949_9 * lms_l - 0.098_913_7 * lms_m + 1.124_863_6 * lms_s,
            ];
        }
        let rgb_enc = [
            (luma_norm + self.red_coeff * chroma_r).clamp(0.0, 1.0),
            (luma_norm + self.blue_green * chroma_b + self.red_green * chroma_r).clamp(0.0, 1.0),
            (luma_norm + self.blue_coeff * chroma_b).clamp(0.0, 1.0),
        ];
        match self.hdr_kind {
            HdrTransferKind::Pq => rgb_enc.map(pq_eotf_nits),
            HdrTransferKind::Hlg => {
                let scene = rgb_enc.map(hlg_inv_oetf);
                let ys = (scene[0] * self.kr + scene[1] * self.kg + scene[2] * self.kb).max(0.0);
                let gain = if ys > 1e-7 {
                    1000.0 * ys.powf(0.2)
                } else {
                    0.0
                };
                scene.map(|c| c * gain)
            }
            HdrTransferKind::Sdr | HdrTransferKind::Dovi5 => {
                rgb_enc.map(|c| srgb_to_linear_chan(c) * self.sdr_white_nits)
            }
        }
    }

    #[inline]
    fn tone_map_and_blend_srgb(
        &self,
        rgb_nits: [f32; 3],
        sub: Option<[u8; 4]>,
        px: usize,
        py: usize,
    ) -> [u8; 4] {
        let mut rgb_lin = if self.hdr_kind == HdrTransferKind::Sdr {
            rgb_nits.map(|c| c.max(0.0) / self.sdr_white_nits.max(1.0))
        } else {
            let clamped = rgb_nits.map(|c| c.max(0.0));
            let lum = (clamped[0] * self.w_luma[0]
                + clamped[1] * self.w_luma[1]
                + clamped[2] * self.w_luma[2])
                .max(1e-6);
            let sdr_lum = if self.bt_peak <= 204.0 {
                lum.clamp(0.0, 203.0)
            } else {
                let e1 = (pq_oetf_from_nits(lum) / self.bt_max_lum).clamp(0.0, 1.0);
                let mut e2 = e1;
                if e1 >= self.bt_ks && (1.0 - self.bt_ks) > 1e-6 {
                    let interp = ((e1 - self.bt_ks) / (1.0 - self.bt_ks)).clamp(0.0, 1.0);
                    let t2 = interp * interp;
                    let t3 = t2 * interp;
                    e2 = (2.0 * t3 - 3.0 * t2 + 1.0) * self.bt_ks
                        + (t3 - 2.0 * t2 + interp) * (1.0 - self.bt_ks)
                        + (-2.0 * t3 + 3.0 * t2) * self.bt_max_t;
                }
                pq_eotf_nits(e2 * self.bt_max_lum)
            };
            let k = sdr_lum / (lum * 203.0);
            clamped.map(|c| c * k)
        };

        if self.is_2020_cs {
            rgb_lin = bt2020_to_bt709(rgb_lin);
        }
        let l7 = (rgb_lin[0] * 0.2126 + rgb_lin[1] * 0.7152 + rgb_lin[2] * 0.0722).clamp(0.0, 1.0);
        let min_c = rgb_lin[0].min(rgb_lin[1].min(rgb_lin[2]));
        if min_c < 0.0 {
            let desat = (l7 / (l7 - min_c).max(1e-6)).clamp(0.0, 1.0);
            rgb_lin = rgb_lin.map(|c| l7 + (c - l7) * desat);
        }
        let max_c = rgb_lin[0].max(rgb_lin[1].max(rgb_lin[2]));
        if max_c > 1.0 {
            let comp = ((1.0 - l7) / (max_c - l7).max(1e-6)).clamp(0.0, 1.0);
            rgb_lin = rgb_lin.map(|c| l7 + (c - l7) * comp);
        }
        if let Some(sub) = sub {
            let sub_a = f32::from(sub[3]) / 255.0;
            if sub_a > 1e-5 {
                let inv_a = 1.0 - sub_a;
                rgb_lin = [
                    srgb_to_linear_chan(f32::from(sub[0]) / 255.0 / sub_a) * sub_a
                        + rgb_lin[0] * inv_a,
                    srgb_to_linear_chan(f32::from(sub[1]) / 255.0 / sub_a) * sub_a
                        + rgb_lin[1] * inv_a,
                    srgb_to_linear_chan(f32::from(sub[2]) / 255.0 / sub_a) * sub_a
                        + rgb_lin[2] * inv_a,
                ];
            }
        }
        let d = if self.dither {
            ign_dither_srgb(px, py)
        } else {
            0.0
        };
        [
            f32_to_u8((linear_to_srgb_chan(rgb_lin[0]) + d).clamp(0.0, 1.0)),
            f32_to_u8((linear_to_srgb_chan(rgb_lin[1]) + d).clamp(0.0, 1.0)),
            f32_to_u8((linear_to_srgb_chan(rgb_lin[2]) + d).clamp(0.0, 1.0)),
            255,
        ]
    }

    #[inline]
    fn yuv_to_srgb_pixel(
        &self,
        y_raw: f32,
        uv_raw: [f32; 2],
        sub: Option<[u8; 4]>,
        px: usize,
        py: usize,
    ) -> [u8; 4] {
        let rgb_nits = self.sample_rgb_nits(y_raw, uv_raw);
        self.tone_map_and_blend_srgb(rgb_nits, sub, px, py)
    }
}

#[inline]
#[allow(clippy::cast_precision_loss)]
fn ign_dither_srgb(px: usize, py: usize) -> f32 {
    let dot = (px as f32) * 0.067_110_56 + (py as f32) * 0.005_837_15;
    let n = (52.982_918 * dot.fract()).fract();
    (n - 0.5) / 255.0
}

fn overlay_hits_row(overlay: &render::SubtitleOverlay, py: u32) -> bool {
    if overlay.regions().is_empty() {
        let r = overlay.rect();
        r.width() > 0 && py >= r.y && py < r.bottom
    } else {
        overlay
            .regions()
            .iter()
            .any(|reg| reg.rect.width() > 0 && py >= reg.rect.y && py < reg.rect.bottom)
    }
}

fn blend_overlay_rect_sdr(
    rgba: &[u8],
    rect: render::OverlayRect,
    w: usize,
    h: usize,
    out: &mut [u8],
) {
    let rw = rect.width() as usize;
    let rh = rect.height() as usize;
    if rw == 0 || rh == 0 {
        return;
    }
    let x0 = (rect.x as usize).min(w);
    let x1 = (rect.right as usize).min(w);
    let y0 = (rect.y as usize).min(h);
    let y1 = (rect.bottom as usize).min(h);
    let rx0 = rect.x as usize;
    let ry0 = rect.y as usize;
    for py in y0..y1 {
        let ly = py - ry0;
        let Some(src_row) = rgba.get((ly * rw) * 4..((ly + 1) * rw) * 4) else {
            break;
        };
        let dst_row_off = py * w * 4;
        for px in x0..x1 {
            let lx = px - rx0;
            let s_off = lx * 4;
            let sa = src_row[s_off + 3];
            if sa == 0 {
                continue;
            }
            let d_off = dst_row_off + px * 4;
            if sa == 255 {
                out[d_off] = src_row[s_off];
                out[d_off + 1] = src_row[s_off + 1];
                out[d_off + 2] = src_row[s_off + 2];
                out[d_off + 3] = 255;
            } else {
                let sub_a = f32::from(sa) / 255.0;
                let inv_a = 1.0 - sub_a;
                out[d_off] = f32_to_u8(
                    f32::from(src_row[s_off]) / 255.0 + (f32::from(out[d_off]) / 255.0) * inv_a,
                );
                out[d_off + 1] = f32_to_u8(
                    f32::from(src_row[s_off + 1]) / 255.0
                        + (f32::from(out[d_off + 1]) / 255.0) * inv_a,
                );
                out[d_off + 2] = f32_to_u8(
                    f32::from(src_row[s_off + 2]) / 255.0
                        + (f32::from(out[d_off + 2]) / 255.0) * inv_a,
                );
                out[d_off + 3] = 255;
            }
        }
    }
}

fn render_yuv_sdr_p010_full(
    planes: &YuvPlaneView<'_>,
    width: usize,
    height: usize,
    params: &SdrParams,
    out: &mut [u8],
) -> Option<()> {
    let last_ch_x = planes.ch_w.checked_sub(1)?;
    let last_ch_row = planes.ch_h.checked_sub(1)?;
    let luma_row_bytes = width.checked_mul(2)?;
    let chroma_row_bytes = (width.saturating_sub(1) >> 1)
        .min(last_ch_x)
        .saturating_add(1)
        .checked_mul(4)?;
    let last_row = i32::try_from(last_ch_row).ok()?;
    for py in 0..height {
        let luma_off = py.checked_mul(planes.stride_y)?;
        let luma_row = planes
            .luma
            .get(luma_off..luma_off.checked_add(luma_row_bytes)?)?;
        let py_i = i32::try_from(py).ok()?;
        let y_idx = (py_i * 2 - 1) >> 2;
        let row0 = usize::try_from(y_idx.max(0)).ok()?;
        let row1 = usize::try_from((y_idx + 1).min(last_row).max(0)).ok()?;
        let chroma_off0 = row0.checked_mul(planes.stride_uv)?;
        let chroma_off1 = row1.checked_mul(planes.stride_uv)?;
        let c0_row = planes
            .chroma
            .get(chroma_off0..chroma_off0.checked_add(chroma_row_bytes)?)?;
        let c1_row = planes
            .chroma
            .get(chroma_off1..chroma_off1.checked_add(chroma_row_bytes)?)?;
        let weight = if (py & 1) != 0 { 1 } else { 3 };
        let inv_weight = 4 - weight;
        let dst_row = &mut out[py * width * 4..(py + 1) * width * 4];
        for px in 0..width {
            let y_off = px * 2;
            let y_raw = u32::from(u16::from_le_bytes([luma_row[y_off], luma_row[y_off + 1]]));
            let y10 = i32::try_from(y_raw >> 6).ok()?;
            let cx = (px >> 1).min(last_ch_x);
            let chroma_byte_off = cx * 4;
            let a0 = i32::from(
                u16::from_le_bytes([c0_row[chroma_byte_off], c0_row[chroma_byte_off + 1]]) >> 6,
            );
            let a1 = i32::from(
                u16::from_le_bytes([c0_row[chroma_byte_off + 2], c0_row[chroma_byte_off + 3]]) >> 6,
            );
            let b0 = i32::from(
                u16::from_le_bytes([c1_row[chroma_byte_off], c1_row[chroma_byte_off + 1]]) >> 6,
            );
            let b1 = i32::from(
                u16::from_le_bytes([c1_row[chroma_byte_off + 2], c1_row[chroma_byte_off + 3]]) >> 6,
            );
            let cb = ((a0 * inv_weight + b0 * weight + 2) >> 2).clamp(0, 1023) - 512;
            let cr = ((a1 * inv_weight + b1 * weight + 2) >> 2).clamp(0, 1023) - 512;
            let y_term = (y10 - params.offset10) * params.scale10;
            let off_r = cr * params.coeff10[0];
            let off_g = cr * params.coeff10[2] + cb * params.coeff10[3];
            let off_b = cb * params.coeff10[1];
            let red = ((y_term + off_r + 131_072) >> 18).clamp(0, 255);
            let green = ((y_term + off_g + 131_072) >> 18).clamp(0, 255);
            let blue = ((y_term + off_b + 131_072) >> 18).clamp(0, 255);
            let d_off = px * 4;
            dst_row[d_off] = u8::try_from(red).unwrap_or(0);
            dst_row[d_off + 1] = u8::try_from(green).unwrap_or(0);
            dst_row[d_off + 2] = u8::try_from(blue).unwrap_or(0);
            dst_row[d_off + 3] = 255;
        }
    }
    Some(())
}

fn render_yuv_sdr_nv12_full(
    planes: &YuvPlaneView<'_>,
    width: usize,
    height: usize,
    params: &SdrParams,
    out: &mut [u8],
) -> Option<()> {
    let last_ch_x = planes.ch_w.checked_sub(1)?;
    let last_ch_row = planes.ch_h.checked_sub(1)?;
    let chroma_row_bytes = (width.saturating_sub(1) >> 1)
        .min(last_ch_x)
        .saturating_add(1)
        .checked_mul(2)?;
    for py in 0..height {
        let luma_off = py.checked_mul(planes.stride_y)?;
        let luma_row = planes.luma.get(luma_off..luma_off.checked_add(width)?)?;
        let cy = (py >> 1).min(last_ch_row);
        let chroma_row_off = cy.checked_mul(planes.stride_uv)?;
        let c_row = planes
            .chroma
            .get(chroma_row_off..chroma_row_off.checked_add(chroma_row_bytes)?)?;
        let dst_row = &mut out[py * width * 4..(py + 1) * width * 4];
        for (px, &luma_byte) in luma_row.iter().enumerate().take(width) {
            let luma = i32::from(luma_byte);
            let uv_off = (px >> 1).min(last_ch_x) * 2;
            let cb = i32::from(c_row[uv_off]) - 128;
            let cr = i32::from(c_row[uv_off + 1]) - 128;
            let val = ((luma - params.offset8) * params.scale8) >> 13;
            let red = (val + ((cr * params.coeff8[0]) >> 13)).clamp(0, 255);
            let green = (val + ((cr * params.coeff8[2]) >> 13) + ((cb * params.coeff8[3]) >> 13))
                .clamp(0, 255);
            let blue = (val + ((cb * params.coeff8[1]) >> 13)).clamp(0, 255);
            let d_off = px * 4;
            dst_row[d_off] = u8::try_from(red).unwrap_or(0);
            dst_row[d_off + 1] = u8::try_from(green).unwrap_or(0);
            dst_row[d_off + 2] = u8::try_from(blue).unwrap_or(0);
            dst_row[d_off + 3] = 255;
        }
    }
    Some(())
}

fn render_yuv_sdr_passthrough_full(
    planes: &YuvPlaneView<'_>,
    width: usize,
    height: usize,
    config: &render::yuv::VideoColorConfig,
    overlay: Option<&render::SubtitleOverlay>,
    out: &mut [u8],
) -> Option<()> {
    let params = SdrParams::from_config(config);
    if planes.depth == 10 {
        render_yuv_sdr_p010_full(planes, width, height, &params, out)?;
    } else {
        render_yuv_sdr_nv12_full(planes, width, height, &params, out)?;
    }
    if let Some(ov) = overlay {
        if ov.regions().is_empty() {
            blend_overlay_rect_sdr(ov.rgba(), ov.rect(), width, height, out);
        } else {
            for reg in ov.regions() {
                if let Some(len) = (reg.rect.width() as usize)
                    .checked_mul(reg.rect.height() as usize)
                    .and_then(|px| px.checked_mul(4))
                    && let Some(slice) = ov.rgba().get(reg.rgba_offset..reg.rgba_offset + len)
                {
                    blend_overlay_rect_sdr(slice, reg.rect, width, height, out);
                }
            }
        }
    }
    Some(())
}

#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]
fn render_yuv_hdr_to_srgb_full(
    planes: &YuvPlaneView<'_>,
    width: usize,
    height: usize,
    config: &render::yuv::VideoColorConfig,
    overlay: Option<&render::SubtitleOverlay>,
    out: &mut [u8],
) -> Option<()> {
    let is_10 = planes.depth == 10;
    let params = HdrParams::from_config(config, is_10);
    let last_ch_x = planes.ch_w.checked_sub(1)?;
    let last_ch_row = planes.ch_h.checked_sub(1)?;
    let denom = if is_10 { 1023.0 } else { 255.0 };
    let luma_row_bytes = if is_10 { width.checked_mul(2)? } else { width };
    let chroma_row_bytes = planes.ch_w.checked_mul(if is_10 { 4 } else { 2 })?;

    for py in 0..height {
        let luma_off = py.checked_mul(planes.stride_y)?;
        let luma_row = planes
            .luma
            .get(luma_off..luma_off.checked_add(luma_row_bytes)?)?;
        let pos_y = ((py as f32) * 0.5 - 0.25).max(0.0);
        let by = pos_y.floor() as usize;
        let fy = pos_y - pos_y.floor();
        let y0 = by.min(last_ch_row);
        let y1 = (by + 1).min(last_ch_row);
        let chroma_off0 = y0.checked_mul(planes.stride_uv)?;
        let chroma_off1 = y1.checked_mul(planes.stride_uv)?;
        let c0_row = planes
            .chroma
            .get(chroma_off0..chroma_off0.checked_add(chroma_row_bytes)?)?;
        let c1_row = planes
            .chroma
            .get(chroma_off1..chroma_off1.checked_add(chroma_row_bytes)?)?;
        let row_ov =
            overlay.filter(|ov| u32::try_from(py).is_ok_and(|py_u| overlay_hits_row(ov, py_u)));
        let dst_row = &mut out[py * width * 4..(py + 1) * width * 4];

        for px in 0..width {
            let y_raw = if is_10 {
                let raw = u32::from(u16::from_le_bytes([luma_row[px * 2], luma_row[px * 2 + 1]]));
                ((raw >> 6) as f32) / denom
            } else {
                f32::from(luma_row[px]) / denom
            };
            let pos_x = ((px as f32) * 0.5 - 0.25).max(0.0);
            let bx = pos_x.floor() as usize;
            let fx = pos_x - pos_x.floor();
            let x0 = bx.min(last_ch_x);
            let x1 = (bx + 1).min(last_ch_x);
            let (c00, c10, c01, c11) = if is_10 {
                let sample = |row: &[u8], cx: usize| -> [f32; 2] {
                    let byte_off = cx * 4;
                    let u_raw = u16::from_le_bytes([row[byte_off], row[byte_off + 1]]) >> 6;
                    let v_raw = u16::from_le_bytes([row[byte_off + 2], row[byte_off + 3]]) >> 6;
                    [f32::from(u_raw) / 1023.0, f32::from(v_raw) / 1023.0]
                };
                (
                    sample(c0_row, x0),
                    sample(c0_row, x1),
                    sample(c1_row, x0),
                    sample(c1_row, x1),
                )
            } else {
                let sample = |row: &[u8], cx: usize| -> [f32; 2] {
                    let byte_off = cx * 2;
                    [
                        f32::from(row[byte_off]) / 255.0,
                        f32::from(row[byte_off + 1]) / 255.0,
                    ]
                };
                (
                    sample(c0_row, x0),
                    sample(c0_row, x1),
                    sample(c1_row, x0),
                    sample(c1_row, x1),
                )
            };
            let uv_raw = [
                (c00[0] + (c10[0] - c00[0]) * fx) * (1.0 - fy)
                    + (c01[0] + (c11[0] - c01[0]) * fx) * fy,
                (c00[1] + (c10[1] - c00[1]) * fx) * (1.0 - fy)
                    + (c01[1] + (c11[1] - c01[1]) * fx) * fy,
            ];
            let sub = row_ov.and_then(|ov| sample_overlay_rgba(ov, px, py));
            let rgba = params.yuv_to_srgb_pixel(y_raw, uv_raw, sub, px, py);
            let d_off = px * 4;
            dst_row[d_off..d_off + 4].copy_from_slice(&rgba);
        }
    }
    Some(())
}

fn deinterleave_semiplanar_uv(
    view: &YuvPlaneView<'_>,
    ch_w: usize,
    ch_h: usize,
    bps: usize,
    uv_pack_stride: usize,
    ch_size: usize,
) -> Option<(Vec<u8>, Vec<u8>)> {
    let mut u = vec![0u8; ch_size];
    let mut v = vec![0u8; ch_size];
    for row in 0..ch_h {
        let src_row = view
            .chroma
            .get(row * view.stride_uv..row * view.stride_uv + ch_w * bps * 2)?;
        for cx in 0..ch_w {
            let s = cx * bps * 2;
            let d = row * uv_pack_stride + cx * bps;
            u[d..d + bps].copy_from_slice(&src_row[s..s + bps]);
            v[d..d + bps].copy_from_slice(&src_row[s + bps..s + bps * 2]);
        }
    }
    Some((u, v))
}

fn interleave_semiplanar_uv(
    out_u: &[u8],
    out_v: &[u8],
    ch_w: usize,
    ch_h: usize,
    bps: usize,
    uv_pack_stride: usize,
) -> Option<(Vec<u8>, usize)> {
    let tight_uv_stride = ch_w.checked_mul(bps * 2)?;
    let mut packed_uv = vec![0u8; ch_h.checked_mul(tight_uv_stride)?];
    for row in 0..ch_h {
        for cx in 0..ch_w {
            let s = row * uv_pack_stride + cx * bps;
            let d = row * tight_uv_stride + cx * bps * 2;
            packed_uv[d..d + bps].copy_from_slice(&out_u[s..s + bps]);
            packed_uv[d + bps..d + bps * 2].copy_from_slice(&out_v[s..s + bps]);
        }
    }
    Some((packed_uv, tight_uv_stride))
}

fn deinterlace_semiplanar_yuv(
    curr: &YuvPlaneView<'_>,
    prev: Option<&YuvPlaneView<'_>>,
    next: Option<&YuvPlaneView<'_>>,
    w: usize,
    h: usize,
    field: render::yuv::DeinterlaceField,
) -> Option<(Vec<u8>, Vec<u8>, usize, usize)> {
    let is_10 = curr.depth == 10;
    let bps = if is_10 { 2usize } else { 1usize };
    let y_row_bytes = w.checked_mul(bps)?;
    let uv_pack_stride = curr.ch_w.checked_mul(bps)?;
    let y_size = h.checked_mul(y_row_bytes)?;
    let ch_size = curr.ch_h.checked_mul(uv_pack_stride)?;
    let deinterlace_component = |p_slice: &[u8],
                                 c_slice: &[u8],
                                 n_slice: &[u8],
                                 cw: usize,
                                 ch: usize,
                                 stride: usize,
                                 dst: &mut [u8]| {
        if is_10 {
            render::deinterlace::deinterlace_plane_u16_depth_into(
                p_slice, c_slice, n_slice, cw, ch, stride, 6, 10, field, dst,
            );
        } else {
            render::deinterlace::deinterlace_plane_u8_into(
                p_slice, c_slice, n_slice, cw, ch, stride, field, dst,
            );
        }
    };

    // Require BOTH distinct neighbors (`prev` & `next`) with matching luma/chroma strides;
    // otherwise pass `(curr, curr, curr)` so `deinterlace` uses spatial 7-Angle ESTDIF.
    let valid_temporal = prev.zip(next).filter(|(p, n)| {
        p.depth == curr.depth
            && n.depth == curr.depth
            && p.stride_y == curr.stride_y
            && n.stride_y == curr.stride_y
            && p.ch_w == curr.ch_w
            && n.ch_w == curr.ch_w
            && p.ch_h == curr.ch_h
            && n.ch_h == curr.ch_h
            && p.luma.len() >= curr.stride_y.saturating_mul(h)
            && n.luma.len() >= curr.stride_y.saturating_mul(h)
    });
    let mut packed_y = vec![0u8; curr.stride_y.checked_mul(h)?];
    let (py_in, ny_in) = valid_temporal.map_or((curr.luma, curr.luma), |(p, n)| (p.luma, n.luma));
    deinterlace_component(py_in, curr.luma, ny_in, w, h, curr.stride_y, &mut packed_y);
    if curr.stride_y != y_row_bytes {
        let mut tight_y = vec![0u8; y_size];
        for row in 0..h {
            tight_y[row * y_row_bytes..(row + 1) * y_row_bytes]
                .copy_from_slice(&packed_y[row * curr.stride_y..row * curr.stride_y + y_row_bytes]);
        }
        packed_y = tight_y;
    }

    let (cu, cv) =
        deinterleave_semiplanar_uv(curr, curr.ch_w, curr.ch_h, bps, uv_pack_stride, ch_size)?;
    let (pu, pv, nu, nv) = if let Some((p, n)) = valid_temporal
        && let (Some((pu, pv)), Some((nu, nv))) = (
            deinterleave_semiplanar_uv(p, curr.ch_w, curr.ch_h, bps, uv_pack_stride, ch_size),
            deinterleave_semiplanar_uv(n, curr.ch_w, curr.ch_h, bps, uv_pack_stride, ch_size),
        ) {
        (Some(pu), Some(pv), Some(nu), Some(nv))
    } else {
        (None, None, None, None)
    };
    let mut out_u = vec![0u8; ch_size];
    let mut out_v = vec![0u8; ch_size];
    deinterlace_component(
        pu.as_deref().unwrap_or(&cu),
        &cu,
        nu.as_deref().unwrap_or(&cu),
        curr.ch_w,
        curr.ch_h,
        uv_pack_stride,
        &mut out_u,
    );
    deinterlace_component(
        pv.as_deref().unwrap_or(&cv),
        &cv,
        nv.as_deref().unwrap_or(&cv),
        curr.ch_w,
        curr.ch_h,
        uv_pack_stride,
        &mut out_v,
    );
    let (packed_uv, tight_uv_stride) =
        interleave_semiplanar_uv(&out_u, &out_v, curr.ch_w, curr.ch_h, bps, uv_pack_stride)?;
    Some((packed_y, packed_uv, y_row_bytes, tight_uv_stride))
}

fn resolve_neighbor_yuv_view<'a>(
    hw: Option<&'a media::OwnedDisplayFrame>,
    flat: Option<&'a Vec<u8>>,
    yuv: &'a crate::video_player::ReadyYuv,
    w: usize,
    h: usize,
) -> Option<YuvPlaneView<'a>> {
    let ch_w = w.div_ceil(2);
    let ch_h = h.div_ceil(2);
    if ch_w == 0 || ch_h == 0 {
        return None;
    }
    let (luma, chroma, stride_y, stride_uv) = if let Some(owned) = hw {
        let p0 = &owned.planes[0];
        let p1 = &owned.planes[1];
        (p0.raw_slice(), p1.raw_slice(), p0.stride(), p1.stride())
    } else {
        let flat_vec = flat?;
        let stride_y = usize::try_from(yuv.strides[0]).ok()?;
        let stride_uv = usize::try_from(yuv.strides[1]).ok()?;
        let len_y = stride_y.checked_mul(h)?;
        let (luma, chroma) = flat_vec.split_at_checked(len_y)?;
        (luma, chroma, stride_y, stride_uv)
    };
    Some(YuvPlaneView {
        luma,
        chroma,
        stride_y,
        stride_uv,
        ch_w,
        ch_h,
        depth: yuv.depth,
    })
}

/// Renders an entire [`ReadyYuv`] frame into a tightly-packed native source-resolution (`w * h * 4`)
/// RGBA8 buffer, hoisting per-frame color constants outside the pixel loops and honoring
/// `yuv.deinterlace`.
fn render_ready_yuv_full_rgba(
    frame: &ReadyFrame,
    yuv: &crate::video_player::ReadyYuv,
    w: usize,
    h: usize,
    include_overlay: bool,
) -> Option<Vec<u8>> {
    if w == 0 || h == 0 {
        return None;
    }
    let total_bytes = w.checked_mul(h)?.checked_mul(4)?;
    let planes = resolve_yuv_plane_view(frame, yuv, w, h)?;
    let deint_backing = if yuv.deinterlace == render::yuv::DeinterlaceField::Off {
        None
    } else {
        let prev = resolve_neighbor_yuv_view(
            yuv.hw_prev.as_deref(),
            yuv.prev_planes.as_deref(),
            yuv,
            w,
            h,
        );
        let next = resolve_neighbor_yuv_view(
            yuv.hw_next.as_deref(),
            yuv.next_planes.as_deref(),
            yuv,
            w,
            h,
        );
        Some(deinterlace_semiplanar_yuv(
            &planes,
            prev.as_ref(),
            next.as_ref(),
            w,
            h,
            yuv.deinterlace,
        )?)
    };
    let effective_planes = if let Some((ref dy, ref duv, sy, suv)) = deint_backing {
        YuvPlaneView {
            luma: dy.as_slice(),
            chroma: duv.as_slice(),
            stride_y: sy,
            stride_uv: suv,
            ch_w: planes.ch_w,
            ch_h: planes.ch_h,
            depth: planes.depth,
        }
    } else {
        planes
    };
    let config = crate::hdr_surface::build_color_config(yuv, yuv.hdr_output);
    let overlay = if include_overlay {
        yuv.overlay.as_deref()
    } else {
        None
    };
    let mut out = vec![0u8; total_bytes];
    if matches!(
        config.hdr_output,
        render::yuv::HdrOutputMode::EncodedPassthrough
    ) {
        render_yuv_sdr_passthrough_full(&effective_planes, w, h, &config, overlay, &mut out)?;
    } else {
        render_yuv_hdr_to_srgb_full(&effective_planes, w, h, &config, overlay, &mut out)?;
    }
    Some(out)
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss
)]
fn apply_anamorphic_sar_snapshot(
    w: u32,
    h: u32,
    rgba: Vec<u8>,
    sar: (u32, u32),
    rotation_deg: i32,
) -> (u32, u32, Vec<u8>) {
    if w == 0 || h == 0 {
        return (w, h, rgba);
    }
    let norm = rotation_deg.rem_euclid(360);
    let (eff_num, eff_den) = if norm == 90 || norm == 270 {
        (sar.1, sar.0)
    } else {
        (sar.0, sar.1)
    };
    if eff_num == 0 || eff_den == 0 || eff_num == eff_den {
        return (w, h, rgba);
    }
    let (dst_w, dst_h) = if eff_num > eff_den {
        let scaled =
            (u64::from(w) * u64::from(eff_num) + u64::from(eff_den) / 2) / u64::from(eff_den);
        (u32::try_from(scaled.max(1)).unwrap_or(w), h)
    } else {
        let scaled =
            (u64::from(h) * u64::from(eff_den) + u64::from(eff_num) / 2) / u64::from(eff_num);
        (w, u32::try_from(scaled.max(1)).unwrap_or(h))
    };
    if (dst_w, dst_h) == (w, h) {
        return (w, h, rgba);
    }
    let Ok(dst_bytes) = media::checked_rgba_frame_bytes(dst_w, dst_h) else {
        return (w, h, rgba);
    };
    let sw = w as usize;
    let sh = h as usize;
    let dw = dst_w as usize;
    let dh = dst_h as usize;
    if rgba.len() != sw.saturating_mul(sh).saturating_mul(4) {
        return (w, h, rgba);
    }
    let mut out = vec![0u8; dst_bytes];
    let max_x = sw.saturating_sub(1);
    let max_y = sh.saturating_sub(1);
    let scale_x = (sw as f64) / (dw as f64);
    let scale_y = (sh as f64) / (dh as f64);
    for dy in 0..dh {
        let src_row_f = ((dy as f64 + 0.5) * scale_y - 0.5).clamp(0.0, max_y as f64);
        let y0 = (src_row_f.floor() as usize).min(max_y);
        let y1 = (y0 + 1).min(max_y);
        let fy = (src_row_f - y0 as f64) as f32;
        let row0 = &rgba[y0 * sw * 4..(y0 + 1) * sw * 4];
        let row1 = &rgba[y1 * sw * 4..(y1 + 1) * sw * 4];
        let dst_row = &mut out[dy * dw * 4..(dy + 1) * dw * 4];
        for dx in 0..dw {
            let src_col_f = ((dx as f64 + 0.5) * scale_x - 0.5).clamp(0.0, max_x as f64);
            let x0 = (src_col_f.floor() as usize).min(max_x);
            let x1 = (x0 + 1).min(max_x);
            let fx = (src_col_f - x0 as f64) as f32;
            let w00 = (1.0 - fx) * (1.0 - fy);
            let w10 = fx * (1.0 - fy);
            let w01 = (1.0 - fx) * fy;
            let w11 = fx * fy;
            let i00 = x0 * 4;
            let i10 = x1 * 4;
            let d = dx * 4;
            for c in 0..4 {
                let v = f32::from(row0[i00 + c]) * w00
                    + f32::from(row0[i10 + c]) * w10
                    + f32::from(row1[i00 + c]) * w01
                    + f32::from(row1[i10 + c]) * w11;
                dst_row[d + c] = v.round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    (dst_w, dst_h, out)
}

/// Rotates a tightly-packed `(w x h)` RGBA8 buffer clockwise by `rot_deg` (`0`, `90`, `180`, `270`).
fn rotate_rgba_cw(w: u32, h: u32, rgba: Vec<u8>, rot_deg: i32) -> (u32, u32, Vec<u8>) {
    let norm = rot_deg.rem_euclid(360);
    let wu = w as usize;
    let hu = h as usize;
    if wu == 0 || hu == 0 || rgba.len() != wu.saturating_mul(hu).saturating_mul(4) {
        return (w, h, rgba);
    }
    match norm {
        90 => {
            let mut out = vec![0u8; rgba.len()];
            for y in 0..hu {
                let dst_x = hu - 1 - y;
                let src_row = y * wu * 4;
                for x in 0..wu {
                    let s = src_row + x * 4;
                    let d = (x * hu + dst_x) * 4;
                    out[d..d + 4].copy_from_slice(&rgba[s..s + 4]);
                }
            }
            (h, w, out)
        }
        180 => {
            let mut out = vec![0u8; rgba.len()];
            for y in 0..hu {
                let dst_row = (hu - 1 - y) * wu * 4;
                let src_row = y * wu * 4;
                for x in 0..wu {
                    let s = src_row + x * 4;
                    let d = dst_row + (wu - 1 - x) * 4;
                    out[d..d + 4].copy_from_slice(&rgba[s..s + 4]);
                }
            }
            (w, h, out)
        }
        270 => {
            let mut out = vec![0u8; rgba.len()];
            for y in 0..hu {
                let src_row = y * wu * 4;
                for x in 0..wu {
                    let dst_y = wu - 1 - x;
                    let s = src_row + x * 4;
                    let d = (dst_y * hu + y) * 4;
                    out[d..d + 4].copy_from_slice(&rgba[s..s + 4]);
                }
            }
            (h, w, out)
        }
        _ => (w, h, rgba),
    }
}

fn resolve_yuv_plane_view<'a>(
    frame: &'a ReadyFrame,
    yuv: &'a crate::video_player::ReadyYuv,
    w: usize,
    h: usize,
) -> Option<YuvPlaneView<'a>> {
    let ch_w = w.div_ceil(2);
    let ch_h = h.div_ceil(2);
    if ch_w == 0 || ch_h == 0 {
        return None;
    }
    // Sample directly from stride-padded `OwnedDisplayFrame` planes via `raw_slice()` + `stride()`
    // with zero full-plane copies and zero `Vec` allocations.
    let (luma, chroma, stride_y, stride_uv) = if let Some(owned) = yuv.hw_frame.as_deref() {
        let p0 = &owned.planes[0];
        let p1 = &owned.planes[1];
        (p0.raw_slice(), p1.raw_slice(), p0.stride(), p1.stride())
    } else {
        let stride_y = usize::try_from(yuv.strides[0]).ok()?;
        let stride_uv = usize::try_from(yuv.strides[1]).ok()?;
        let len_y = stride_y.checked_mul(h)?;
        let (luma, chroma) = frame.hw_plane_bytes().split_at_checked(len_y)?;
        (luma, chroma, stride_y, stride_uv)
    };
    Some(YuvPlaneView {
        luma,
        chroma,
        stride_y,
        stride_uv,
        ch_w,
        ch_h,
        depth: yuv.depth,
    })
}

fn sample_ready_yuv_rgba(
    frame: &ReadyFrame,
    yuv: &crate::video_player::ReadyYuv,
    w: usize,
    h: usize,
    px: usize,
    py: usize,
) -> Option<[u8; 4]> {
    let planes = resolve_yuv_plane_view(frame, yuv, w, h)?;
    let config = crate::hdr_surface::build_color_config(yuv, yuv.hdr_output);
    let overlay = yuv.overlay.as_deref();
    if matches!(
        config.hdr_output,
        render::yuv::HdrOutputMode::EncodedPassthrough
    ) {
        let params = SdrParams::from_config(&config);
        sample_yuv_sdr_passthrough_with_params(&planes, px, py, &params, overlay)
    } else {
        let params = HdrParams::from_config(&config, planes.depth == 10);
        sample_yuv_hdr_to_srgb_with_params(&planes, px, py, &params, overlay)
    }
}

fn sample_ready_yuv_patch_9x9(
    frame: &ReadyFrame,
    yuv: &crate::video_player::ReadyYuv,
    w: usize,
    h: usize,
    cx: usize,
    cy: usize,
    out: &mut [[u8; 4]; 81],
) -> Option<()> {
    let planes = resolve_yuv_plane_view(frame, yuv, w, h)?;
    let config = crate::hdr_surface::build_color_config(yuv, yuv.hdr_output);
    let overlay = yuv.overlay.as_deref();
    if matches!(
        config.hdr_output,
        render::yuv::HdrOutputMode::EncodedPassthrough
    ) {
        let params = SdrParams::from_config(&config);
        for (dy_idx, dy) in (-4isize..=4).enumerate() {
            let py = cy.saturating_add_signed(dy).min(h - 1);
            for (dx_idx, dx) in (-4isize..=4).enumerate() {
                let px = cx.saturating_add_signed(dx).min(w - 1);
                out[dy_idx * 9 + dx_idx] =
                    sample_yuv_sdr_passthrough_with_params(&planes, px, py, &params, overlay)?;
            }
        }
    } else {
        let params = HdrParams::from_config(&config, planes.depth == 10);
        for (dy_idx, dy) in (-4isize..=4).enumerate() {
            let py = cy.saturating_add_signed(dy).min(h - 1);
            for (dx_idx, dx) in (-4isize..=4).enumerate() {
                let px = cx.saturating_add_signed(dx).min(w - 1);
                out[dy_idx * 9 + dx_idx] =
                    sample_yuv_hdr_to_srgb_with_params(&planes, px, py, &params, overlay)?;
            }
        }
    }
    Some(())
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
    fn verified_cfr(&self) -> Option<(u64, u64)> {
        self.source.verified_cfr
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
    fn capture_snapshot_rgba(&mut self, frame: u32, raw: bool) -> Option<(u32, u32, Vec<u8>)> {
        if !self.snapshot_ready(frame, raw) {
            self.wait_exact_frame_for_snapshot(frame, raw);
        }
        let rot_deg = self.effective_rotation_deg();
        if let Some(ref f) = self.latest
            && self.snapshot_ready(frame, raw)
        {
            if let Some(ref yuv) = f.yuv {
                let w = usize::try_from(f.width).ok()?;
                let h = usize::try_from(f.height).ok()?;
                let rgba = render_ready_yuv_full_rgba(f, yuv, w, h, !raw)?;
                let (rw, rh, rot) = rotate_rgba_cw(f.width, f.height, rgba, rot_deg);
                return Some(if raw {
                    (rw, rh, rot)
                } else {
                    apply_anamorphic_sar_snapshot(rw, rh, rot, self.sar, rot_deg)
                });
            }
            let expected = usize::try_from(self.width)
                .ok()
                .and_then(|w| {
                    usize::try_from(self.height)
                        .ok()
                        .and_then(|h| w.checked_mul(h))
                })
                .and_then(|px| px.checked_mul(4));
            if !raw
                && f.width == self.width
                && f.height == self.height
                && expected.is_some_and(|exp| exp > 0 && f.software_rgba().len() == exp)
            {
                let rgba = f.software_rgba().to_vec();
                let (rw, rh, rot) = rotate_rgba_cw(self.width, self.height, rgba, rot_deg);
                return Some(apply_anamorphic_sar_snapshot(
                    rw, rh, rot, self.sar, rot_deg,
                ));
            }
        }
        if !raw {
            return None;
        }
        if let Some((sw_w, sw_h, rgba)) = self.handle.snapshot_clean_sw_rgba(frame as usize) {
            return Some(rotate_rgba_cw(sw_w, sw_h, rgba, rot_deg));
        }
        let expected = usize::try_from(self.width)
            .ok()
            .and_then(|w| {
                usize::try_from(self.height)
                    .ok()
                    .and_then(|h| w.checked_mul(h))
            })
            .and_then(|px| px.checked_mul(4))?;
        let mut src = self.raw_frame_source()?;
        let mut buf = Vec::new();
        if src.read_raw_rgba_frame(frame, &mut buf) && buf.len() == expected {
            return Some(rotate_rgba_cw(self.width, self.height, buf, rot_deg));
        }
        None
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
    fn snapshot_overlay_current(&self) -> bool {
        self.latest
            .as_ref()
            .is_some_and(|f| self.handle.snapshot_overlay_current(f.generation))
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
    fn prefetch_frame(&mut self, frame: u32) {
        let _ = self.handle.prefetch_frame(frame as usize);
    }
    fn seek_and_present_frame(&mut self, frame: u32) {
        if self.presented_frame() == Some(frame) && self.presented_frame_exact(frame) {
            return;
        }
        self.send_frame_request(frame, false, false);
        let _ = self.handle.wait_frame_arrival(
            frame as usize,
            self.frame_request,
            std::time::Duration::from_millis(30),
        );
        let mut deferred = std::mem::take(&mut self.deferred_events);
        let mut events = self.handle.drain_events().into_iter().peekable();
        while let Some(evt) = events.next() {
            self.handle_player_event(evt, &mut events, &mut deferred);
        }
        self.adopt_uploaded_frame();
        self.deferred_events = deferred;
    }
    fn request_playback_frame(&mut self, frame: u32) {
        self.send_frame_request(frame, true, self.gpu.is_some());
    }
    fn set_subtitles(&mut self, ass_text: String) {
        let non_empty = !ass_text.trim().is_empty();
        if self.handle.queue_ass_memory(ass_text).is_ok() {
            self.playback_snapshot = false;
            self.has_loaded_static_header = non_empty;
        }
    }
    fn set_subtitles_with_epoch(&mut self, ass_text: String, epoch: u64) {
        let non_empty = !ass_text.trim().is_empty();
        if self.subtitle_epoch.is_none_or(|last| epoch > last)
            && self.handle.queue_ass_memory(ass_text).is_ok()
        {
            self.subtitle_epoch = Some(epoch);
            self.playback_snapshot = false;
            self.has_loaded_static_header = non_empty;
        }
    }
    fn set_subtitles_events_raw_with_epoch(&mut self, events_text: String, epoch: u64) -> bool {
        NativeVideo::set_subtitles_events_raw_with_epoch(self, events_text, epoch)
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
        self.has_loaded_static_header = true;
        true
    }
    fn invalidate_static_subtitle_header(&mut self) {
        NativeVideo::invalidate_static_subtitle_header(self);
    }
    fn set_playback_events_raw_with_epoch(&mut self, events_raw: String, epoch: u64) -> bool {
        NativeVideo::set_playback_events_raw_with_epoch(self, events_raw, epoch)
    }
    fn set_playback_subtitles_arc_with_epoch(
        &mut self,
        script: Arc<ass_core::ScriptFile>,
        edit: Option<(usize, &str)>,
        reuse_snapshot: bool,
        epoch: u64,
    ) -> bool {
        NativeVideo::set_playback_subtitles_arc_with_epoch(
            self,
            script,
            edit,
            reuse_snapshot,
            epoch,
        )
    }
    fn sample_aspect_ratio(&self) -> (u32, u32) {
        self.sar
    }
    fn source_color_tags(&self) -> Option<(i32, i32)> {
        Some((self.source.colorspace, self.source.color_range))
    }
    fn display_rotation_deg(&self) -> i32 {
        self.effective_rotation_deg()
    }
    fn set_manual_rotation_override(&mut self, rotation_deg: Option<i32>) {
        Self::set_manual_rotation_override(self, rotation_deg);
    }
    fn snapshot_applied_rotation_deg(&self) -> i32 {
        Self::snapshot_applied_rotation_deg(self)
    }
    fn set_hdr_display_mode(&mut self, mode: settings::HdrDisplayMode) {
        if self.hdr_mode != mode {
            self.hdr_mode = mode;
            self.update_presentation(PlayerCmd::SetHdrMode(mode));
        }
    }
    fn set_deinterlace_mode(&mut self, mode: settings::DeinterlaceMode) {
        if self.deinterlace_mode != mode {
            self.deinterlace_mode = mode;
            self.update_presentation(PlayerCmd::SetDeinterlaceMode(mode));
        }
    }

    fn set_frame_cache_max_mb(&mut self, max_mb: u64) {
        NativeVideo::set_frame_cache_max_mb(self, max_mb);
    }

    fn sample_current_uv_rgba(&self, u: f32, v: f32) -> Option<[u8; 4]> {
        Self::sample_current_uv_rgba(self, u, v).map(|(px, _, _)| px)
    }

    fn sample_current_uv_patch_9x9(&self, u: f32, v: f32) -> Option<[[u8; 4]; 81]> {
        Self::sample_current_uv_patch_9x9(self, u, v)
    }

    fn sample_pixel_uv_rgba(&self, frame: u32, u: f64, v: f64) -> Option<[u8; 4]> {
        if !u.is_finite() || !v.is_finite() {
            return None;
        }
        if self
            .latest
            .as_ref()
            .is_some_and(|f| f.frame_index == frame as usize)
        {
            #[allow(clippy::cast_possible_truncation)]
            if let Some((px, _, _)) = self.sample_current_uv_rgba(u as f32, v as f32) {
                return Some(px);
            }
        }
        let w = usize::try_from(self.width).ok()?;
        let h = usize::try_from(self.height).ok()?;
        if w == 0 || h == 0 {
            return None;
        }
        #[allow(clippy::cast_possible_truncation)]
        let px = usize::try_from((u.clamp(0.0, 0.999_999) * w as f64).floor() as i64)
            .unwrap_or(w - 1)
            .min(w - 1);
        #[allow(clippy::cast_possible_truncation)]
        let py = usize::try_from((v.clamp(0.0, 0.999_999) * h as f64).floor() as i64)
            .unwrap_or(h - 1)
            .min(h - 1);
        let rgba = self
            .frame_rgba(frame)
            .or_else(|| self.raw_frame_rgba(frame))?;
        let off = py.checked_mul(w)?.checked_add(px)?.checked_mul(4)?;
        let slice = rgba.get(off..off + 4)?;
        Some([slice[0], slice[1], slice[2], slice[3]])
    }
    fn technical_details(&self) -> Option<VideoTechDetails> {
        let mut details = VideoTechDetails {
            decoder_name: "BestSource",
            codec_name: String::new(),
            pixel_format: "RGBA8 (Software)".to_owned(),
            actual_color_matrix: match self.source.colorspace {
                0 => "RGB",
                1 => "BT.709",
                4 => "FCC",
                5 | 6 => "BT.601",
                7 => "SMPTE 240M",
                9 | 10 => "BT.2020",
                15 => "Dolby Vision IPT-C2",
                _ => "",
            }
            .to_owned(),
            actual_color_range: match self.source.color_range {
                1 => "Limited",
                2 => "Full",
                _ => "",
            }
            .to_owned(),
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
    fn notify_display_change(&mut self) {
        Self::notify_display_change(self);
    }
    fn last_subtitle_epoch(&self) -> u64 {
        self.subtitle_epoch.unwrap_or(0)
    }
    fn poll(&mut self, out: &mut Vec<MediaEvent>) {
        if self.gpu.as_ref().is_some_and(GpuPreview::has_device_error) {
            self.trigger_gpu_software_fallback(
                None,
                "GPU preview device error; falling back to software rendering.".to_owned(),
            );
        }
        if !self.deferred_events.is_empty() {
            out.append(&mut self.deferred_events);
        }
        let mut events = self.handle.drain_events().into_iter().peekable();
        while let Some(evt) = events.next() {
            self.handle_player_event(evt, &mut events, out);
        }
        self.adopt_uploaded_frame();
        if !self.deferred_events.is_empty() {
            out.append(&mut self.deferred_events);
        }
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
        let cancel = Arc::clone(&self.scene_cancel);
        let source = media::CachedLumaSource::new(
            self.video_path.clone(),
            store,
            self.track,
            self.width,
            self.height,
            self.frame_count,
        )
        .with_cancel(Arc::clone(&cancel));
        Some(Box::new(NativeSceneSourceAdapter(source, cancel)))
    }
    fn raw_frame_source(&self) -> Option<Box<dyn app_core::media::RawFrameSource>> {
        self.build_raw_frame_source(None)
    }

    fn raw_frame_source_with_cancel(
        &self,
        cancel: Arc<AtomicBool>,
    ) -> Option<Box<dyn app_core::media::RawFrameSource>> {
        self.build_raw_frame_source(Some(cancel))
    }
}

impl NativeVideo {
    fn build_raw_frame_source(
        &self,
        cancel: Option<Arc<AtomicBool>>,
    ) -> Option<Box<dyn app_core::media::RawFrameSource>> {
        if self.width == 0 || self.height == 0 || self.frame_count == 0 {
            return None;
        }
        let store = media::IndexStore::default_location().map(|mut s| {
            s.set_max_bytes(self.index_cache_max_mb.saturating_mul(1024 * 1024));
            s
        });
        let mut source = media::CachedRgbaSource::new(
            self.video_path.clone(),
            store,
            self.track,
            self.width,
            self.height,
            self.frame_count,
        );
        if let Some(flag) = cancel {
            source = source.with_cancel(flag);
        }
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

struct NativeSceneSourceAdapter(media::CachedLumaSource, Arc<AtomicBool>);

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

    fn cancel_flag(&self) -> Option<Arc<AtomicBool>> {
        Some(Arc::clone(&self.1))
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
    fn w19_snapshot_rejects_pre_edit_overlay_on_the_same_frame() {
        let dir = tempfile::tempdir().unwrap();
        // No decoder: a queued redraw cannot supply a replacement. Inject the two
        // old frames explicitly so the regression does not depend on timing.
        let mut video = NativeVideo::open(
            &dir.path().join("missing.mkv"),
            &egui::Context::default(),
            String::new(),
            Arc::default(),
        )
        .unwrap();
        video.width = 2;
        video.height = 2;
        video.frame_count = 1;
        let old_frame = |request| ReadyFrame {
            generation: 1,
            request,
            frame_index: 0,
            pts_ms: 0,
            source_pts: None,
            exact: true,
            width: 2,
            height: 2,
            rgba: vec![60; 16],
            preview_image: None,
            yuv: None,
            decode_ms: 0.0,
            render_ms: 0.0,
        };
        video.queue_frame(old_frame(0));
        assert_eq!(video.capture_snapshot_rgba(0, false).unwrap().2, [60; 16]);
        video.set_subtitles_with_epoch(String::new(), 1);
        video.queue_frame(old_frame(0));
        assert!(
            video.presented_frame_exact(0),
            "keep the preview while waiting"
        );
        assert!(
            video.capture_snapshot_rgba(0, false).is_none(),
            "exported old overlay"
        );
    }

    #[test]
    fn w19_snapshot_rejects_in_flight_frames_after_display_changes() {
        let dir = tempfile::tempdir().unwrap();
        let mut video = NativeVideo::open(
            &dir.path().join("missing.mkv"),
            &egui::Context::default(),
            String::new(),
            Arc::default(),
        )
        .unwrap();
        let frame = |request| ReadyFrame {
            generation: request,
            request,
            frame_index: 0,
            pts_ms: 0,
            source_pts: None,
            exact: true,
            width: 2,
            height: 2,
            rgba: vec![60; 16],
            preview_image: None,
            yuv: None,
            decode_ms: 0.0,
            render_ms: 0.0,
        };
        video.width = 2;
        video.height = 2;
        video.frame_count = 1;
        for i in 0..3 {
            let old = video.frame_request;
            video.queue_frame(frame(old));
            assert!(video.presented_frame_exact(0));
            match i {
                0 => video.set_manual_rotation_override(Some(90)),
                1 => video.set_hdr_display_mode(settings::HdrDisplayMode::ToneMapSdr),
                _ => video.set_deinterlace_mode(settings::DeinterlaceMode::TopFieldFirst),
            }
            assert!(!video.presented_frame_exact(0));
            video.queue_frame(frame(old));
            assert!(!video.presented_frame_exact(0));
            assert!(video.capture_snapshot_rgba(0, false).is_none());
        }
    }

    fn fixture_decoders(path: &Path) -> [Box<dyn media::VideoProvider>; 3] {
        let opts = media::BestSourceOptions {
            track: -1,
            threads: 1,
            cache: media::IndexCache::Disabled,
        };
        [
            Box::new(media::QuickVideo::open(path, -1, 1).unwrap()),
            Box::new(media::BestSourceProvider::open(path, &opts).unwrap()),
            Box::new(
                media::FfmsVideo::open_with_progress(path, &AtomicBool::new(false), |_, _| {})
                    .unwrap(),
            ),
        ]
    }

    // Generate each clip with ffmpeg -f lavfi -i color=c=gray:s=320x180:r=RATE:d=3
    // -pix_fmt yuv420p -c:v libx264 -bf 0 NAME.mp4 using the fractions below.
    // For vfr.mp4 use RATE=24 and add -vf "select='not(eq(n,50))'" -fps_mode vfr.
    #[test]
    #[ignore = "set W23_CFR_FIXTURES to the six synthetic CORE-05 clips"]
    fn w23_microdvd_verified_index_only_on_real_decoders() {
        let dir = std::path::PathBuf::from(std::env::var_os("W23_CFR_FIXTURES").unwrap());
        let tmp = tempfile::tempdir().unwrap();
        let sub = tmp.path().join("headerless.sub");
        std::fs::write(&sub, "{86400}{86424}hour\n").unwrap();
        let mut errors = Vec::new();
        for (name, expected) in [
            ("film", Some((24_u64, 1_u64))),
            ("pal", Some((25, 1))),
            ("film-ntsc", Some((24000, 1001))),
            ("ntsc", Some((30000, 1001))),
            ("odd", Some((12345, 512))),
            ("vfr", None),
        ] {
            for decoder in fixture_decoders(&dir.join(format!("{name}.mp4"))) {
                let mut provider = NativeVideo::open(
                    &tmp.path().join("placeholder.mkv"),
                    &egui::Context::default(),
                    String::new(),
                    Arc::default(),
                )
                .unwrap();
                provider.adopt(decoder.info()).unwrap();
                // Even true CFR has a dense PTS table; don't change playback classification.
                assert_eq!(provider.timecodes().cfr_rational(), None);
                let mut app = app_core::EditorApp::new_without_demo_media(
                    ass_core::ScriptFile::new_default(),
                );
                app.attach_video_provider(Box::new(provider), None);
                app_core::file_menu::open_subtitle_interactive(&mut app, &sub, None).unwrap();
                let offered = app.shell.file_menu.microdvd_video_rate;
                let want = if decoder.kind() == media::ProviderKind::Quick {
                    None
                } else {
                    expected
                };
                let ok = match (offered, want) {
                    (None, None) => true,
                    (Some((n, d)), Some((a, b))) => n * b == d * a,
                    _ => false,
                };
                if !ok {
                    errors.push(format!(
                        "{name} {:?} nominal={}/{} offered={offered:?}, expected={want:?}",
                        decoder.kind(),
                        decoder.info().fps_num,
                        decoder.info().fps_den
                    ));
                }
            }
        }
        assert!(errors.is_empty(), "{}", errors.join("\n"));
    }

    // FFmpeg fixture recipe: docs/w23-media-geometry.md. Use only the first
    // VideoReady (no separate rotation event) to cover split delivery across polls.
    #[test]
    #[ignore = "set W23_SAR_FIXTURES to the generated four-clip folder"]
    fn w23_sar_source_tags_on_first_ready_across_decoders() {
        let dir = std::path::PathBuf::from(std::env::var_os("W23_SAR_FIXTURES").unwrap());
        let cases = [
            ("sar64x45.mp4", 0, "1024x576", "TV.709"),
            ("sar64x45-rot90.mp4", 270, "576x1024", "TV.709"),
            ("sar64x45-rot270.mp4", 90, "576x1024", "TV.709"),
            ("square-hd-601-pc.mp4", 0, "1280x720", "PC.601"),
        ];
        let mut failures = Vec::new();
        let tmp = tempfile::tempdir().unwrap();
        for (name, deg, size, matrix) in cases {
            let path = dir.join(name);
            for decoder in fixture_decoders(&path) {
                let mut provider = NativeVideo::open(
                    &tmp.path().join("placeholder.mkv"),
                    &egui::Context::default(),
                    String::new(),
                    Arc::default(),
                )
                .unwrap();
                let info = decoder.info().clone();
                let metadata_deg = decoder.stream_metadata().rotation_deg;
                let mut out = Vec::new();
                provider.handle_player_event(
                    PlayerEvent::VideoReady {
                        info,
                        file_name: name.to_owned(),
                    },
                    &mut Vec::new().into_iter().peekable(),
                    &mut out,
                );
                assert!(
                    out.iter()
                        .any(|event| matches!(event, MediaEvent::VideoReady(_)))
                );
                let rotation = provider.display_rotation_deg();
                let raw = "[Script Info]\nPlayResX: 1920\nPlayResY: 1080\nYCbCr Matrix: TV.601\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,probe\n";
                let mut app =
                    app_core::EditorApp::new_without_demo_media(ass_core::parse_ass(raw).value);
                app.shell.settings.video.check_script_res = 1;
                app.attach_video_provider(Box::new(provider), Some(path.clone()));
                let prompt = &app.shell.ycbcr_mismatch;
                if prompt.video_res != size
                    || prompt.video_matrix.as_str() != matrix
                    || rotation != deg
                    || metadata_deg != deg
                {
                    failures.push(format!(
                        "{name} {:?}: stream={metadata_deg} first={rotation} {} {} expected {deg} {size} {matrix}",
                        decoder.kind(),prompt.video_res,prompt.video_matrix.as_str()
                    ));
                }
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    #[ignore = "set W23_SAR_FIXTURES to the generated color controls"]
    fn w23_sar_unknown_color_never_rewrites_script_on_video_routes() {
        let dir = std::path::PathBuf::from(std::env::var_os("W23_SAR_FIXTURES").unwrap());
        let tmp = tempfile::tempdir().unwrap();
        let mut failures = Vec::new();
        for name in [
            "untagged-rawvideo.mkv",
            "matrix-only-rawvideo.mkv",
            "range-only.mkv",
            "unsupported.mkv",
        ] {
            let path = dir.join(name);
            for decoder in fixture_decoders(&path) {
                let info = decoder.info();
                for command in [
                    "dialog/mismatch/resample",
                    "dialog/mismatch/header_only",
                    "auto",
                ] {
                    let mut provider = NativeVideo::open(
                        &tmp.path().join("placeholder.mkv"),
                        &egui::Context::default(),
                        String::new(),
                        Arc::default(),
                    )
                    .unwrap();
                    provider.adopt(info).unwrap();
                    let raw = "[Script Info]\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\nYCbCr Matrix: PC.709\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,{\\pos(240,120)\\1c&H123456&}probe\n";
                    let mut app =
                        app_core::EditorApp::new_without_demo_media(ass_core::parse_ass(raw).value);
                    app.shell.settings.video.check_script_res =
                        if command == "auto" { 3 } else { 1 };
                    app.attach_video_provider(Box::new(provider), Some(path.clone()));
                    app.shell.sync_resample_extra_from_doc();
                    let details = &app.shell.video_details;
                    let unknown = app.shell.catalog.get("dlg-video-color-unknown").unwrap();
                    if info.source.color_range == 0 {
                        assert_eq!(details.actual_color_range, unknown);
                    }
                    if info.source.colorspace == 2 {
                        assert_eq!(details.actual_color_matrix, unknown);
                    }
                    let resample_matrix =
                        app.shell.dialogs.resample_extra.video_ycbcr_matrix.clone();
                    if command != "auto" {
                        app.execute_command(command).unwrap();
                    }
                    let script = app.shell.doc.script();
                    let props = script.script_info().unwrap();
                    let text = script.events().next().unwrap().text();
                    let expected = if command == "dialog/mismatch/header_only" {
                        r"\pos(240,120)"
                    } else {
                        r"\pos(40,20)"
                    };
                    assert_eq!(props.get("PlayResX"), Some("320"));
                    assert_eq!(props.get("PlayResY"), Some("180"));
                    assert!(text.contains(expected), "{text}");
                    let matrix = props.get("YCbCr Matrix");
                    if matrix != Some("PC.709")
                        || !text.contains("&H123456&")
                        || !resample_matrix.is_empty()
                    {
                        failures.push(format!(
                            "{name} {:?} {:?} {command} matrix={matrix:?} offered={resample_matrix:?} event={text}",
                            decoder.kind(),info.source
                        ));
                    }
                }
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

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

    #[test]
    fn opus4_native_video_playback_events_raw_requires_loaded_header_then_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let mut provider = NativeVideo::open(
            &dir.path().join("missing.mkv"),
            &egui::Context::default(),
            String::new(),
            Arc::default(),
        )
        .unwrap();
        // Empty initial ASS means no static header is loaded yet -> falls back (`false`).
        assert!(!provider.set_playback_events_raw_with_epoch(
            "Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,A\n".to_owned(),
            1
        ));

        // Loading full script marks header ready.
        let script = Arc::new(ass_core::parse_ass("[Script Info]\nScriptType: v4.00+\n").value);
        assert!(provider.set_playback_subtitles_arc_with_epoch(script, None, false, 2));
        // Now fast events-only playback push returns `true` and advances epoch without setting `playback_snapshot`.
        assert!(provider.set_playback_events_raw_with_epoch(
            "Dialogue: 0,0:00:02.00,0:00:03.00,Default,,0,0,0,,B\n".to_owned(),
            3
        ));
        assert_eq!(provider.last_subtitle_epoch(), 3);
        assert!(!provider.playback_snapshot);

        // Stale epoch is accepted as no-op (`true`), invalidating header makes next newer push return `false`.
        assert!(provider.set_playback_events_raw_with_epoch(
            "Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Old\n".to_owned(),
            2
        ));
        provider.invalidate_static_subtitle_header();
        assert!(!provider.set_playback_events_raw_with_epoch(
            "Dialogue: 0,0:00:03.00,0:00:04.00,Default,,0,0,0,,C\n".to_owned(),
            4
        ));
    }

    #[test]
    fn w14_p1_sample_current_uv_rgba_software_and_nv12_overlay() {
        let dir = tempfile::tempdir().unwrap();
        let mut provider = NativeVideo::open(
            &dir.path().join("missing.mkv"),
            &egui::Context::default(),
            String::new(),
            Arc::default(),
        )
        .unwrap();
        assert_eq!(provider.sample_current_uv_rgba(0.5, 0.5), None);

        provider.latest = Some(ReadyFrame {
            generation: 1,
            request: 1,
            frame_index: 0,
            pts_ms: 0,
            source_pts: None,
            exact: true,
            width: 2,
            height: 2,
            rgba: vec![
                10, 20, 30, 255, 40, 50, 60, 255, 70, 80, 90, 255, 100, 110, 120, 255,
            ],
            preview_image: None,
            yuv: None,
            decode_ms: 0.0,
            render_ms: 0.0,
        });
        assert_eq!(
            provider.sample_current_uv_rgba(0.75, 0.75),
            Some(([100, 110, 120, 255], 2, 2))
        );
        assert_eq!(provider.sample_current_uv_rgba(f32::NAN, 0.5), None);

        let mut ass_renderer = render::AssSubRenderer::new(4, 4).unwrap();
        let ass_script = "[Script Info]\nScriptType: v4.00+\nPlayResX: 4\nPlayResY: 4\n\
                          [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
                          Style: Default,Arial,20,&H0000FF00,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,0,0,5,0,0,0,1\n\
                          [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
                          Dialogue: 0,0:00:00.00,0:00:05.00,Default,,0,0,0,,{\\p1\\pos(2,2)}m 0 0 l 4 0 4 4 0 4{\\p0}\n";
        ass_renderer.load_ass_memory(ass_script).unwrap();
        let overlay = ass_renderer.subtitle_overlay(1_000, 4, 4);

        let mut nv12_planes = vec![235u8; 4 * 4];
        nv12_planes.extend([128u8; 4 * 2]);
        provider.latest = Some(ReadyFrame {
            generation: 2,
            request: 2,
            frame_index: 1,
            pts_ms: 40,
            source_pts: None,
            exact: true,
            width: 4,
            height: 4,
            rgba: Vec::new(),
            preview_image: None,
            yuv: Some(crate::video_player::ReadyYuv {
                depth: 8,
                strides: [4, 4],
                color: render::yuv::Color {
                    coefficients: [117_489, 138_438, 13_975, 34_925],
                    full_range: false,
                    primaries: 1,
                    transfer: 1,
                },
                props: media::VideoFrameProps {
                    colorspace: 1,
                    primaries: 1,
                    transfer: 1,
                    ..media::VideoFrameProps::default()
                },
                hdr_output: render::yuv::HdrOutputMode::EncodedPassthrough,
                deinterlace: render::yuv::DeinterlaceField::Off,
                hw_frame: None,
                hw_prev: None,
                hw_next: None,
                curr_planes: Some(Arc::new(nv12_planes)),
                prev_planes: None,
                next_planes: None,
                overlay: overlay.clone(),
            }),
            decode_ms: 0.0,
            render_ms: 0.0,
        });
        let (nv12_with_ov, nw, nh) = provider.sample_current_uv_rgba(0.5, 0.5).unwrap();
        assert_eq!((nw, nh), (4, 4));
        if overlay.as_ref().is_some_and(|ov| ov.rect().width() > 0) {
            assert!(
                nv12_with_ov[1] > 200 && nv12_with_ov[0] < 32 && nv12_with_ov[2] < 32,
                "NV12 sample must composite subtitle overlay, got {nv12_with_ov:?}"
            );
        }
        provider
            .latest
            .as_mut()
            .unwrap()
            .yuv
            .as_mut()
            .unwrap()
            .overlay = None;
        let (nv12_white, _, _) = provider.sample_current_uv_rgba(0.5, 0.5).unwrap();
        assert_eq!(nv12_white, [255, 255, 255, 255]);
    }

    #[test]
    fn w14_p1_sample_current_uv_rgba_p010() {
        let dir = tempfile::tempdir().unwrap();
        let mut provider = NativeVideo::open(
            &dir.path().join("missing.mkv"),
            &egui::Context::default(),
            String::new(),
            Arc::default(),
        )
        .unwrap();
        let mut p010_planes = Vec::with_capacity(4 * 4 * 2 + 2 * 2 * 4);
        for _ in 0..(4 * 4) {
            p010_planes.extend_from_slice(&(512u16 << 6).to_le_bytes());
        }
        for _ in 0..(2 * 2 * 2) {
            p010_planes.extend_from_slice(&(512u16 << 6).to_le_bytes());
        }
        provider.latest = Some(ReadyFrame {
            generation: 3,
            request: 3,
            frame_index: 2,
            pts_ms: 80,
            source_pts: None,
            exact: true,
            width: 4,
            height: 4,
            rgba: Vec::new(),
            preview_image: None,
            yuv: Some(crate::video_player::ReadyYuv {
                depth: 10,
                strides: [8, 8],
                color: render::yuv::Color {
                    coefficients: [117_489, 138_438, 13_975, 34_925],
                    full_range: true,
                    primaries: 1,
                    transfer: 1,
                },
                props: media::VideoFrameProps {
                    colorspace: 1,
                    primaries: 1,
                    transfer: 1,
                    ..media::VideoFrameProps::default()
                },
                hdr_output: render::yuv::HdrOutputMode::EncodedPassthrough,
                deinterlace: render::yuv::DeinterlaceField::Off,
                hw_frame: None,
                hw_prev: None,
                hw_next: None,
                curr_planes: Some(Arc::new(p010_planes)),
                prev_planes: None,
                next_planes: None,
                overlay: None,
            }),
            decode_ms: 0.0,
            render_ms: 0.0,
        });
        let (p010_gray, pw, ph) = provider.sample_current_uv_rgba(0.25, 0.25).unwrap();
        assert_eq!((pw, ph), (4, 4));
        assert!(
            (126..=130).contains(&p010_gray[0])
                && p010_gray[0] == p010_gray[1]
                && p010_gray[1] == p010_gray[2]
                && p010_gray[3] == 255,
            "P010 neutral mid-gray should sample near 128, got {p010_gray:?}"
        );
    }

    #[test]
    fn w14_6b_native_video_sample_uv_patch_9x9_and_provider_trait() {
        use app_core::media::VideoProvider;

        let dir = tempfile::tempdir().unwrap();
        let mut provider = NativeVideo::open(
            &dir.path().join("missing_patch.mkv"),
            &egui::Context::default(),
            String::new(),
            Arc::default(),
        )
        .unwrap();
        assert_eq!(
            VideoProvider::sample_current_uv_patch_9x9(&provider, 0.5, 0.5),
            None
        );

        let w = 12usize;
        let h = 12usize;
        let mut rgba = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let off = (y * w + x) * 4;
                rgba[off] = u8::try_from(x * 16).unwrap();
                rgba[off + 1] = u8::try_from(y * 16).unwrap();
                rgba[off + 2] = 77;
                rgba[off + 3] = 255;
            }
        }
        provider.latest = Some(ReadyFrame {
            generation: 1,
            request: 1,
            frame_index: 0,
            pts_ms: 0,
            source_pts: None,
            exact: true,
            width: u32::try_from(w).unwrap(),
            height: u32::try_from(h).unwrap(),
            rgba,
            preview_image: None,
            yuv: None,
            decode_ms: 0.0,
            render_ms: 0.0,
        });
        let single = VideoProvider::sample_current_uv_rgba(&provider, 0.5, 0.5).unwrap();
        let patch = VideoProvider::sample_current_uv_patch_9x9(&provider, 0.5, 0.5).unwrap();
        assert_eq!(
            patch[40], single,
            "patch center (4,4) must match exact pixel"
        );
        // Verify neighbor gradient matches spatial X/Y strides.
        assert_eq!(patch[41][0], single[0].saturating_add(16));
        assert_eq!(patch[49][1], single[1].saturating_add(16));
    }

    #[test]
    fn w14_p2_native_video_prefetch_frame_and_drop_cancels_scene_source() {
        let dir = tempfile::tempdir().unwrap();
        let mut provider = NativeVideo::open(
            &dir.path().join("missing.mkv"),
            &egui::Context::default(),
            String::new(),
            Arc::default(),
        )
        .unwrap();
        // Calling VideoProvider::prefetch_frame and seek_and_present_frame on empty/missing clip
        // exercises real trait overrides cleanly without panic or hang.
        provider.prefetch_frame(3);
        provider.seek_and_present_frame(0);
        provider.set_frame_cache_max_mb(512);
        let cancel_flag = Arc::clone(&provider.scene_cancel);
        assert!(!cancel_flag.load(Ordering::Acquire));
        drop(provider);
        assert!(cancel_flag.load(Ordering::Acquire));
    }

    #[test]
    fn w14_video_provider_forwards_cache_budget_and_samples_pixel_uv() {
        let dir = tempfile::tempdir().unwrap();
        let mut provider = NativeVideo::open(
            &dir.path().join("missing.mkv"),
            &egui::Context::default(),
            String::new(),
            Arc::default(),
        )
        .unwrap();
        VideoProvider::set_frame_cache_max_mb(&mut provider, 96);
        let mut nv12_planes = vec![235u8; 4 * 4];
        nv12_planes.extend([128u8; 4 * 2]);
        provider.latest = Some(ReadyFrame {
            generation: 1,
            request: 1,
            frame_index: 2,
            pts_ms: 80,
            source_pts: None,
            exact: true,
            width: 4,
            height: 4,
            rgba: Vec::new(),
            preview_image: None,
            yuv: Some(crate::video_player::ReadyYuv {
                depth: 8,
                strides: [4, 4],
                color: render::yuv::Color {
                    coefficients: [117_489, 138_438, 13_975, 34_925],
                    full_range: false,
                    primaries: 1,
                    transfer: 1,
                },
                props: media::VideoFrameProps {
                    colorspace: 1,
                    primaries: 1,
                    transfer: 1,
                    ..media::VideoFrameProps::default()
                },
                hdr_output: render::yuv::HdrOutputMode::EncodedPassthrough,
                deinterlace: render::yuv::DeinterlaceField::Off,
                hw_frame: None,
                hw_prev: None,
                hw_next: None,
                curr_planes: Some(Arc::new(nv12_planes)),
                prev_planes: None,
                next_planes: None,
                overlay: None,
            }),
            decode_ms: 0.0,
            render_ms: 0.0,
        });
        assert!(
            VideoProvider::frame_rgba(&provider, 2).is_none(),
            "YUV hardware path has no CPU RGBA buffer"
        );
        let px = VideoProvider::sample_pixel_uv_rgba(&provider, 2, 0.25, 0.25)
            .expect("VideoProvider::sample_pixel_uv_rgba must delegate YUV frames cleanly");
        assert_eq!(px, [255, 255, 255, 255]);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn b08_stride_padded_owned_display_frame_samples_zero_copy_nv12_and_p010() {
        const W_U32: u32 = 8;
        const H_U32: u32 = 8;
        const ROW_BYTES_10_U32: u32 = W_U32 * 2;

        let dir = tempfile::tempdir().unwrap();
        let mut provider = NativeVideo::open(
            &dir.path().join("missing_b08.mkv"),
            &egui::Context::default(),
            String::new(),
            Arc::default(),
        )
        .unwrap();

        // 1. NV12 8-bit `OwnedDisplayFrame` with `stride = row_bytes + 256` padding filled with
        //    sentinel garbage (`0xEE` / `0x11`) so using packed `yuv.strides` reads wrong rows.
        let w = W_U32 as usize;
        let h = H_U32 as usize;
        let stride_y = w + 256;
        let stride_uv = w + 256;
        let mut y_buf = vec![0xEEu8; stride_y * h];
        let mut uv_buf = vec![0x11u8; stride_uv * (h / 2)];
        for y in 0..h {
            // Top half black (Y=16), bottom half white (Y=235).
            let luma = if y < h / 2 { 16u8 } else { 235u8 };
            y_buf[y * stride_y..y * stride_y + w].fill(luma);
        }
        for cy in 0..(h / 2) {
            uv_buf[cy * stride_uv..cy * stride_uv + w].fill(128u8);
        }
        let plane_y = media::OwnedPlane::from_packed_vec(y_buf, stride_y, h).expect("y plane");
        let plane_uv =
            media::OwnedPlane::from_packed_vec(uv_buf, stride_uv, h / 2).expect("uv plane");
        let hw_nv12 = Arc::new(media::OwnedDisplayFrame {
            planes: [plane_y, plane_uv],
            width: W_U32,
            height: H_U32,
            depth: 8,
            matrix: 1,
            coefficients: [117_489, 138_438, 13_975, 34_925],
            full_range: false,
            primaries: 1,
            transfer: 1,
            pts_ms: 0,
            lookahead_budget: 0,
            interlaced_frame: false,
            top_field_first: false,
            colorspace: 1,
            max_cll: 0,
            max_fall: 0,
            mastering_max_nits: 0.0,
            rotation_deg: 0,
        });
        let ready_nv12 = ReadyFrame {
            generation: 1,
            request: 1,
            frame_index: 0,
            pts_ms: 0,
            source_pts: None,
            exact: true,
            width: W_U32,
            height: H_U32,
            rgba: Vec::new(),
            preview_image: None,
            yuv: Some(crate::video_player::ReadyYuv {
                depth: 8,
                // Packed logical strides intentionally differ from hardware `stride = row + 256`.
                strides: [W_U32, W_U32],
                color: render::yuv::Color {
                    coefficients: [117_489, 138_438, 13_975, 34_925],
                    full_range: false,
                    primaries: 1,
                    transfer: 1,
                },
                props: media::VideoFrameProps {
                    colorspace: 1,
                    primaries: 1,
                    transfer: 1,
                    ..media::VideoFrameProps::default()
                },
                hdr_output: render::yuv::HdrOutputMode::EncodedPassthrough,
                deinterlace: render::yuv::DeinterlaceField::Off,
                hw_frame: Some(Arc::clone(&hw_nv12)),
                hw_prev: None,
                hw_next: None,
                curr_planes: None,
                prev_planes: None,
                next_planes: None,
                overlay: None,
            }),
            decode_ms: 0.0,
            render_ms: 0.0,
        };
        let view = resolve_yuv_plane_view(&ready_nv12, ready_nv12.yuv.as_ref().unwrap(), w, h)
            .expect("plane view");
        assert!(std::ptr::eq(
            view.luma.as_ptr(),
            hw_nv12.planes[0].raw_slice().as_ptr()
        ));
        assert!(std::ptr::eq(
            view.chroma.as_ptr(),
            hw_nv12.planes[1].raw_slice().as_ptr()
        ));
        assert_eq!(view.stride_y, stride_y);
        assert_eq!(view.stride_uv, stride_uv);

        provider.latest = Some(ready_nv12);
        let (top_px, _, _) = provider.sample_current_uv_rgba(0.5, 0.25).expect("top");
        assert_eq!(top_px, [0, 0, 0, 255]);
        let (bot_px, _, _) = provider.sample_current_uv_rgba(0.5, 0.75).expect("bot");
        assert_eq!(bot_px, [255, 255, 255, 255]);

        let patch = provider
            .sample_current_uv_patch_9x9(0.5, 0.5)
            .expect("9x9 patch");
        // Center is (cx=4, cy=4): rows dy=-4..-1 are in top half (black), dy=0..4 in bottom (white).
        assert_eq!(patch[0], [0, 0, 0, 255]);
        assert_eq!(patch[40], [255, 255, 255, 255]);
        assert_eq!(patch[80], [255, 255, 255, 255]);

        // 2. P010 10-bit `OwnedDisplayFrame` with `stride = row_bytes + 256` padding.
        let row_bytes_10 = ROW_BYTES_10_U32 as usize;
        let stride_10 = row_bytes_10 + 256;
        let mut y10_buf = vec![0xFFu8; stride_10 * h];
        let mut uv10_buf = vec![0x00u8; stride_10 * (h / 2)];
        let mid_le = (512u16 << 6).to_le_bytes();
        for y in 0..h {
            for x in 0..w {
                let off = y * stride_10 + x * 2;
                y10_buf[off] = mid_le[0];
                y10_buf[off + 1] = mid_le[1];
            }
        }
        for cy in 0..(h / 2) {
            for cx in 0..(w / 2) {
                let off = cy * stride_10 + cx * 4;
                uv10_buf[off..off + 2].copy_from_slice(&mid_le);
                uv10_buf[off + 2..off + 4].copy_from_slice(&mid_le);
            }
        }
        let hw_p010 = Arc::new(media::OwnedDisplayFrame {
            planes: [
                media::OwnedPlane::from_packed_vec(y10_buf, stride_10, h).expect("y10"),
                media::OwnedPlane::from_packed_vec(uv10_buf, stride_10, h / 2).expect("uv10"),
            ],
            width: W_U32,
            height: H_U32,
            depth: 10,
            matrix: 1,
            coefficients: [117_489, 138_438, 13_975, 34_925],
            full_range: true,
            primaries: 1,
            transfer: 1,
            pts_ms: 40,
            lookahead_budget: 0,
            interlaced_frame: false,
            top_field_first: false,
            colorspace: 1,
            max_cll: 0,
            max_fall: 0,
            mastering_max_nits: 0.0,
            rotation_deg: 0,
        });
        provider.latest = Some(ReadyFrame {
            generation: 2,
            request: 2,
            frame_index: 1,
            pts_ms: 40,
            source_pts: None,
            exact: true,
            width: W_U32,
            height: H_U32,
            rgba: Vec::new(),
            preview_image: None,
            yuv: Some(crate::video_player::ReadyYuv {
                depth: 10,
                strides: [ROW_BYTES_10_U32, ROW_BYTES_10_U32],
                color: render::yuv::Color {
                    coefficients: [117_489, 138_438, 13_975, 34_925],
                    full_range: true,
                    primaries: 1,
                    transfer: 1,
                },
                props: media::VideoFrameProps {
                    colorspace: 1,
                    primaries: 1,
                    transfer: 1,
                    ..media::VideoFrameProps::default()
                },
                hdr_output: render::yuv::HdrOutputMode::EncodedPassthrough,
                deinterlace: render::yuv::DeinterlaceField::Off,
                hw_frame: Some(hw_p010),
                hw_prev: None,
                hw_next: None,
                curr_planes: None,
                prev_planes: None,
                next_planes: None,
                overlay: None,
            }),
            decode_ms: 0.0,
            render_ms: 0.0,
        });
        let (p010_px, _, _) = provider.sample_current_uv_rgba(0.75, 0.75).expect("p010");
        assert!(
            (126..=130).contains(&p010_px[0])
                && p010_px[0] == p010_px[1]
                && p010_px[1] == p010_px[2]
                && p010_px[3] == 255,
            "stride-padded P010 mid-gray should sample near 128, got {p010_px:?}"
        );
    }

    fn make_test_overlay_and_tiny_preview() -> (
        Arc<render::SubtitleOverlay>,
        usize,
        usize,
        Arc<egui::ColorImage>,
    ) {
        const W: u32 = 1920;
        const H: u32 = 1080;
        let mut ass_renderer = render::AssSubRenderer::new(W, H).unwrap();
        let ass_script = "[Script Info]\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\n\
                          [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
                          Style: Default,Arial,48,&H0000FF00,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,0,0,5,0,0,0,1\n\
                          [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
                          Dialogue: 0,0:00:00.00,0:00:05.00,Default,,0,0,0,,{\\p1\\pos(960,540)}m 0 0 l 80 0 80 40 0 40{\\p0}\n";
        ass_renderer.load_ass_memory(ass_script).unwrap();
        let overlay = ass_renderer
            .subtitle_overlay(1_000, W, H)
            .expect("1080p subtitle overlay");
        let ov_rect = overlay.rect();
        assert!(ov_rect.width() > 0 && ov_rect.height() > 0);
        let sub_x = (ov_rect.x + ov_rect.width() / 2) as usize;
        let sub_y = (ov_rect.y + ov_rect.height() / 2) as usize;
        let tiny_preview = Arc::new(egui::ColorImage::filled(
            [160, 90],
            egui::Color32::from_rgb(200, 10, 10),
        ));
        (overlay, sub_x, sub_y, tiny_preview)
    }

    #[test]
    fn task_a_native_1080p_nv12_snapshots_ignore_small_preview_and_rotate() {
        const W: u32 = 1920;
        const H: u32 = 1080;
        const WU: usize = W as usize;
        const HU: usize = H as usize;

        let dir = tempfile::tempdir().unwrap();
        let mut provider = NativeVideo::open(
            &dir.path().join("missing.mkv"),
            &egui::Context::default(),
            String::new(),
            Arc::default(),
        )
        .unwrap();
        provider.width = W;
        provider.height = H;

        let (overlay, sub_x, sub_y, tiny_preview) = make_test_overlay_and_tiny_preview();
        let mut nv12_planes = vec![235u8; WU * HU];
        nv12_planes.extend(std::iter::repeat_n(128u8, WU * (HU / 2)));
        let nv12_frame = ReadyFrame {
            generation: 1,
            request: 1,
            frame_index: 5,
            pts_ms: 200,
            source_pts: None,
            exact: true,
            width: W,
            height: H,
            rgba: Vec::new(),
            preview_image: Some(tiny_preview),
            yuv: Some(crate::video_player::ReadyYuv {
                depth: 8,
                strides: [W, W],
                color: render::yuv::Color {
                    coefficients: [117_489, 138_438, 13_975, 34_925],
                    full_range: false,
                    primaries: 1,
                    transfer: 1,
                },
                props: media::VideoFrameProps {
                    colorspace: 1,
                    primaries: 1,
                    transfer: 1,
                    ..media::VideoFrameProps::default()
                },
                hdr_output: render::yuv::HdrOutputMode::EncodedPassthrough,
                deinterlace: render::yuv::DeinterlaceField::Off,
                hw_frame: None,
                hw_prev: None,
                hw_next: None,
                curr_planes: Some(Arc::new(nv12_planes)),
                prev_planes: None,
                next_planes: None,
                overlay: Some(overlay),
            }),
            decode_ms: 0.0,
            render_ms: 0.0,
        };
        let nv12_yuv = nv12_frame.yuv.as_ref().unwrap();
        let nv12_sub = render_ready_yuv_full_rgba(&nv12_frame, nv12_yuv, WU, HU, true).unwrap();
        let nv12_raw = render_ready_yuv_full_rgba(&nv12_frame, nv12_yuv, WU, HU, false).unwrap();
        assert_eq!(nv12_sub.len(), 8_294_400);
        assert_eq!(nv12_raw.len(), 8_294_400);
        let sub_off = (sub_y * WU + sub_x) * 4;
        assert!(
            nv12_sub[sub_off + 1] > 200 && nv12_sub[sub_off] < 32,
            "NV12 snapshot with overlay must include green subtitle at ({sub_x},{sub_y})"
        );
        assert_eq!(&nv12_raw[sub_off..sub_off + 4], &[255, 255, 255, 255]);
        assert_eq!(&nv12_raw[0..4], &[255, 255, 255, 255]);

        provider.latest = Some(nv12_frame);
        let (sw, sh, snap_sub) = provider.capture_snapshot_rgba(5, false).unwrap();
        assert_eq!((sw, sh), (W, H));
        assert_eq!(snap_sub.len(), 8_294_400);
        let (rw, rh, snap_raw) = provider.capture_snapshot_rgba(5, true).unwrap();
        assert_eq!((rw, rh), (W, H));
        assert_eq!(snap_raw, nv12_raw);

        provider.source.rotation_deg = 90;
        let (rot_w, rot_h, rot_snap) = provider.capture_snapshot_rgba(5, false).unwrap();
        assert_eq!((rot_w, rot_h), (H, W));
        assert_eq!(rot_snap.len(), 8_294_400);
        let rot_x = HU - 1 - sub_y;
        let rot_y = sub_x;
        let rot_off = (rot_y * HU + rot_x) * 4;
        assert!(
            rot_snap[rot_off + 1] > 200 && rot_snap[rot_off] < 32,
            "rotated 90deg snapshot must move subtitle pixel to ({rot_x},{rot_y})"
        );
    }

    #[test]
    fn task_a_native_1080p_p010_hdr_snapshots_ignore_small_preview() {
        const W: u32 = 1920;
        const H: u32 = 1080;
        const WU: usize = W as usize;
        const HU: usize = H as usize;

        let (overlay, sub_x, sub_y, tiny_preview) = make_test_overlay_and_tiny_preview();
        let sub_off = (sub_y * WU + sub_x) * 4;
        let mut p010_planes = vec![0u8; WU * HU * 2 + (WU / 2) * (HU / 2) * 4];
        for px_pair in p010_planes[..WU * HU * 2].as_chunks_mut::<2>().0 {
            px_pair.copy_from_slice(&(512u16 << 6).to_le_bytes());
        }
        for uv_chunk in p010_planes[WU * HU * 2..].as_chunks_mut::<2>().0 {
            uv_chunk.copy_from_slice(&(512u16 << 6).to_le_bytes());
        }
        let p010_frame = ReadyFrame {
            generation: 2,
            request: 2,
            frame_index: 6,
            pts_ms: 240,
            source_pts: None,
            exact: true,
            width: W,
            height: H,
            rgba: Vec::new(),
            preview_image: Some(tiny_preview),
            yuv: Some(crate::video_player::ReadyYuv {
                depth: 10,
                strides: [W * 2, W * 2],
                color: render::yuv::Color {
                    coefficients: [117_489, 138_438, 13_975, 34_925],
                    full_range: false,
                    primaries: 9,
                    transfer: 16,
                },
                props: media::VideoFrameProps {
                    colorspace: 9,
                    primaries: 9,
                    transfer: 16,
                    mastering_max_nits: 1000.0,
                    ..media::VideoFrameProps::default()
                },
                hdr_output: render::yuv::HdrOutputMode::ToneMapSdr,
                deinterlace: render::yuv::DeinterlaceField::Off,
                hw_frame: None,
                hw_prev: None,
                hw_next: None,
                curr_planes: Some(Arc::new(p010_planes)),
                prev_planes: None,
                next_planes: None,
                overlay: Some(overlay),
            }),
            decode_ms: 0.0,
            render_ms: 0.0,
        };
        let p010_yuv = p010_frame.yuv.as_ref().unwrap();
        let p010_sub = render_ready_yuv_full_rgba(&p010_frame, p010_yuv, WU, HU, true).unwrap();
        let p010_raw = render_ready_yuv_full_rgba(&p010_frame, p010_yuv, WU, HU, false).unwrap();
        assert_eq!(p010_sub.len(), 8_294_400);
        assert_eq!(p010_raw.len(), 8_294_400);
        assert!(
            p010_sub[sub_off + 1] > 200 && p010_sub[sub_off] < 32,
            "P010 HDR snapshot with overlay must include green subtitle"
        );
        assert_eq!(&p010_sub[0..4], &p010_raw[0..4]);
        assert_eq!(&p010_raw[sub_off..sub_off + 4], &p010_raw[0..4]);
    }

    #[test]
    fn task_a_rotate_rgba_cw_covers_all_quadrants() {
        let src: Vec<u8> = (0..6u8).flat_map(|i| [i, i * 10, 0, 255]).collect();
        let (w0, h0, r0) = rotate_rgba_cw(3, 2, src.clone(), 0);
        assert_eq!((w0, h0, r0), (3, 2, src.clone()));
        let (w90, h90, r90) = rotate_rgba_cw(3, 2, src.clone(), 90);
        assert_eq!((w90, h90), (2, 3));
        assert_eq!(r90[0], 3);
        assert_eq!(r90[4], 0);
        let (w180, h180, r180) = rotate_rgba_cw(3, 2, src.clone(), 180);
        assert_eq!((w180, h180), (3, 2));
        assert_eq!(r180[0], 5);
        assert_eq!(r180[20], 0);
        let (w270, h270, r270) = rotate_rgba_cw(3, 2, src, 270);
        assert_eq!((w270, h270), (2, 3));
        assert_eq!(r270[0], 2);
        assert_eq!(r270[4 * 4], 0);
    }

    #[test]
    fn h14_01_cpu_p010_sdr_limited_range_endpoints_match_gpu_precision() {
        let mut planes = vec![0u8; 4 * 4 * 2 + 2 * 2 * 4];
        let fill_p010 = |buf: &mut [u8], y10: u16, u10: u16, v10: u16| {
            let (ys, uvs) = buf.split_at_mut(4 * 4 * 2);
            for chunk in ys.as_chunks_mut::<2>().0 {
                chunk.copy_from_slice(&(y10 << 6).to_le_bytes());
            }
            for chunk in uvs.as_chunks_mut::<4>().0 {
                chunk[0..2].copy_from_slice(&(u10 << 6).to_le_bytes());
                chunk[2..4].copy_from_slice(&(v10 << 6).to_le_bytes());
            }
        };
        let cfg = render::yuv::VideoColorConfig {
            coefficients: [117_489, 138_438, 13_975, 34_925],
            full_range: false,
            primaries: 1,
            transfer: 1,
            matrix: render::yuv::ColorSpaceMatrix::Bt709,
            hdr_output: render::yuv::HdrOutputMode::EncodedPassthrough,
            deinterlace: render::yuv::DeinterlaceField::Off,
            max_cll: 0,
            max_fall: 0,
            mastering_max_nits: 0.0,
            dither: false,
        };
        let params = SdrParams::from_config(&cfg);
        assert_eq!(params.scale10, 65_536 * 255 / 219);
        assert_eq!(params.offset10, 64);

        fill_p010(&mut planes, 64, 512, 512);
        let view = YuvPlaneView {
            luma: &planes[..32],
            chroma: &planes[32..],
            stride_y: 8,
            stride_uv: 8,
            ch_w: 2,
            ch_h: 2,
            depth: 10,
        };
        let mut rgba = vec![0u8; 4 * 4 * 4];
        render_yuv_sdr_p010_full(&view, 4, 4, &params, &mut rgba).unwrap();
        assert_eq!(&rgba[..4], &[0, 0, 0, 255]);
        assert_eq!(
            sample_yuv_sdr_passthrough_with_params(&view, 0, 0, &params, None).unwrap(),
            [0, 0, 0, 255]
        );

        fill_p010(&mut planes, 940, 512, 512);
        let view = YuvPlaneView {
            luma: &planes[..32],
            chroma: &planes[32..],
            stride_y: 8,
            stride_uv: 8,
            ch_w: 2,
            ch_h: 2,
            depth: 10,
        };
        render_yuv_sdr_p010_full(&view, 4, 4, &params, &mut rgba).unwrap();
        assert_eq!(&rgba[..4], &[255, 255, 255, 255]);
        assert_eq!(
            sample_yuv_sdr_passthrough_with_params(&view, 0, 0, &params, None).unwrap(),
            [255, 255, 255, 255]
        );
    }

    #[test]
    fn h14_04_snapshot_deinterlaces_dithers_hdr_and_scales_rotated_anamorphic_sar() {
        // 1) Snapshot deinterlacing eliminates combed odd rows when deinterlace != Off.
        let (w, h) = (8u32, 8u32);
        let mut combed = vec![16u8; (w * h) as usize + (w as usize / 2) * (h as usize / 2) * 2];
        for row in (1..h as usize).step_by(2) {
            for x in 2..6 {
                combed[row * w as usize + x] = 235;
            }
        }
        combed[(w * h) as usize..].fill(128);
        let frame = ReadyFrame {
            generation: 1,
            request: 1,
            frame_index: 0,
            pts_ms: 0,
            source_pts: None,
            exact: true,
            width: w,
            height: h,
            rgba: Vec::new(),
            preview_image: None,
            yuv: Some(crate::video_player::ReadyYuv {
                depth: 8,
                strides: [w, w],
                color: render::yuv::Color {
                    coefficients: [117_489, 138_438, 13_975, 34_925],
                    full_range: false,
                    primaries: 1,
                    transfer: 1,
                },
                props: media::VideoFrameProps::default(),
                hdr_output: render::yuv::HdrOutputMode::EncodedPassthrough,
                deinterlace: render::yuv::DeinterlaceField::TopFieldFirst,
                hw_frame: None,
                hw_prev: None,
                hw_next: None,
                curr_planes: Some(Arc::new(combed)),
                prev_planes: None,
                next_planes: None,
                overlay: None,
            }),
            decode_ms: 0.0,
            render_ms: 0.0,
        };
        let rgba = render_ready_yuv_full_rgba(
            &frame,
            frame.yuv.as_ref().unwrap(),
            w as usize,
            h as usize,
            false,
        )
        .unwrap();
        assert!(
            rgba[(3 * w as usize + 4) * 4] < 20,
            "combed odd-row tooth must be removed in deinterlaced snapshot"
        );

        // 2) Anamorphic SAR scaling after 90deg rotation: 144x108 SAR 4:3 -> 108x192 display snapshot.
        let src = vec![200u8; 108 * 144 * 4];
        let (dw, dh, scaled) = apply_anamorphic_sar_snapshot(108, 144, src, (4, 3), 90);
        assert_eq!((dw, dh), (108, 192));
        assert_eq!(scaled.len(), 108 * 192 * 4);

        // 3) IGN dither varies quantized output between adjacent pixels on uniform HDR gradient.
        let mut cfg = render::yuv::VideoColorConfig {
            coefficients: [0; 4],
            full_range: true,
            primaries: 9,
            transfer: 16,
            matrix: render::yuv::ColorSpaceMatrix::Bt2020Ncl,
            hdr_output: render::yuv::HdrOutputMode::ToneMapSdr,
            deinterlace: render::yuv::DeinterlaceField::Off,
            max_cll: 1000,
            max_fall: 400,
            mastering_max_nits: 1000.0,
            dither: true,
        };
        let hdr_dither = HdrParams::from_config(&cfg, true);
        cfg.dither = false;
        let hdr_nodither = HdrParams::from_config(&cfg, true);
        let diff_exists = (0..16).any(|px| {
            let d = hdr_dither.tone_map_and_blend_srgb([40.0, 40.0, 40.0], None, px, 1)[0];
            let nd = hdr_nodither.tone_map_and_blend_srgb([40.0, 40.0, 40.0], None, px, 1)[0];
            d != nd
        });
        assert!(diff_exists, "IGN dither must dither HDR->sRGB output");
    }

    #[test]
    fn h14_07_trigger_gpu_software_fallback_clears_hdr_and_renders_yuv_fallback() {
        let ctx = egui::Context::default();
        let handle =
            VideoPlayerHandle::spawn(String::new(), false, 64, ctx).expect("spawn video worker");
        let timecodes = Timecodes::from_cfr(24_000, 1_001).unwrap();
        let mut video = NativeVideo {
            handle,
            gate: Arc::new(AudioGate::default()),
            width: 8,
            height: 8,
            frame_count: 1,
            timecodes,
            keyframes: Vec::new(),
            latest: None,
            gpu: None,
            hdr_surface: None,
            source: media::SourceVideoMetadata::default(),
            manual_rotation_override: None,
            hdr_mode: settings::HdrDisplayMode::Auto,
            deinterlace_mode: settings::DeinterlaceMode::Off,
            sar: (1, 1),
            revision: 0,
            frame_request: 1,
            min_accepted_request: 0,
            playing: false,
            last_pct: -100,
            last_ass_error: None,
            subtitle_epoch: None,
            playback_snapshot: false,
            has_loaded_static_header: false,
            worker_threads: 0,
            hw_accel_d3d11va: true,
            video_provider: crate::ProviderPreference::BestSource,
            video_path: std::path::PathBuf::new(),
            track: -1,
            index_cache_max_mb: 64,
            scene_cancel: Arc::new(AtomicBool::new(false)),
            deferred_events: Vec::new(),
        };
        let (w, h) = (8u32, 8u32);
        let mut planes = vec![235u8; (w * h) as usize + (w as usize / 2) * (h as usize / 2) * 2];
        planes[(w * h) as usize..].fill(128);
        let hw_frame = ReadyFrame {
            generation: 1,
            request: 1,
            frame_index: 0,
            pts_ms: 0,
            source_pts: None,
            exact: true,
            width: w,
            height: h,
            rgba: Vec::new(),
            preview_image: None,
            yuv: Some(crate::video_player::ReadyYuv {
                depth: 8,
                strides: [w, w],
                color: render::yuv::Color {
                    coefficients: [117_489, 138_438, 13_975, 34_925],
                    full_range: false,
                    primaries: 1,
                    transfer: 1,
                },
                props: media::VideoFrameProps::default(),
                hdr_output: render::yuv::HdrOutputMode::EncodedPassthrough,
                deinterlace: render::yuv::DeinterlaceField::Off,
                hw_frame: None,
                hw_prev: None,
                hw_next: None,
                curr_planes: Some(Arc::new(planes)),
                prev_planes: None,
                next_planes: None,
                overlay: None,
            }),
            decode_ms: 0.0,
            render_ms: 0.0,
        };
        video.trigger_gpu_software_fallback(Some(hw_frame), "simulated GPU error".to_owned());
        assert!(video.gpu.is_none());
        assert!(video.hdr_surface.is_none());
        let latest = video.latest.as_ref().expect("fallback frame rendered");
        assert!(latest.yuv.is_none());
        assert_ne!(latest.software_rgba().len(), 0);
        assert!(
            video.frame_image(0).is_some(),
            "software ColorImage must be ready"
        );

        let mut events = Vec::new();
        video.poll(&mut events);
        assert!(events.iter().any(|e| matches!(
            e,
            MediaEvent::HardwareFallback(msg) if msg == "simulated GPU error"
        )));
    }

    #[test]
    fn h14_11_sample_ready_yuv_patch_9x9_fills_all_81_pixels() {
        let (w, h) = (16u32, 16u32);
        let mut planes = vec![235u8; (w * h) as usize + (w as usize / 2) * (h as usize / 2) * 2];
        planes[(w * h) as usize..].fill(128);
        let frame = ReadyFrame {
            generation: 1,
            request: 1,
            frame_index: 0,
            pts_ms: 0,
            source_pts: None,
            exact: true,
            width: w,
            height: h,
            rgba: Vec::new(),
            preview_image: None,
            yuv: Some(crate::video_player::ReadyYuv {
                depth: 8,
                strides: [w, w],
                color: render::yuv::Color {
                    coefficients: [117_489, 138_438, 13_975, 34_925],
                    full_range: false,
                    primaries: 1,
                    transfer: 1,
                },
                props: media::VideoFrameProps::default(),
                hdr_output: render::yuv::HdrOutputMode::EncodedPassthrough,
                deinterlace: render::yuv::DeinterlaceField::Off,
                hw_frame: None,
                hw_prev: None,
                hw_next: None,
                curr_planes: Some(Arc::new(planes)),
                prev_planes: None,
                next_planes: None,
                overlay: None,
            }),
            decode_ms: 0.0,
            render_ms: 0.0,
        };
        let mut patch = [[0u8; 4]; 81];
        sample_ready_yuv_patch_9x9(
            &frame,
            frame.yuv.as_ref().unwrap(),
            16,
            16,
            8,
            8,
            &mut patch,
        )
        .unwrap();
        assert!(patch.iter().all(|&px| px == [255, 255, 255, 255]));
    }

    #[test]
    fn opus27_capture_snapshot_180_and_square_90_rotations_apply_once_with_manual_override() {
        let dir = tempfile::tempdir().unwrap();
        let mut provider = NativeVideo::open(
            &dir.path().join("missing_rot.mkv"),
            &egui::Context::default(),
            String::new(),
            Arc::default(),
        )
        .unwrap();

        // 180-degree rotation preserves dims (W x H == coded W x H) and rotates pixels once.
        let (w, h) = (6u32, 4u32);
        let mut sw = vec![0u8; (w * h * 4) as usize];
        sw[0..4].copy_from_slice(&[250, 10, 20, 255]); // Top-left coded marker
        provider.width = w;
        provider.height = h;
        provider.frame_count = 1;
        provider.source.rotation_deg = 180;
        provider.latest = Some(ReadyFrame {
            generation: 1,
            request: 1,
            frame_index: 0,
            pts_ms: 0,
            source_pts: None,
            exact: true,
            width: w,
            height: h,
            rgba: sw,
            preview_image: None,
            yuv: None,
            decode_ms: 0.0,
            render_ms: 0.0,
        });
        assert_eq!(provider.effective_rotation_deg(), 180);
        assert_eq!(provider.snapshot_applied_rotation_deg(), 180);
        let (rw, rh, snap180) = provider.capture_snapshot_rgba(0, false).unwrap();
        assert_eq!((rw, rh), (w, h));
        // Top-left (0, 0) rotated 180 CW lands at bottom-right (w-1, h-1).
        let br_off = ((h as usize - 1) * w as usize + (w as usize - 1)) * 4;
        assert_eq!(&snap180[br_off..br_off + 4], &[250, 10, 20, 255]);
        assert_eq!(&snap180[0..4], &[0, 0, 0, 0]);

        // Square video (4x4) with manual rotation override 90 CW overrides stream 180 and rotates once.
        let sq = 4u32;
        let mut sq_rgba = vec![0u8; (sq * sq * 4) as usize];
        sq_rgba[0..4].copy_from_slice(&[11, 22, 33, 255]); // Top-left coded marker
        provider.width = sq;
        provider.height = sq;
        provider.latest.as_mut().unwrap().width = sq;
        provider.latest.as_mut().unwrap().height = sq;
        provider.latest.as_mut().unwrap().rgba = sq_rgba;
        provider.set_manual_rotation_override(Some(90));
        assert!(!provider.presented_frame_exact(0));
        // The worker has now recomposited the synthetic marker under the new angle.
        let mut refreshed = provider.latest.take().unwrap();
        refreshed.request = provider.frame_request;
        refreshed.exact = true;
        provider.queue_frame(refreshed);
        assert!(provider.presented_frame_exact(0));
        assert_eq!(provider.display_rotation_deg(), 90);
        assert_eq!(provider.snapshot_applied_rotation_deg(), 90);
        let (w90, h90, snap90) = provider.capture_snapshot_rgba(0, false).unwrap();
        assert_eq!((w90, h90), (sq, sq));
        // Top-left (0, 0) rotated 90 CW lands at top-right (sq-1, 0).
        let tr_off = (sq as usize - 1) * 4;
        assert_eq!(&snap90[tr_off..tr_off + 4], &[11, 22, 33, 255]);
        assert_eq!(&snap90[0..4], &[0, 0, 0, 0]);

        provider.set_manual_rotation_override(None);
        assert_eq!(provider.effective_rotation_deg(), 180);
    }
}
