use crate::video_player::ReadyFrame;
use egui_wgpu::RenderState;
use render::yuv::VideoTexture;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

type PendingFrame = (u64, ReadyFrame);

#[derive(Default)]
struct UploadState {
    pending: Option<PendingFrame>,
    completed: Option<(PendingFrame, Option<egui::TextureId>)>,
    last_error: Option<String>,
    visible: Option<egui::TextureId>,
    textures: Option<Box<UploadTextures>>,
    working: bool,
    stopped: bool,
}

type Shared = Arc<(Mutex<UploadState>, Condvar)>;

struct UploadWorker {
    shared: Shared,
    join: Option<JoinHandle<Option<Box<UploadTextures>>>>,
}

impl UploadWorker {
    fn start(
        textures: Box<UploadTextures>,
        ctx: egui::Context,
        visible: Option<egui::TextureId>,
    ) -> Result<Self, Box<UploadTextures>> {
        let shared = Arc::new((
            Mutex::new(UploadState {
                visible,
                textures: Some(textures),
                ..UploadState::default()
            }),
            Condvar::new(),
        ));
        let worker = Arc::clone(&shared);
        let join = thread::Builder::new()
            .name("hlouis-video-upload".into())
            .spawn(move || {
                let (state, ready) = &*worker;
                let mut textures = state
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .textures
                    .take()?;
                loop {
                    let (pending, visible) = {
                        let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
                        loop {
                            if state.stopped {
                                return Some(textures);
                            }
                            if state.completed.is_none()
                                && let Some(pending) = state.pending.take()
                            {
                                state.working = true;
                                break (pending, state.visible);
                            }
                            state = ready.wait(state).unwrap_or_else(PoisonError::into_inner);
                        }
                    };
                    let (id, upload_err) = match textures.upload(&pending.1, visible, true) {
                        Ok(id) => (Some(id), None),
                        Err(err) => (None, Some(err)),
                    };
                    {
                        let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
                        state.completed = Some((pending, id));
                        if upload_err.is_some() {
                            state.last_error = upload_err;
                        }
                        state.working = false;
                    }
                    ready.notify_all();
                    ctx.request_repaint();
                }
            });
        match join {
            Ok(join) => Ok(Self {
                shared,
                join: Some(join),
            }),
            Err(error) => {
                eprintln!("using inline video upload: {error}");
                let mut state = shared.0.lock().unwrap_or_else(PoisonError::into_inner);
                Err(state
                    .textures
                    .take()
                    .unwrap_or_else(|| unreachable!("the upload thread was never started")))
            }
        }
    }

    fn stop(&mut self) -> Option<Box<UploadTextures>> {
        let (state, ready) = &*self.shared;
        state.lock().unwrap_or_else(PoisonError::into_inner).stopped = true;
        ready.notify_one();
        if let Ok(textures) = self.join.take()?.join() {
            textures
        } else {
            eprintln!("video upload worker stopped unexpectedly");
            None
        }
    }
}

impl Drop for UploadWorker {
    fn drop(&mut self) {
        self.stop();
    }
}

enum Upload {
    Inline(Box<UploadTextures>),
    Worker(UploadWorker),
}

pub(crate) enum GpuSubmitOutcome {
    Queued,
    Frame { frame: ReadyFrame, show: bool },
    FallbackToSoftware { frame: ReadyFrame, reason: String },
}

pub(crate) struct GpuPreview {
    render: RenderState,
    ctx: egui::Context,
    upload: Option<Upload>,
    presence: media::PreviewPresence,
    next_presence_poll: Instant,
    generation: u64,
    device_error: Arc<AtomicBool>,
    pub(crate) visible: Option<egui::TextureId>,
}

impl GpuPreview {
    pub(crate) fn new(render: RenderState, ctx: egui::Context) -> std::io::Result<Self> {
        let device_error = Arc::new(AtomicBool::new(false));
        let err_latch = Arc::clone(&device_error);
        render.device.on_uncaptured_error(Arc::new(move |err| {
            eprintln!("wgpu uncaptured preview error (disabling GPU preview): {err}");
            err_latch.store(true, Ordering::Release);
        }));
        Self::with_error_flag(render, ctx, device_error)
    }

    /// Creates a `GpuPreview` sharing an external `device_error` latch (for `main.rs` so
    /// per-video GPU preview does not overwrite the global `on_uncaptured_error` handler).
    pub(crate) fn with_error_flag(
        render: RenderState,
        ctx: egui::Context,
        device_error: Arc<AtomicBool>,
    ) -> std::io::Result<Self> {
        Ok(Self {
            presence: media::PreviewPresence::register()?,
            next_presence_poll: Instant::now(),
            upload: Some(Upload::Inline(Box::new(UploadTextures::new(
                render.clone(),
            )))),
            render,
            ctx,
            generation: 0,
            device_error,
            visible: None,
        })
    }

    pub(crate) fn has_device_error(&self) -> bool {
        self.device_error.load(Ordering::Acquire)
    }

    fn refresh_upload_mode(&mut self) {
        let now = Instant::now();
        if now < self.next_presence_poll {
            return;
        }
        self.next_presence_poll = now + Duration::from_millis(500);
        let shared = self.presence.is_shared();
        match self.upload.as_mut() {
            Some(Upload::Inline(_)) if shared => {
                if let Some(Upload::Inline(textures)) = self.upload.take() {
                    let result = UploadWorker::start(textures, self.ctx.clone(), self.visible);
                    self.upload = Some(result.map_or_else(Upload::Inline, Upload::Worker));
                }
            }
            Some(Upload::Worker(worker)) if !shared => {
                let state = worker
                    .shared
                    .0
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if state.working || state.completed.is_some() || state.pending.is_some() {
                    // Retry at the next decoded frame, after the outstanding upload drains.
                    self.next_presence_poll = now;
                    return;
                }
                drop(state);
                let mut textures = worker
                    .stop()
                    .unwrap_or_else(|| Box::new(UploadTextures::new(self.render.clone())));
                textures.keep_visible(self.visible);
                self.upload = Some(Upload::Inline(textures));
            }
            _ => {}
        }
    }

    /// Uploads `frame` inline or submits it to the worker thread, returning an explicit
    /// `FallbackToSoftware` signal whenever GPU upload fails or `device_error` triggers.
    pub(crate) fn submit(&mut self, frame: ReadyFrame) -> GpuSubmitOutcome {
        if self.device_error.load(Ordering::Acquire) {
            let _ = self.invalidate(true);
            self.upload = None;
            return GpuSubmitOutcome::FallbackToSoftware {
                frame,
                reason: "GPU preview device error; falling back to software rendering.".to_owned(),
            };
        }
        self.refresh_upload_mode();
        match self.upload.as_mut() {
            None => GpuSubmitOutcome::FallbackToSoftware {
                frame,
                reason: "GPU upload pipeline unavailable; falling back to software rendering."
                    .to_owned(),
            },
            Some(Upload::Inline(textures)) => match textures.upload(&frame, self.visible, false) {
                Ok(id) => {
                    if self.device_error.load(Ordering::Acquire) {
                        self.visible = None;
                        self.upload = None;
                        return GpuSubmitOutcome::FallbackToSoftware {
                            frame,
                            reason: "GPU preview device error during upload; falling back to software rendering.".to_owned(),
                        };
                    }
                    self.visible = Some(id);
                    GpuSubmitOutcome::Frame { frame, show: true }
                }
                Err(reason) => {
                    self.visible = None;
                    self.upload = None;
                    GpuSubmitOutcome::FallbackToSoftware { frame, reason }
                }
            },
            Some(Upload::Worker(worker)) => {
                let (state, ready) = &*worker.shared;
                let res = {
                    let mut guard = state.lock().unwrap_or_else(PoisonError::into_inner);
                    if let Some(err) = guard.last_error.take() {
                        Err((frame, err))
                    } else {
                        let old = guard.pending.replace((self.generation, frame));
                        ready.notify_one();
                        Ok(old)
                    }
                };
                match res {
                    Err((frame, reason)) => {
                        let _ = self.invalidate(true);
                        self.upload = None;
                        GpuSubmitOutcome::FallbackToSoftware { frame, reason }
                    }
                    Ok(Some((_, displaced))) => GpuSubmitOutcome::Frame {
                        frame: displaced,
                        show: false,
                    },
                    Ok(None) => GpuSubmitOutcome::Queued,
                }
            }
        }
    }

    pub(crate) fn invalidate(&mut self, hide: bool) -> Option<ReadyFrame> {
        self.generation = self.generation.wrapping_add(1);
        if hide {
            self.visible = None;
        }
        let Some(Upload::Worker(worker)) = &self.upload else {
            return None;
        };
        let mut state = worker
            .shared
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if hide {
            state.visible = None;
        }
        state.pending.take().map(|(_, frame)| frame)
    }

    fn resolve_worker_completion(
        &mut self,
        min_request: u64,
        completed: (PendingFrame, Option<egui::TextureId>),
        upload_err: Option<String>,
        worker_visible: &mut Option<egui::TextureId>,
    ) -> GpuSubmitOutcome {
        let ((generation, frame), id) = completed;
        if self.device_error.load(Ordering::Acquire) || upload_err.is_some() {
            self.visible = None;
            *worker_visible = None;
            return GpuSubmitOutcome::FallbackToSoftware {
                frame,
                reason: upload_err.unwrap_or_else(|| {
                    "GPU preview device error; falling back to software rendering.".to_owned()
                }),
            };
        }
        if generation == self.generation && frame.request >= min_request {
            if let Some(tex_id) = id {
                self.visible = Some(tex_id);
                *worker_visible = Some(tex_id);
                return GpuSubmitOutcome::Frame { frame, show: true };
            }
            self.visible = None;
            *worker_visible = None;
            return GpuSubmitOutcome::FallbackToSoftware {
                frame,
                reason:
                    "GPU preview upload produced no texture; falling back to software rendering."
                        .to_owned(),
            };
        }
        GpuSubmitOutcome::Frame { frame, show: false }
    }

    pub(crate) fn take_completed(&mut self, min_request: u64) -> Option<GpuSubmitOutcome> {
        let shared = match &self.upload {
            Some(Upload::Worker(worker)) => Arc::clone(&worker.shared),
            _ => return None,
        };
        let outcome = {
            let (state, ready) = &*shared;
            let mut guard = state.lock().unwrap_or_else(PoisonError::into_inner);
            let completed = guard.completed.take()?;
            let err = guard.last_error.take();
            let mut vis = guard.visible;
            let outcome = self.resolve_worker_completion(min_request, completed, err, &mut vis);
            guard.visible = vis;
            ready.notify_one();
            outcome
        };
        if matches!(outcome, GpuSubmitOutcome::FallbackToSoftware { .. }) {
            self.upload = None;
        }
        Some(outcome)
    }

    pub(crate) fn wait_completed(
        &mut self,
        min_request: u64,
        timeout: Duration,
    ) -> Option<GpuSubmitOutcome> {
        let shared = match &self.upload {
            Some(Upload::Worker(worker)) => Arc::clone(&worker.shared),
            _ => return None,
        };
        let outcome = {
            let (state, ready) = &*shared;
            let guard = state.lock().unwrap_or_else(PoisonError::into_inner);
            let (mut guard, _) = ready
                .wait_timeout_while(guard, timeout, |st| {
                    st.completed.is_none() && (st.working || st.pending.is_some()) && !st.stopped
                })
                .unwrap_or_else(PoisonError::into_inner);
            let completed = guard.completed.take()?;
            let err = guard.last_error.take();
            let mut vis = guard.visible;
            let outcome = self.resolve_worker_completion(min_request, completed, err, &mut vis);
            guard.visible = vis;
            ready.notify_one();
            outcome
        };
        if matches!(outcome, GpuSubmitOutcome::FallbackToSoftware { .. }) {
            self.upload = None;
        }
        Some(outcome)
    }
}

struct UploadTextures {
    render: RenderState,
    texture: Option<VideoTexture>,
    ids: [Option<egui::TextureId>; 2],
    retired: Vec<egui::TextureId>,
    current: usize,
}

impl UploadTextures {
    fn new(render: RenderState) -> Self {
        Self {
            render,
            texture: None,
            ids: [None; 2],
            retired: Vec::new(),
            current: 0,
        }
    }

    fn upload(
        &mut self,
        frame: &ReadyFrame,
        visible: Option<egui::TextureId>,
        shared: bool,
    ) -> Result<egui::TextureId, String> {
        let yuv = frame
            .yuv
            .as_ref()
            .ok_or_else(|| "missing YUV frame data for GPU upload".to_owned())?;
        if media::checked_rgba_frame_bytes(frame.width, frame.height).is_err() {
            return Err("frame dimensions exceed safety byte limit".to_owned());
        }
        let _trace = perf_metrics::frame_trace::span(if shared {
            "worker.yuv_upload"
        } else {
            "ui.yuv_upload"
        });
        let state = &self.render;
        let max_dim = state.device.limits().max_texture_dimension_2d;
        if frame.width > max_dim || frame.height > max_dim {
            return Err(format!(
                "video frame {}x{} exceeds GPU max texture dimension ({max_dim}); falling back to software rendering.",
                frame.width, frame.height
            ));
        }
        if !self.retired.is_empty() {
            let mut renderer = state.renderer.write();
            self.retired.retain(|id| {
                if Some(*id) == visible {
                    true
                } else {
                    renderer.free_texture(id);
                    false
                }
            });
        }
        if !self.texture.as_ref().is_some_and(|texture| {
            texture.matches_with_format(
                frame.width,
                frame.height,
                yuv.depth,
                egui_wgpu::wgpu::TextureFormat::Rgba8Unorm,
            )
        }) {
            let new_tex = VideoTexture::try_new_with_format(
                &state.device,
                frame.width,
                frame.height,
                yuv.depth,
                egui_wgpu::wgpu::TextureFormat::Rgba8Unorm,
            )
            .map_err(|e| format!("GPU video texture allocation failed: {e}"))?;
            self.texture = Some(new_tex);
            let ids = std::mem::take(&mut self.ids).into_iter().flatten();
            if shared {
                self.retired.extend(ids);
            } else {
                let mut renderer = state.renderer.write();
                for id in ids {
                    renderer.free_texture(&id);
                }
            }
            self.current = 0;
        } else if shared && let Some(texture) = &mut self.texture {
            let next = usize::from(visible.is_some() && self.ids[0] == visible);
            if self.current != next {
                texture.swap_output(&state.device);
                self.current = next;
            }
        }
        let texture = self
            .texture
            .as_mut()
            .ok_or_else(|| "GPU video texture unavailable".to_owned())?;
        let [luma, chroma] = frame
            .yuv_plane_slices()
            .ok_or_else(|| "invalid GPU YUV plane layout".to_owned())?;
        let prev = yuv.prev_plane_slices(frame.height);
        let next = yuv.next_plane_slices(frame.height);
        let config = crate::hdr_surface::build_color_config(yuv, yuv.hdr_output);
        texture.upload_with_temporal(
            &state.device,
            &state.queue,
            prev,
            [luma, chroma],
            next,
            yuv.strides,
            yuv.overlay.as_ref(),
            config,
        );
        let id = *self.ids[self.current].get_or_insert_with(|| {
            let view = texture
                .output()
                .create_view(&egui_wgpu::wgpu::TextureViewDescriptor::default());
            state.renderer.write().register_native_texture(
                &state.device,
                &view,
                egui_wgpu::wgpu::FilterMode::Linear,
            )
        });
        Ok(id)
    }

    fn keep_visible(&mut self, visible: Option<egui::TextureId>) {
        let mut renderer = self.render.renderer.write();
        self.retired.retain(|id| {
            if Some(*id) == visible {
                true
            } else {
                renderer.free_texture(id);
                false
            }
        });
        if let Some(texture) = &mut self.texture {
            let other = 1 - self.current;
            if visible.is_some() && self.ids[other] == visible {
                texture.swap_output(&self.render.device);
                self.current = other;
            }
            if let Some(id) = self.ids[1 - self.current]
                && Some(id) != visible
            {
                self.ids[1 - self.current] = None;
                renderer.free_texture(&id);
                texture.discard_alternate();
            } else if self.ids[1 - self.current].is_none() {
                texture.discard_alternate();
            }
        }
    }
}

impl Drop for UploadTextures {
    fn drop(&mut self) {
        if self.ids.iter().any(Option::is_some) || !self.retired.is_empty() {
            let mut renderer = self.render.renderer.write();
            for id in self.ids.into_iter().flatten().chain(self.retired.drain(..)) {
                renderer.free_texture(&id);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dropping_the_upload_worker_joins_it_after_signalling_stop() {
        let shared = Arc::new((Mutex::new(UploadState::default()), Condvar::new()));
        let thread_state = Arc::clone(&shared);
        let (finished, result) = std::sync::mpsc::channel();
        let join = thread::spawn(move || {
            let state = thread_state.0.lock().unwrap();
            let state = thread_state
                .1
                .wait_while(state, |state| !state.stopped)
                .unwrap();
            drop(state);
            finished.send(()).unwrap();
            None
        });
        drop(UploadWorker {
            shared,
            join: Some(join),
        });
        assert_eq!(result.try_recv(), Ok(()));
    }

    #[test]
    fn i08_retired_texture_filter_preserves_currently_visible_id() {
        let vis = egui::TextureId::Managed(42);
        let stale = egui::TextureId::Managed(7);
        let mut retired = vec![stale, vis];
        let mut freed = Vec::new();
        retired.retain(|id| {
            if Some(*id) == Some(vis) {
                true
            } else {
                freed.push(*id);
                false
            }
        });
        assert_eq!(freed, vec![stale]);
        assert_eq!(retired, vec![vis]);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn h14_07_device_error_flag_and_oversized_frame_trigger_explicit_software_fallback() {
        let mut desc = egui_wgpu::wgpu::InstanceDescriptor::new_without_display_handle();
        if cfg!(windows) {
            desc.backends = egui_wgpu::wgpu::Backends::DX12;
        }
        let instance = egui_wgpu::wgpu::Instance::new(desc);
        let Ok(adapter) = pollster::block_on(
            instance.request_adapter(&egui_wgpu::wgpu::RequestAdapterOptions::default()),
        ) else {
            return;
        };
        let Ok((device, queue)) = pollster::block_on(
            adapter.request_device(&egui_wgpu::wgpu::DeviceDescriptor::default()),
        ) else {
            return;
        };
        let renderer = egui_wgpu::Renderer::new(
            &device,
            egui_wgpu::wgpu::TextureFormat::Rgba8Unorm,
            egui_wgpu::RendererOptions::default(),
        );
        let shared_err = Arc::new(AtomicBool::new(false));
        let sentinel = Arc::new(AtomicBool::new(false));
        let sentinel_hook = Arc::clone(&sentinel);
        device.on_uncaptured_error(Arc::new(move |_| {
            sentinel_hook.store(true, Ordering::Release);
        }));
        let max_dim = device.limits().max_texture_dimension_2d;
        let render = RenderState {
            adapter,
            available_adapters: Vec::new(),
            instance,
            device,
            queue,
            target_format: egui_wgpu::wgpu::TextureFormat::Rgba8Unorm,
            renderer: Arc::new(egui::epaint::mutex::RwLock::new(renderer)),
        };

        let ctx = egui::Context::default();

        let mk_yuv_frame = |w: u32, h: u32, alloc_planes: bool| {
            let plane_bytes = if alloc_planes {
                (w as usize) * (h as usize) * 3 / 2
            } else {
                0
            };
            ReadyFrame {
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
                        coefficients: [104_597, 132_201, 25_675, 53_279],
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
                    curr_planes: Some(Arc::new(vec![16u8; plane_bytes])),
                    prev_planes: None,
                    next_planes: None,
                    overlay: None,
                }),
                decode_ms: 0.0,
                render_ms: 0.0,
            }
        };

        // 1) Another preview can move uploads to a worker, even on the first submit.
        // Exercise the normal path and repeat with a peer present.
        for with_peer in [false, true] {
            let _peer = with_peer.then(|| media::PreviewPresence::register().expect("peer"));
            let mut gpu =
                GpuPreview::with_error_flag(render.clone(), ctx.clone(), Arc::clone(&shared_err))
                    .expect("GpuPreview::with_error_flag");
            let oversize = mk_yuv_frame(max_dim + 16, 64, false);
            let request = oversize.request;
            let outcome = match gpu.submit(oversize) {
                GpuSubmitOutcome::Queued => gpu
                    .wait_completed(request, Duration::from_secs(5))
                    .expect("oversized upload did not complete"),
                outcome => outcome,
            };
            let GpuSubmitOutcome::FallbackToSoftware { frame, reason } = outcome else {
                panic!("expected software fallback on oversized frame");
            };
            assert_eq!(frame.request, request);
            assert_eq!((frame.width, frame.height), (max_dim + 16, 64));
            assert!(reason.contains("exceeds GPU max texture dimension"));
            assert!(gpu.visible.is_none());
        }

        // 2) Device error latch triggers FallbackToSoftware cleanly without panicking or hiding black.
        let mut gpu2 = GpuPreview::with_error_flag(render, ctx, Arc::clone(&shared_err))
            .expect("GpuPreview::with_error_flag 2");
        shared_err.store(true, Ordering::Release);
        assert!(gpu2.has_device_error());
        assert!(
            matches!(
                gpu2.submit(mk_yuv_frame(64, 64, true)),
                GpuSubmitOutcome::FallbackToSoftware { .. }
            ),
            "device error must return explicit FallbackToSoftware"
        );
        assert!(gpu2.visible.is_none());
        assert!(!sentinel.load(Ordering::Acquire));
    }
}
