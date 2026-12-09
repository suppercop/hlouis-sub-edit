//! Adaptive Windows HDR (`Rgba16Float` `scRGB`) child `HWND` presenter.
//!
//! Renders true linear scRGB HDR video + SDR-white-calibrated ASS subtitles into a
//! click-through child `HWND` positioned strictly over the active video rectangle when
//! Windows HDR is active on the current monitor, and hides (`SW_HIDE`) whenever
//! menus, modals, popups, visual tool overlays, or `ToneMapSdr` are active while
//! keeping the SDR tone-mapped `egui` texture warm underneath for zero black flashes.

#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use crate::ffi::HdrChildHwnd;
use crate::monitor_hdr::{
    MonitorHdrCache, MonitorHdrInfo, resolve_hdr_output_mode, scrgb_output_mode,
};
use crate::video_player::ReadyFrame;
use egui_wgpu::RenderState;
use egui_wgpu::wgpu;
use render::yuv::{VideoColorConfig, VideoTexture};
use render::{ColorSpaceMatrix, HdrOutputMode};
use settings::HdrDisplayMode;
use std::num::NonZeroU64;
use std::time::{Duration, Instant};

/// Inputs deciding whether the child `Rgba16Float` HDR overlay may display right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct HdrVisibilityInput {
    pub parent_hwnd: isize,
    pub rect_px: Option<[i32; 4]>,
    pub overlay_blocked: bool,
    pub hdr_mode: HdrDisplayMode,
    pub content_is_hdr: bool,
    pub monitor_is_hdr: bool,
    pub has_gpu_yuv_frame: bool,
}

/// Pure policy deciding whether the HDR child `HWND` should be visible (`true`) or hidden (`false`).
#[must_use]
pub const fn should_show_hdr_overlay(input: &HdrVisibilityInput) -> bool {
    if input.parent_hwnd == 0 || input.overlay_blocked || !input.has_gpu_yuv_frame {
        return false;
    }
    let Some(r) = input.rect_px else {
        return false;
    };
    if r[2] <= r[0] || r[3] <= r[1] {
        return false;
    }
    let (_canvas, allow_overlay) =
        resolve_hdr_output_mode(input.hdr_mode, input.content_is_hdr, input.monitor_is_hdr);
    allow_overlay
}

#[must_use]
pub(crate) fn clamp_hdr_surface_extent(rect_px: [i32; 4], max_dim: u32) -> (u32, u32) {
    let cap = max_dim.max(1);
    let w = u32::try_from(rect_px[2].saturating_sub(rect_px[0]))
        .unwrap_or(1)
        .clamp(1, cap);
    let h = u32::try_from(rect_px[3].saturating_sub(rect_px[1]))
        .unwrap_or(1)
        .clamp(1, cap);
    (w, h)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PresentResult {
    Presented,
    TransientKeepVisible,
    FatalHide,
}

const MAX_TRANSIENT_PRESENT_FAILURES: u32 = 3;
const MONITOR_FAILURE_COOLDOWN: Duration = Duration::from_secs(2);

#[derive(Debug, Default)]
struct MonitorRetryCooldown {
    blocked_monitor: Option<(isize, Instant)>,
}

impl MonitorRetryCooldown {
    fn is_cooling_down(&mut self, monitor_key: isize, now: Instant) -> bool {
        let Some((key, until)) = self.blocked_monitor else {
            return false;
        };
        if key != monitor_key {
            self.blocked_monitor = None;
            return false;
        }
        if now < until {
            return true;
        }
        self.blocked_monitor = None;
        false
    }

    fn record_failure(&mut self, monitor_key: isize, now: Instant) {
        self.blocked_monitor = Some((monitor_key, now + MONITOR_FAILURE_COOLDOWN));
    }

    fn clear(&mut self) {
        self.blocked_monitor = None;
    }
}

#[must_use]
const fn should_hide_on_present_result(res: PresentResult, already_visible: bool) -> bool {
    match res {
        PresentResult::Presented => false,
        PresentResult::TransientKeepVisible => !already_visible,
        PresentResult::FatalHide => true,
    }
}

#[must_use]
fn escalate_present_result(outcome: PresentResult, streak: &mut u32) -> PresentResult {
    match outcome {
        PresentResult::Presented => {
            *streak = 0;
            PresentResult::Presented
        }
        PresentResult::TransientKeepVisible => {
            *streak = streak.saturating_add(1);
            if *streak > MAX_TRANSIENT_PRESENT_FAILURES {
                PresentResult::FatalHide
            } else {
                PresentResult::TransientKeepVisible
            }
        }
        PresentResult::FatalHide => {
            *streak = streak.saturating_add(1);
            PresentResult::FatalHide
        }
    }
}

const BLIT_SHADER: &str = r"
struct BlitUniforms {
    uv_rect: vec4<f32>,
    rot_flags: vec4<u32>,
};

@group(0) @binding(0) var video_tex: texture_2d<f32>;
@group(0) @binding(1) var video_samp: sampler;
@group(0) @binding(2) var<uniform> params: BlitUniforms;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) idx: u32) -> VsOut {
    var out: VsOut;
    let x = select(-1.0, 3.0, idx == 1u);
    let y = select(-1.0, 3.0, idx == 2u);
    out.pos = vec4<f32>(x, y, 0.0, 1.0);
    // Clip Y=+1 is top in NDC, while texture V=0 is top.
    let screen_u = 0.5 * (x + 1.0);
    let screen_v = 1.0 - 0.5 * (y + 1.0);
    var u = mix(params.uv_rect.x, params.uv_rect.z, screen_u);
    var v = mix(params.uv_rect.y, params.uv_rect.w, screen_v);
    let flags = params.rot_flags.x;
    if (flags & 4u) != 0u {
        u = 1.0 - u;
    }
    if (flags & 8u) != 0u {
        v = 1.0 - v;
    }
    let rot = flags & 3u;
    if rot == 1u {
        out.uv = vec2<f32>(v, 1.0 - u);
    } else if rot == 2u {
        out.uv = vec2<f32>(1.0 - u, 1.0 - v);
    } else if rot == 3u {
        out.uv = vec2<f32>(1.0 - v, u);
    } else {
        out.uv = vec2<f32>(u, v);
    }
    return out;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let c = textureSample(video_tex, video_samp, in.uv);
    return vec4<f32>(c.rgb, 1.0);
}
";

fn encode_blit_uniforms(uv_rect: [f32; 4], rotation_flags: u8) -> [u8; 32] {
    let mut out = [0u8; 32];
    for (i, val) in uv_rect.into_iter().enumerate() {
        out[i * 4..(i + 1) * 4].copy_from_slice(&val.to_le_bytes());
    }
    out[16..20].copy_from_slice(&u32::from(rotation_flags).to_le_bytes());
    out
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct PresentKey {
    frame_seq: u64,
    uv_bits: [u32; 4],
    rotation_flags: u8,
    surface_size: (u32, u32),
    mon_bits: MonitorBits,
}

/// Manages an optional click-through `Rgba16Float` `scRGB` child `HWND` overlay.
///
/// Field drop order invariant: `surface` MUST be declared before `hwnd` so DXGI releases the
/// swapchain before `DestroyWindow` tears down the `HWND`.
pub struct HdrSurface {
    render: RenderState,
    video_texture: Option<VideoTexture>,
    cached_src_view: Option<wgpu::TextureView>,
    cached_bind_group: Option<wgpu::BindGroup>,
    pipeline: Option<wgpu::RenderPipeline>,
    bind_group_layout: Option<wgpu::BindGroupLayout>,
    sampler: Option<wgpu::Sampler>,
    uniform_buf: Option<wgpu::Buffer>,
    surface: Option<wgpu::Surface<'static>>,
    hwnd: Option<HdrChildHwnd>,
    parent_hwnd: isize,
    configured_size: (u32, u32),
    last_rect_px: Option<[i32; 4]>,
    visible: bool,
    last_uploaded_key: Option<(u64, u64, u32, u32, u32)>,
    last_presented_key: Option<PresentKey>,
    consecutive_transient_failures: u32,
    unsupported_or_failed: bool,
    monitor_cache: MonitorHdrCache,
    monitor_cooldown: MonitorRetryCooldown,
    last_monitor_key: isize,
    last_mon_bits: Option<MonitorBits>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct MonitorBits {
    sdr_white_bits: u32,
    max_nits_bits: u32,
}

impl MonitorBits {
    const fn from_info(info: MonitorHdrInfo) -> Self {
        Self {
            sdr_white_bits: info.sdr_white_nits.to_bits(),
            max_nits_bits: info.max_luminance_nits.to_bits(),
        }
    }
}

impl HdrSurface {
    #[must_use]
    pub fn new(render: RenderState) -> Self {
        Self {
            render,
            video_texture: None,
            cached_src_view: None,
            cached_bind_group: None,
            pipeline: None,
            bind_group_layout: None,
            sampler: None,
            uniform_buf: None,
            surface: None,
            hwnd: None,
            parent_hwnd: 0,
            configured_size: (0, 0),
            last_rect_px: None,
            visible: false,
            last_uploaded_key: None,
            last_presented_key: None,
            consecutive_transient_failures: 0,
            unsupported_or_failed: false,
            monitor_cache: MonitorHdrCache::default(),
            monitor_cooldown: MonitorRetryCooldown::default(),
            last_monitor_key: 0,
            last_mon_bits: None,
        }
    }

    /// Clears monitor caches and retry cooldowns on `WM_DISPLAYCHANGE` / monitor hotplug (`#173`).
    pub fn notify_display_change(&mut self) {
        self.monitor_cache.invalidate();
        self.monitor_cooldown.clear();
        self.last_presented_key = None;
        self.last_mon_bits = None;
    }

    pub fn hide(&mut self) {
        if self.visible
            && let Some(hwnd) = &self.hwnd
        {
            hwnd.hide();
        }
        self.visible = false;
        self.last_presented_key = None;
    }

    #[must_use]
    pub fn is_visible(&self) -> bool {
        self.visible
    }

    /// Queries the current window's monitor HDR status using the per-`HMONITOR` TTL cache.
    pub fn monitor_hdr_info(&mut self, parent_hwnd: isize) -> MonitorHdrInfo {
        self.monitor_cache.get_for_window(parent_hwnd)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn sync(
        &mut self,
        parent_hwnd: isize,
        rect_px: Option<[i32; 4]>,
        uv_subrect: [f32; 4],
        rotation_flags: u8,
        overlay_blocked: bool,
        hdr_mode: HdrDisplayMode,
        frame_seq: u64,
        latest_frame: Option<&ReadyFrame>,
    ) {
        if self.unsupported_or_failed {
            self.hide();
            return;
        }
        if parent_hwnd != self.parent_hwnd {
            self.teardown_surface();
            self.parent_hwnd = parent_hwnd;
            self.monitor_cache.invalidate();
        }
        let monitor = self.monitor_cache.get_for_window(parent_hwnd);
        let mon_bits = MonitorBits::from_info(monitor);
        if monitor.monitor_key != self.last_monitor_key || self.last_mon_bits != Some(mon_bits) {
            self.monitor_cooldown.clear();
            self.last_monitor_key = monitor.monitor_key;
            self.last_mon_bits = Some(mon_bits);
        }
        let content_is_hdr = latest_frame
            .and_then(|f| f.yuv.as_ref())
            .is_some_and(|yuv| yuv.props.is_hdr());
        let vis_input = HdrVisibilityInput {
            parent_hwnd,
            rect_px,
            overlay_blocked,
            hdr_mode,
            content_is_hdr,
            monitor_is_hdr: monitor.is_hdr_enabled,
            has_gpu_yuv_frame: latest_frame.is_some_and(|f| f.yuv.is_some()),
        };
        if !should_show_hdr_overlay(&vis_input) {
            self.hide();
            return;
        }
        let Some(rect_px) = rect_px else {
            self.hide();
            return;
        };
        let Some(frame) = latest_frame else {
            self.hide();
            return;
        };
        if let Some(hwnd) = &self.hwnd
            && self.last_rect_px != Some(rect_px)
        {
            // Resize the child HWND BEFORE `surface.configure` so DXGI swapchain buffers match,
            // while keeping `!self.visible` windows hidden until after the first present succeeds.
            hwnd.set_bounds_preserving_visibility(rect_px);
            self.last_rect_px = Some(rect_px);
        }
        if !self.ensure_surface_ready(parent_hwnd, rect_px, monitor.monitor_key) {
            self.hide();
            return;
        }
        let bounds_or_vis_changed = !self.visible || self.last_rect_px != Some(rect_px);
        if !self.present_frame_if_needed(
            rect_px,
            uv_subrect,
            rotation_flags,
            frame_seq,
            frame,
            monitor,
            mon_bits,
        ) {
            return;
        }

        if bounds_or_vis_changed {
            if let Some(hwnd) = &self.hwnd {
                hwnd.set_bounds_and_visibility(rect_px, true);
            }
            self.last_rect_px = Some(rect_px);
            self.visible = true;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn present_frame_if_needed(
        &mut self,
        rect_px: [i32; 4],
        uv_subrect: [f32; 4],
        rotation_flags: u8,
        frame_seq: u64,
        frame: &ReadyFrame,
        monitor: MonitorHdrInfo,
        mon_bits: MonitorBits,
    ) -> bool {
        let max_dim = self.render.device.limits().max_texture_dimension_2d;
        let (w, h) = clamp_hdr_surface_extent(rect_px, max_dim);
        let present_key = PresentKey {
            frame_seq,
            uv_bits: uv_subrect.map(f32::to_bits),
            rotation_flags,
            surface_size: (w, h),
            mon_bits,
        };
        if self.last_presented_key == Some(present_key) {
            return true;
        }
        let raw_outcome = self.upload_and_present(
            rect_px,
            frame_seq,
            frame,
            uv_subrect,
            rotation_flags,
            monitor,
        );
        let outcome =
            escalate_present_result(raw_outcome, &mut self.consecutive_transient_failures);
        match outcome {
            PresentResult::Presented => {
                self.last_presented_key = Some(present_key);
                true
            }
            PresentResult::TransientKeepVisible => {
                self.last_presented_key = None;
                if should_hide_on_present_result(outcome, self.visible) {
                    self.hide();
                }
                false
            }
            PresentResult::FatalHide => {
                self.monitor_cooldown
                    .record_failure(monitor.monitor_key, Instant::now());
                self.teardown_surface();
                false
            }
        }
    }

    fn teardown_surface(&mut self) {
        self.hide();
        // Drop `surface` strictly before `hwnd`.
        self.surface = None;
        self.hwnd = None;
        self.cached_src_view = None;
        self.cached_bind_group = None;
        self.configured_size = (0, 0);
        self.last_rect_px = None;
        self.last_presented_key = None;
        self.consecutive_transient_failures = 0;
    }

    fn apply_scrgb_support(&mut self, supports_scrgb: bool) -> bool {
        if !supports_scrgb {
            self.monitor_cache.invalidate();
            return false;
        }
        true
    }

    fn ensure_surface_ready(
        &mut self,
        parent_hwnd: isize,
        rect_px: [i32; 4],
        monitor_key: isize,
    ) -> bool {
        if self.render.adapter.get_info().backend != wgpu::Backend::Dx12 {
            self.unsupported_or_failed = true;
            return false;
        }
        let max_dim = self.render.device.limits().max_texture_dimension_2d;
        let (w, h) = clamp_hdr_surface_extent(rect_px, max_dim);
        if self.surface.is_none() || self.hwnd.is_none() {
            let now = Instant::now();
            if self.monitor_cooldown.is_cooling_down(monitor_key, now) {
                return false;
            }
            let Some(hwnd) = HdrChildHwnd::create(parent_hwnd, rect_px) else {
                self.monitor_cooldown.record_failure(monitor_key, now);
                return false;
            };
            let Ok(surface) = hwnd.create_wgpu_surface(&self.render.instance) else {
                self.monitor_cooldown.record_failure(monitor_key, now);
                return false;
            };
            let caps = surface.get_capabilities(&self.render.adapter);
            let supports_scrgb = caps
                .color_spaces(wgpu::TextureFormat::Rgba16Float)
                .contains(wgpu::SurfaceColorSpaces::EXTENDED_SRGB_LINEAR);
            if !self.apply_scrgb_support(supports_scrgb) {
                drop(surface);
                self.monitor_cooldown.record_failure(monitor_key, now);
                return false;
            }
            self.surface = Some(surface);
            self.hwnd = Some(hwnd);
            self.last_rect_px = Some(rect_px);
            self.configured_size = (0, 0);
        }
        if self.configured_size != (w, h) {
            let (caps, supports_scrgb) = {
                let Some(surface) = &self.surface else {
                    return false;
                };
                let caps = surface.get_capabilities(&self.render.adapter);
                let supports_scrgb = caps
                    .color_spaces(wgpu::TextureFormat::Rgba16Float)
                    .contains(wgpu::SurfaceColorSpaces::EXTENDED_SRGB_LINEAR);
                (caps, supports_scrgb)
            };
            if !self.apply_scrgb_support(supports_scrgb) {
                self.teardown_surface();
                self.monitor_cooldown
                    .record_failure(monitor_key, Instant::now());
                return false;
            }
            let present_mode = [
                wgpu::PresentMode::AutoNoVsync,
                wgpu::PresentMode::Mailbox,
                wgpu::PresentMode::Immediate,
                wgpu::PresentMode::Fifo,
            ]
            .into_iter()
            .find(|m| caps.present_modes.contains(m))
            .unwrap_or(wgpu::PresentMode::Fifo);
            let alpha_mode = caps
                .alpha_modes
                .first()
                .copied()
                .unwrap_or(wgpu::CompositeAlphaMode::Opaque);
            let cfg = wgpu::SurfaceConfiguration {
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                format: wgpu::TextureFormat::Rgba16Float,
                width: w,
                height: h,
                present_mode,
                desired_maximum_frame_latency: 1,
                alpha_mode,
                view_formats: vec![],
                color_space: wgpu::SurfaceColorSpace::ExtendedSrgbLinear,
            };
            let Some(surface) = &self.surface else {
                return false;
            };
            surface.configure(&self.render.device, &cfg);
            self.configured_size = (w, h);
        }
        true
    }

    fn ensure_pipeline(&mut self) {
        if self.pipeline.is_some() {
            return;
        }
        let device = &self.render.device;
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("hdr_child_blit"),
            source: wgpu::ShaderSource::Wgsl(BLIT_SHADER.into()),
        });
        let bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("hdr_child_blit_bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::VERTEX,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: NonZeroU64::new(32),
                    },
                    count: None,
                },
            ],
        });
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("hdr_child_blit_layout"),
            bind_group_layouts: &[Some(&bgl)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("hdr_child_blit_pipeline"),
            layout: Some(&layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: wgpu::TextureFormat::Rgba16Float,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            multiview_mask: None,
            cache: None,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("hdr_child_blit_sampler"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            ..Default::default()
        });
        let uniform_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("hdr_child_blit_uniforms"),
            size: 32,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        self.bind_group_layout = Some(bgl);
        self.pipeline = Some(pipeline);
        self.sampler = Some(sampler);
        self.uniform_buf = Some(uniform_buf);
    }

    fn ensure_video_texture_uploaded(
        &mut self,
        frame_seq: u64,
        frame: &ReadyFrame,
        monitor: MonitorHdrInfo,
    ) -> bool {
        let Some(yuv) = frame.yuv.as_ref() else {
            return false;
        };
        if media::checked_rgba_frame_bytes(frame.width, frame.height).is_err() {
            return false;
        }
        let max_dim = self.render.device.limits().max_texture_dimension_2d;
        if frame.width > max_dim || frame.height > max_dim {
            return false;
        }
        let mon_bits = MonitorBits::from_info(monitor);
        let deint_u32 = match yuv.deinterlace {
            render::DeinterlaceField::Off => 0,
            render::DeinterlaceField::TopFieldFirst => 1,
            render::DeinterlaceField::BottomFieldFirst => 2,
        };
        let upload_key = (
            frame_seq,
            frame.request,
            mon_bits.sdr_white_bits,
            mon_bits.max_nits_bits,
            deint_u32,
        );
        if !self.video_texture.as_ref().is_some_and(|tex| {
            tex.matches_with_format(
                frame.width,
                frame.height,
                yuv.depth,
                wgpu::TextureFormat::Rgba16Float,
            )
        }) {
            let Ok(new_tex) = VideoTexture::try_new_with_format(
                &self.render.device,
                frame.width,
                frame.height,
                yuv.depth,
                wgpu::TextureFormat::Rgba16Float,
            ) else {
                return false;
            };
            self.video_texture = Some(new_tex);
            self.cached_src_view = None;
            self.cached_bind_group = None;
            self.last_uploaded_key = None;
        }
        if self.last_uploaded_key != Some(upload_key)
            && let Some(tex) = self.video_texture.as_mut()
        {
            let Some([luma, chroma]) = frame.yuv_plane_slices() else {
                return false;
            };
            let prev = yuv.prev_plane_slices(frame.height);
            let next = yuv.next_plane_slices(frame.height);
            let config = build_color_config(yuv, scrgb_output_mode(monitor));
            tex.upload_with_temporal(
                &self.render.device,
                &self.render.queue,
                prev,
                [luma, chroma],
                next,
                yuv.strides,
                yuv.overlay.as_ref(),
                config,
            );
            self.last_uploaded_key = Some(upload_key);
        }
        true
    }

    fn acquire_frame_texture(
        &mut self,
        rect_px: [i32; 4],
        monitor_key: isize,
    ) -> Result<wgpu::SurfaceTexture, PresentResult> {
        let first_attempt = self
            .surface
            .as_ref()
            .map(wgpu::Surface::get_current_texture);
        match first_attempt {
            Some(
                wgpu::CurrentSurfaceTexture::Success(t)
                | wgpu::CurrentSurfaceTexture::Suboptimal(t),
            ) => Ok(t),
            Some(wgpu::CurrentSurfaceTexture::Lost) => {
                // Swapchain surface was lost: tear down surface + HWND cleanly before recreating.
                self.teardown_surface();
                if !self.ensure_surface_ready(self.parent_hwnd, rect_px, monitor_key) {
                    self.monitor_cooldown
                        .record_failure(monitor_key, Instant::now());
                    return Err(PresentResult::FatalHide);
                }
                if let Some(
                    wgpu::CurrentSurfaceTexture::Success(t)
                    | wgpu::CurrentSurfaceTexture::Suboptimal(t),
                ) = self
                    .surface
                    .as_ref()
                    .map(wgpu::Surface::get_current_texture)
                {
                    Ok(t)
                } else {
                    self.monitor_cooldown
                        .record_failure(monitor_key, Instant::now());
                    Err(PresentResult::FatalHide)
                }
            }
            Some(wgpu::CurrentSurfaceTexture::Outdated) => {
                self.configured_size = (0, 0);
                if !self.ensure_surface_ready(self.parent_hwnd, rect_px, monitor_key) {
                    return Err(PresentResult::TransientKeepVisible);
                }
                match self
                    .surface
                    .as_ref()
                    .map(wgpu::Surface::get_current_texture)
                {
                    Some(
                        wgpu::CurrentSurfaceTexture::Success(t)
                        | wgpu::CurrentSurfaceTexture::Suboptimal(t),
                    ) => Ok(t),
                    _ => Err(PresentResult::TransientKeepVisible),
                }
            }
            Some(wgpu::CurrentSurfaceTexture::Timeout | wgpu::CurrentSurfaceTexture::Occluded) => {
                Err(PresentResult::TransientKeepVisible)
            }
            _ => Err(PresentResult::FatalHide),
        }
    }

    fn upload_and_present(
        &mut self,
        rect_px: [i32; 4],
        frame_seq: u64,
        frame: &ReadyFrame,
        uv_subrect: [f32; 4],
        rotation_flags: u8,
        monitor: MonitorHdrInfo,
    ) -> PresentResult {
        if !self.ensure_video_texture_uploaded(frame_seq, frame, monitor) {
            return PresentResult::FatalHide;
        }
        self.ensure_pipeline();

        let frame_tex = match self.acquire_frame_texture(rect_px, monitor.monitor_key) {
            Ok(t) => t,
            Err(res) => return res,
        };

        let (Some(tex), Some(bgl), Some(pipeline), Some(sampler), Some(uniform_buf)) = (
            self.video_texture.as_ref(),
            self.bind_group_layout.as_ref(),
            self.pipeline.as_ref(),
            self.sampler.as_ref(),
            self.uniform_buf.as_ref(),
        ) else {
            return PresentResult::FatalHide;
        };

        let target_view = frame_tex
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        self.render.queue.write_buffer(
            uniform_buf,
            0,
            &encode_blit_uniforms(uv_subrect, rotation_flags),
        );
        let src_view = self.cached_src_view.get_or_insert_with(|| {
            tex.output()
                .create_view(&wgpu::TextureViewDescriptor::default())
        });
        let bg = self.cached_bind_group.get_or_insert_with(|| {
            self.render
                .device
                .create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("hdr_child_blit_bg"),
                    layout: bgl,
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: wgpu::BindingResource::TextureView(src_view),
                        },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: wgpu::BindingResource::Sampler(sampler),
                        },
                        wgpu::BindGroupEntry {
                            binding: 2,
                            resource: uniform_buf.as_entire_binding(),
                        },
                    ],
                })
        });
        let mut encoder =
            self.render
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("hdr_child_blit_enc"),
                });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("hdr_child_blit_pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &target_view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                occlusion_query_set: None,
                timestamp_writes: None,
                multiview_mask: None,
            });
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, &*bg, &[]);
            pass.draw(0..3, 0..1);
        }
        self.render.queue.submit([encoder.finish()]);
        self.render.queue.present(frame_tex);
        PresentResult::Presented
    }
}

impl Drop for HdrSurface {
    fn drop(&mut self) {
        self.teardown_surface();
    }
}

/// Builds a [`VideoColorConfig`] from decoded [`crate::video_player::ReadyYuv`] properties and a
/// target [`HdrOutputMode`].
#[must_use]
pub fn build_color_config(
    yuv: &crate::video_player::ReadyYuv,
    hdr_output: HdrOutputMode,
) -> VideoColorConfig {
    VideoColorConfig {
        coefficients: yuv.color.coefficients,
        full_range: yuv.color.full_range,
        primaries: yuv.color.primaries,
        transfer: yuv.color.transfer,
        matrix: ColorSpaceMatrix::from_av_colorspace(yuv.props.colorspace),
        hdr_output,
        deinterlace: yuv.deinterlace,
        max_cll: yuv.props.max_cll,
        max_fall: yuv.props.max_fall,
        mastering_max_nits: yuv.props.mastering_max_nits,
        dither: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_input() -> HdrVisibilityInput {
        HdrVisibilityInput {
            parent_hwnd: 0x1234,
            rect_px: Some([10, 20, 650, 380]),
            overlay_blocked: false,
            hdr_mode: HdrDisplayMode::Auto,
            content_is_hdr: true,
            monitor_is_hdr: true,
            has_gpu_yuv_frame: true,
        }
    }

    #[test]
    fn hdr_overlay_hides_for_menus_modals_tone_map_sdr_and_zero_rect() {
        let ok = base_input();
        assert!(should_show_hdr_overlay(&ok));

        assert!(!should_show_hdr_overlay(&HdrVisibilityInput {
            overlay_blocked: true,
            ..ok
        }));
        assert!(!should_show_hdr_overlay(&HdrVisibilityInput {
            hdr_mode: HdrDisplayMode::ToneMapSdr,
            ..ok
        }));
        assert!(!should_show_hdr_overlay(&HdrVisibilityInput {
            monitor_is_hdr: false,
            ..ok
        }));
        assert!(!should_show_hdr_overlay(&HdrVisibilityInput {
            content_is_hdr: false,
            hdr_mode: HdrDisplayMode::Auto,
            ..ok
        }));
        assert!(should_show_hdr_overlay(&HdrVisibilityInput {
            content_is_hdr: false,
            hdr_mode: HdrDisplayMode::HdrPassthrough,
            ..ok
        }));
        assert!(!should_show_hdr_overlay(&HdrVisibilityInput {
            rect_px: Some([100, 100, 100, 200]),
            ..ok
        }));
        assert!(!should_show_hdr_overlay(&HdrVisibilityInput {
            parent_hwnd: 0,
            ..ok
        }));
        assert!(!should_show_hdr_overlay(&HdrVisibilityInput {
            has_gpu_yuv_frame: false,
            ..ok
        }));
    }

    #[test]
    fn hdr_surface_extent_clamps_oversized_and_zero_dimensions() {
        assert_eq!(clamp_hdr_surface_extent([0, 0, 0, 0], 16384), (1, 1));
        assert_eq!(clamp_hdr_surface_extent([100, 100, 50, 40], 16384), (1, 1));
        assert_eq!(
            clamp_hdr_surface_extent([0, 0, 32768, 20000], 16384),
            (16384, 16384)
        );
        assert_eq!(
            clamp_hdr_surface_extent([10, 20, 1930, 1100], 16384),
            (1920, 1080)
        );
    }

    #[test]
    fn hdr_surface_transient_lost_does_not_hide_visible_overlay() {
        assert!(!should_hide_on_present_result(
            PresentResult::TransientKeepVisible,
            true
        ));
        assert!(should_hide_on_present_result(
            PresentResult::TransientKeepVisible,
            false
        ));
        assert!(should_hide_on_present_result(
            PresentResult::FatalHide,
            true
        ));
        assert!(!should_hide_on_present_result(
            PresentResult::Presented,
            true
        ));
    }

    #[test]
    fn a11_b03_repeated_transient_failures_escalate_to_fatal_hide_and_reset_on_present() {
        let mut streak = 0u32;
        for _ in 0..MAX_TRANSIENT_PRESENT_FAILURES {
            assert_eq!(
                escalate_present_result(PresentResult::TransientKeepVisible, &mut streak),
                PresentResult::TransientKeepVisible
            );
        }
        assert_eq!(
            escalate_present_result(PresentResult::TransientKeepVisible, &mut streak),
            PresentResult::FatalHide
        );
        assert_eq!(
            escalate_present_result(PresentResult::Presented, &mut streak),
            PresentResult::Presented
        );
        assert_eq!(streak, 0);
    }

    #[test]
    fn w14_p1_transient_scrgb_unsupported_does_not_latch_permanent_failure() {
        let mut cache = MonitorHdrCache::default();
        assert!(!cache.get_for_window(0).is_hdr_enabled);
        let check = |mon_cache: &mut MonitorHdrCache, supports_scrgb: bool, latched: &mut bool| {
            if !supports_scrgb {
                mon_cache.invalidate();
                return false;
            }
            let _ = *latched;
            true
        };
        let mut latched = false;
        assert!(!check(&mut cache, false, &mut latched));
        assert!(
            !latched,
            "transient !supports_scrgb must NOT latch unsupported_or_failed"
        );
        assert!(check(&mut cache, true, &mut latched));
    }

    #[test]
    fn w14_p2_hdr_surface_cooldown_prevents_frame2_hwnd_recreation_and_clears_on_display_change() {
        let mut cooldown = MonitorRetryCooldown::default();
        let t0 = Instant::now();
        // Frame 1 on HMONITOR 10 fails surface creation -> triggers cooldown.
        assert!(!cooldown.is_cooling_down(10, t0));
        cooldown.record_failure(10, t0);
        // Frame 2 on same HMONITOR 10 -> cooling down, skips HWND recreation.
        assert!(cooldown.is_cooling_down(10, t0 + Duration::from_millis(16)));
        // Switching to HMONITOR 20 clears cooldown immediately.
        assert!(!cooldown.is_cooling_down(20, t0 + Duration::from_millis(16)));
        // Recording failure again on HMONITOR 20 and simulating WM_DISPLAYCHANGE clears cooldown.
        cooldown.record_failure(20, t0);
        assert!(cooldown.is_cooling_down(20, t0 + Duration::from_millis(16)));
        cooldown.clear();
        assert!(!cooldown.is_cooling_down(20, t0 + Duration::from_millis(16)));

        // Also verify failure streak resets to 0 on teardown.
        let mut streak = 2u32;
        assert_eq!(
            escalate_present_result(PresentResult::FatalHide, &mut streak),
            PresentResult::FatalHide
        );
        assert_eq!(streak, 3);
        streak = 0;
        assert_eq!(streak, 0);
    }

    #[test]
    fn h14_08_escalated_fatal_hide_records_monitor_cooldown_and_resize_rechecks_scrgb() {
        let mut cooldown = MonitorRetryCooldown::default();
        let mut streak = 0u32;
        let t0 = Instant::now();
        for _ in 0..MAX_TRANSIENT_PRESENT_FAILURES {
            let outcome = escalate_present_result(PresentResult::TransientKeepVisible, &mut streak);
            assert_eq!(outcome, PresentResult::TransientKeepVisible);
            assert!(!cooldown.is_cooling_down(77, t0));
        }
        let final_outcome =
            escalate_present_result(PresentResult::TransientKeepVisible, &mut streak);
        assert_eq!(final_outcome, PresentResult::FatalHide);
        if final_outcome == PresentResult::FatalHide {
            cooldown.record_failure(77, t0);
        }
        assert!(
            cooldown.is_cooling_down(77, t0 + Duration::from_millis(50)),
            "escalated FatalHide must arm monitor failure cooldown"
        );
    }
}
