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
                    let id = textures.upload(&pending.1, visible, true);
                    {
                        let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
                        state.completed = Some((pending, id));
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

    /// Returns a synchronously uploaded frame or a superseded queued frame.
    pub(crate) fn submit(&mut self, frame: ReadyFrame) -> Option<(ReadyFrame, bool)> {
        if self.device_error.load(Ordering::Acquire) {
            let _ = self.invalidate(true);
            self.upload = None;
            return Some((frame, false));
        }
        self.refresh_upload_mode();
        match self.upload.as_mut()? {
            Upload::Inline(textures) => {
                self.visible = textures.upload(&frame, self.visible, false);
                Some((frame, true))
            }
            Upload::Worker(worker) => {
                let (state, ready) = &*worker.shared;
                let old = state
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .pending
                    .replace((self.generation, frame));
                ready.notify_one();
                old.map(|(_, frame)| (frame, false))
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

    pub(crate) fn take_completed(&mut self, min_request: u64) -> Option<(ReadyFrame, bool)> {
        let Some(Upload::Worker(worker)) = &self.upload else {
            return None;
        };
        let (state, ready) = &*worker.shared;
        let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
        let ((generation, frame), id) = state.completed.take()?;
        let current = generation == self.generation && frame.request >= min_request && id.is_some();
        if current {
            self.visible = id;
            state.visible = id;
        }
        ready.notify_one();
        Some((frame, current))
    }

    pub(crate) fn wait_completed(
        &mut self,
        min_request: u64,
        timeout: Duration,
    ) -> Option<(ReadyFrame, bool)> {
        let Some(Upload::Worker(worker)) = &self.upload else {
            return None;
        };
        let (state, ready) = &*worker.shared;
        let guard = state.lock().unwrap_or_else(PoisonError::into_inner);
        let (mut guard, _) = ready
            .wait_timeout_while(guard, timeout, |st| {
                st.completed.is_none() && (st.working || st.pending.is_some()) && !st.stopped
            })
            .unwrap_or_else(PoisonError::into_inner);
        let ((generation, frame), id) = guard.completed.take()?;
        let current = generation == self.generation && frame.request >= min_request && id.is_some();
        if current {
            self.visible = id;
            guard.visible = id;
        }
        ready.notify_one();
        Some((frame, current))
    }
}

struct UploadTextures {
    render: RenderState,
    texture: Option<VideoTexture>,
    ids: [Option<egui::TextureId>; 2],
    retired: Vec<egui::TextureId>,
    current: usize,
    scratch_curr: [Vec<u8>; 2],
    scratch_prev: [Vec<u8>; 2],
    scratch_next: [Vec<u8>; 2],
}

impl UploadTextures {
    fn new(render: RenderState) -> Self {
        Self {
            render,
            texture: None,
            ids: [None; 2],
            retired: Vec::new(),
            current: 0,
            scratch_curr: [Vec::new(), Vec::new()],
            scratch_prev: [Vec::new(), Vec::new()],
            scratch_next: [Vec::new(), Vec::new()],
        }
    }

    fn upload(
        &mut self,
        frame: &ReadyFrame,
        visible: Option<egui::TextureId>,
        shared: bool,
    ) -> Option<egui::TextureId> {
        let yuv = frame.yuv.as_ref()?;
        if media::checked_rgba_frame_bytes(frame.width, frame.height).is_err() {
            return None;
        }
        let _trace = perf_metrics::frame_trace::span(if shared {
            "worker.yuv_upload"
        } else {
            "ui.yuv_upload"
        });
        let state = &self.render;
        let max_dim = state.device.limits().max_texture_dimension_2d;
        if frame.width > max_dim || frame.height > max_dim {
            return None;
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
            .ok()?;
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
        let texture = self.texture.as_mut()?;
        let [luma, chroma] = frame.yuv_plane_slices(&mut self.scratch_curr)?;
        let prev = yuv.prev_plane_slices(frame.height, &mut self.scratch_prev);
        let next = yuv.next_plane_slices(frame.height, &mut self.scratch_next);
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
        Some(id)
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
}
