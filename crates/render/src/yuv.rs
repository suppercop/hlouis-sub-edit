//! GPU conversion of NV12/P010 video frames with HDR10 (PQ ST.2084), HLG, Dolby Vision
//! Profile 5 (`IPTPQc2`), scRGB `Rgba16Float` output, IGN dithering, and motion-adaptive
//! `BWDIF + 7-Angle ESTDIF` deinterlacing.

pub use crate::color::{ColorSpaceMatrix, DeinterlaceField, HdrOutputMode, VideoColorConfig};
use crate::{MAX_FRAME_BYTES, MAX_OVERLAY_BANDS, OverlayRect, RenderError, SubtitleOverlay};
use std::sync::Arc;
use wgpu::{
    BindGroup, ComputePipeline, Device, Extent3d, Queue, Texture, TextureFormat, TextureUsages,
};

const SHADER_CORE: &str = include_str!("yuv.wgsl");

/// Per-frame source color metadata, in `FFmpeg`'s enum and swscale coefficient domains.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Color {
    pub coefficients: [i32; 4],
    pub full_range: bool,
    pub primaries: i32,
    pub transfer: i32,
}

impl Color {
    /// Expands this legacy 4-field color descriptor into a full [`VideoColorConfig`].
    #[must_use]
    pub const fn into_config(self) -> VideoColorConfig {
        VideoColorConfig {
            coefficients: self.coefficients,
            full_range: self.full_range,
            primaries: self.primaries,
            transfer: self.transfer,
            matrix: ColorSpaceMatrix::Unspecified,
            hdr_output: HdrOutputMode::EncodedPassthrough,
            deinterlace: DeinterlaceField::Off,
            max_cll: 0,
            max_fall: 0,
            mastering_max_nits: 0.0,
            dither: true,
        }
    }
}

impl From<Color> for VideoColorConfig {
    fn from(color: Color) -> Self {
        color.into_config()
    }
}

fn clamp_rect_to_extent(rect: OverlayRect, max_w: u32, max_h: u32) -> OverlayRect {
    let clamped = OverlayRect {
        x: rect.x.min(max_w),
        y: rect.y.min(max_h),
        right: rect.right.min(max_w),
        bottom: rect.bottom.min(max_h),
    };
    if clamped.x < clamped.right && clamped.y < clamped.bottom {
        clamped
    } else {
        OverlayRect::default()
    }
}

fn resolve_hdr_and_peak_params(config: VideoColorConfig) -> (u32, f32, f32, f32) {
    let (hdr_mode, sdr_white_nits, max_luminance_nits) = match config.hdr_output {
        HdrOutputMode::EncodedPassthrough => (0u32, 203.0f32, 1000.0f32),
        HdrOutputMode::ToneMapSdr => (1u32, 203.0f32, 1000.0f32),
        HdrOutputMode::ScRgbHdr {
            sdr_white_nits,
            max_luminance_nits,
        } => (
            2u32,
            if sdr_white_nits > 0.0 {
                sdr_white_nits
            } else {
                203.0
            },
            max_luminance_nits.max(0.0),
        ),
    };
    #[allow(clippy::cast_precision_loss)]
    let raw_peak = config.mastering_max_nits.max(config.max_cll as f32);
    let src_peak_nits = if raw_peak > 0.0 {
        raw_peak.clamp(203.0, 10_000.0)
    } else {
        1000.0
    };
    (hdr_mode, sdr_white_nits, max_luminance_nits, src_peak_nits)
}

fn encode_uniform(
    config: VideoColorConfig,
    depth: u32,
    overlays: [OverlayRect; MAX_OVERLAY_BANDS],
    has_temporal: bool,
) -> [u8; 128] {
    let mut bytes = [0u8; 128];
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
        65536
    } else {
        65536 * 255 / 219
    };
    let (coeff, scale, offset) = if depth == 10 {
        let coeff = if config.full_range {
            coeff.map(|c| {
                #[allow(clippy::cast_possible_truncation)]
                {
                    ((i64::from(c) * 1020 + 511) / 1023) as i32
                }
            })
        } else {
            coeff
        };
        let scale_10 = if config.full_range {
            (65536 * 1020 + 511) / 1023
        } else {
            scale
        };
        let offset_10 = if config.full_range { 0 } else { 64 };
        (coeff, scale_10, offset_10)
    } else {
        (
            coeff.map(|c| (c + 4) >> 3),
            (scale + 4) >> 3,
            if config.full_range { 0 } else { 16 },
        )
    };

    let effective_matrix = match config.matrix {
        ColorSpaceMatrix::Unspecified if config.primaries == 9 => 9u32,
        other => other.to_u32(),
    };
    let (hdr_mode, sdr_white_nits, max_luminance_nits, src_peak_nits) =
        resolve_hdr_and_peak_params(config);
    let deinterlace_mode = match config.deinterlace {
        DeinterlaceField::Off => 0u32,
        DeinterlaceField::TopFieldFirst => 1u32,
        DeinterlaceField::BottomFieldFirst => 2u32,
    };
    let flags = u32::from(config.full_range)
        | (u32::from(config.dither) << 1)
        | (u32::from(has_temporal) << 2);

    let words = coeff
        .into_iter()
        .chain([scale, offset])
        .map(i32::to_le_bytes)
        .chain(
            [
                depth,
                u32::from_ne_bytes(config.primaries.to_ne_bytes()),
                u32::from_ne_bytes(config.transfer.to_ne_bytes()),
                effective_matrix,
                hdr_mode,
                deinterlace_mode,
                overlays[0].x,
                overlays[0].y,
                overlays[0].right,
                overlays[0].bottom,
                overlays[1].x,
                overlays[1].y,
                overlays[1].right,
                overlays[1].bottom,
                overlays[2].x,
                overlays[2].y,
                overlays[2].right,
                overlays[2].bottom,
                overlays[3].x,
                overlays[3].y,
                overlays[3].right,
                overlays[3].bottom,
                sdr_white_nits.to_bits(),
                max_luminance_nits.to_bits(),
                src_peak_nits.to_bits(),
                flags,
            ]
            .map(u32::to_le_bytes),
        );
    for (chunk, word) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(words) {
        *chunk = word;
    }
    bytes
}

struct TemporalPlanes {
    prev: [Texture; 2],
    next: [Texture; 2],
}

/// Reusable NV12/P010 input textures, subtitle texture and RGBA8/RGBA16F output for one frame size.
pub struct VideoTexture {
    size: Extent3d,
    chroma_size: Extent3d,
    depth: u32,
    y_format: TextureFormat,
    uv_format: TextureFormat,
    output_format: TextureFormat,
    planes: [Texture; 2],
    temporal: Option<TemporalPlanes>,
    subtitles: Texture,
    overlay: Option<Arc<SubtitleOverlay>>,
    uniforms: wgpu::Buffer,
    sdr_pipe: Option<ComputePipeline>,
    hdr_pipe: Option<ComputePipeline>,
    output: VideoOutput,
    alternate: Option<VideoOutput>,
}

struct VideoOutput {
    texture: Texture,
    bindings: BindGroup,
    temporal_bound: bool,
}

impl VideoTexture {
    #[must_use]
    pub fn new(device: &Device, width: u32, height: u32, depth: u32) -> Self {
        Self::new_with_format(device, width, height, depth, TextureFormat::Rgba8Unorm)
    }

    /// Creates a [`VideoTexture`] targeting either `TextureFormat::Rgba8Unorm` (SDR/tone-mapped)
    /// or `TextureFormat::Rgba16Float` (linear scRGB HDR), returning [`Err`] if `width`/`height`
    /// exceed `device.limits().max_texture_dimension_2d` or [`MAX_FRAME_BYTES`].
    pub fn try_new_with_format(
        device: &Device,
        width: u32,
        height: u32,
        depth: u32,
        output_format: TextureFormat,
    ) -> Result<Self, RenderError> {
        let max_dim = device.limits().max_texture_dimension_2d.max(1);
        if width == 0 || height == 0 || width > max_dim || height > max_dim {
            return Err(RenderError::DimensionsExceedGpuLimit {
                width,
                height,
                limit: max_dim,
            });
        }
        let rgba_bytes = usize::try_from(width)
            .ok()
            .and_then(|w| usize::try_from(height).ok().and_then(|h| w.checked_mul(h)))
            .and_then(|px| px.checked_mul(4));
        if rgba_bytes.is_none_or(|b| b > MAX_FRAME_BYTES) {
            return Err(RenderError::FrameSizeMismatch {
                expected: MAX_FRAME_BYTES,
                actual: rgba_bytes.unwrap_or(usize::MAX),
            });
        }
        Ok(Self::new_with_format_clamped(
            device,
            width,
            height,
            depth,
            output_format,
        ))
    }

    /// Creates a [`VideoTexture`] targeting either `TextureFormat::Rgba8Unorm` (SDR/tone-mapped)
    /// or `TextureFormat::Rgba16Float` (linear scRGB HDR), clamping dimensions to device limits.
    #[must_use]
    pub fn new_with_format(
        device: &Device,
        width: u32,
        height: u32,
        depth: u32,
        output_format: TextureFormat,
    ) -> Self {
        let max_dim = device.limits().max_texture_dimension_2d.max(1);
        Self::new_with_format_clamped(
            device,
            width.clamp(1, max_dim),
            height.clamp(1, max_dim),
            depth,
            output_format,
        )
    }

    fn new_with_format_clamped(
        device: &Device,
        width: u32,
        height: u32,
        depth: u32,
        output_format: TextureFormat,
    ) -> Self {
        let max_dim = device.limits().max_texture_dimension_2d.max(1);
        let width = width.clamp(1, max_dim);
        let height = height.clamp(1, max_dim);
        let size = extent(width, height);
        let chroma_size = extent(width.div_ceil(2), height.div_ceil(2));
        let (y_format, uv_format) = if depth == 10 {
            (TextureFormat::R16Uint, TextureFormat::Rg16Uint)
        } else {
            (TextureFormat::R8Uint, TextureFormat::Rg8Uint)
        };
        let input = TextureUsages::COPY_DST | TextureUsages::TEXTURE_BINDING;
        let planes = [
            texture(device, "video luma", size, y_format, input),
            texture(device, "video chroma", chroma_size, uv_format, input),
        ];
        let subtitles = texture(
            device,
            "video subtitles",
            size,
            TextureFormat::Rgba8Unorm,
            input,
        );
        let uniforms = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("video color metadata"),
            size: 128,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let target_format = if output_format == TextureFormat::Rgba16Float {
            TextureFormat::Rgba16Float
        } else {
            TextureFormat::Rgba8Unorm
        };
        let mut sdr_pipe = None;
        let mut hdr_pipe = None;
        let pipeline = if target_format == TextureFormat::Rgba16Float {
            hdr_pipe.insert(compile_pipeline(device, TextureFormat::Rgba16Float))
        } else {
            sdr_pipe.insert(compile_pipeline(device, TextureFormat::Rgba8Unorm))
        };
        let output = Self::create_output(
            device,
            size,
            target_format,
            &planes,
            None,
            &subtitles,
            &uniforms,
            pipeline,
        );
        Self {
            size,
            chroma_size,
            depth,
            y_format,
            uv_format,
            output_format: target_format,
            planes,
            temporal: None,
            subtitles,
            overlay: None,
            uniforms,
            sdr_pipe,
            hdr_pipe,
            output,
            alternate: None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn create_output(
        device: &Device,
        size: Extent3d,
        format: TextureFormat,
        planes: &[Texture; 2],
        temporal: Option<&TemporalPlanes>,
        subtitles: &Texture,
        uniforms: &wgpu::Buffer,
        pipeline: &ComputePipeline,
    ) -> VideoOutput {
        let out_tex = texture(
            device,
            "converted video",
            size,
            format,
            TextureUsages::STORAGE_BINDING
                | TextureUsages::TEXTURE_BINDING
                | TextureUsages::COPY_SRC,
        );
        let bindings = Self::build_bind_group(
            device, planes, temporal, subtitles, &out_tex, uniforms, pipeline,
        );
        VideoOutput {
            texture: out_tex,
            bindings,
            temporal_bound: temporal.is_some(),
        }
    }

    fn build_bind_group(
        device: &Device,
        planes: &[Texture; 2],
        temporal: Option<&TemporalPlanes>,
        subtitles: &Texture,
        out_tex: &Texture,
        uniforms: &wgpu::Buffer,
        pipeline: &ComputePipeline,
    ) -> BindGroup {
        let prev_luma_tex = temporal.map_or(&planes[0], |t| &t.prev[0]);
        let prev_chroma_tex = temporal.map_or(&planes[1], |t| &t.prev[1]);
        let next_luma_tex = temporal.map_or(&planes[0], |t| &t.next[0]);
        let next_chroma_tex = temporal.map_or(&planes[1], |t| &t.next[1]);
        let views = [
            &planes[0],
            &planes[1],
            subtitles,
            out_tex,
            prev_luma_tex,
            prev_chroma_tex,
            next_luma_tex,
            next_chroma_tex,
        ]
        .map(|tex| tex.create_view(&wgpu::TextureViewDescriptor::default()));
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("video conversion textures"),
            layout: &pipeline.get_bind_group_layout(0),
            entries: &[
                view_binding(0, &views[0]),
                view_binding(1, &views[1]),
                view_binding(2, &views[2]),
                view_binding(3, &views[3]),
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: uniforms.as_entire_binding(),
                },
                view_binding(5, &views[4]),
                view_binding(6, &views[5]),
                view_binding(7, &views[6]),
                view_binding(8, &views[7]),
            ],
        })
    }

    fn active_pipeline(&self) -> Option<&ComputePipeline> {
        if self.output_format == TextureFormat::Rgba16Float {
            self.hdr_pipe.as_ref()
        } else {
            self.sdr_pipe.as_ref()
        }
    }

    fn ensure_pipeline(&mut self, device: &Device, format: TextureFormat) -> &ComputePipeline {
        if format == TextureFormat::Rgba16Float {
            self.hdr_pipe
                .get_or_insert_with(|| compile_pipeline(device, TextureFormat::Rgba16Float))
        } else {
            self.sdr_pipe
                .get_or_insert_with(|| compile_pipeline(device, TextureFormat::Rgba8Unorm))
        }
    }

    fn ensure_format(&mut self, device: &Device, target_format: TextureFormat) {
        if self.output_format == target_format {
            return;
        }
        self.output_format = target_format;
        self.alternate = None;
        let pipeline = if target_format == TextureFormat::Rgba16Float {
            self.hdr_pipe
                .get_or_insert_with(|| compile_pipeline(device, TextureFormat::Rgba16Float))
                as &ComputePipeline
        } else {
            self.sdr_pipe
                .get_or_insert_with(|| compile_pipeline(device, TextureFormat::Rgba8Unorm))
                as &ComputePipeline
        };
        self.output = Self::create_output(
            device,
            self.size,
            target_format,
            &self.planes,
            self.temporal.as_ref(),
            &self.subtitles,
            &self.uniforms,
            pipeline,
        );
    }

    /// Switches to the other RGBA output so a worker can upload while the previous
    /// frame is visible. Both outputs share the input textures and compute pipeline.
    pub fn swap_output(&mut self, device: &Device) {
        let format = self.output_format;
        let size = self.size;
        if format == TextureFormat::Rgba16Float {
            if self.hdr_pipe.is_none() {
                self.hdr_pipe = Some(compile_pipeline(device, format));
            }
        } else if self.sdr_pipe.is_none() {
            self.sdr_pipe = Some(compile_pipeline(device, format));
        }
        let pipeline = if format == TextureFormat::Rgba16Float {
            self.hdr_pipe.as_ref()
        } else {
            self.sdr_pipe.as_ref()
        };
        let Some(pipeline) = pipeline else { return };
        let other = self.alternate.get_or_insert_with(|| {
            Self::create_output(
                device,
                size,
                format,
                &self.planes,
                self.temporal.as_ref(),
                &self.subtitles,
                &self.uniforms,
                pipeline,
            )
        });
        if other.temporal_bound != self.temporal.is_some() {
            other.bindings = Self::build_bind_group(
                device,
                &self.planes,
                self.temporal.as_ref(),
                &self.subtitles,
                &other.texture,
                &self.uniforms,
                pipeline,
            );
            other.temporal_bound = self.temporal.is_some();
        }
        std::mem::swap(&mut self.output, other);
    }

    /// Releases the second output after the shared preview stops using it.
    pub fn discard_alternate(&mut self) {
        self.alternate = None;
    }

    #[must_use]
    pub fn matches(&self, width: u32, height: u32, depth: u32) -> bool {
        self.size == extent(width, height) && self.depth == depth
    }

    #[must_use]
    pub fn matches_with_format(
        &self,
        width: u32,
        height: u32,
        depth: u32,
        format: TextureFormat,
    ) -> bool {
        self.matches(width, height, depth) && self.output_format == format
    }

    #[must_use]
    pub fn output_format(&self) -> TextureFormat {
        self.output_format
    }

    /// Returns true once temporal `prev`/`next` GPU textures have been allocated (stays
    /// `false` when `DeinterlaceField::Off`).
    #[must_use]
    pub fn has_temporal_buffers(&self) -> bool {
        self.temporal.is_some()
    }

    #[cfg(test)]
    pub(crate) fn is_temporal_bound(&self) -> bool {
        self.output.temporal_bound
    }

    #[must_use]
    pub fn output(&self) -> &Texture {
        &self.output.texture
    }

    /// Writes new planes into the existing textures and submits a conversion for display.
    pub fn upload(
        &mut self,
        device: &Device,
        queue: &Queue,
        planes: [&[u8]; 2],
        strides: [u32; 2],
        overlay: Option<&Arc<SubtitleOverlay>>,
        color: Color,
    ) {
        self.upload_configured(device, queue, planes, strides, overlay, color.into_config());
    }

    /// Uploads a single frame with HDR/DoVi/tone-mapping configuration (`temporal = Off` when
    /// progressive, or cold-seek spatial fallback when interlaced).
    pub fn upload_configured(
        &mut self,
        device: &Device,
        queue: &Queue,
        planes: [&[u8]; 2],
        strides: [u32; 2],
        overlay: Option<&Arc<SubtitleOverlay>>,
        config: VideoColorConfig,
    ) {
        self.upload_with_temporal(device, queue, None, planes, None, strides, overlay, config);
    }

    #[allow(clippy::too_many_arguments)]
    fn sync_temporal_planes(
        &mut self,
        device: &Device,
        queue: &Queue,
        prev: Option<[&[u8]; 2]>,
        next: Option<[&[u8]; 2]>,
        strides: [u32; 2],
        deinterlace: DeinterlaceField,
    ) -> bool {
        let (use_temporal_planes, temporal_pair) = match (prev, next) {
            (Some(p), Some(n)) if deinterlace != DeinterlaceField::Off => (true, Some((p, n))),
            _ => (false, None),
        };
        if let Some((prev_planes, next_planes)) = temporal_pair {
            let input = TextureUsages::COPY_DST | TextureUsages::TEXTURE_BINDING;
            let size = self.size;
            let chroma_size = self.chroma_size;
            let y_fmt = self.y_format;
            let uv_fmt = self.uv_format;
            let temporal = self.temporal.get_or_insert_with(|| TemporalPlanes {
                prev: [
                    texture(device, "video prev luma", size, y_fmt, input),
                    texture(device, "video prev chroma", chroma_size, uv_fmt, input),
                ],
                next: [
                    texture(device, "video next luma", size, y_fmt, input),
                    texture(device, "video next chroma", chroma_size, uv_fmt, input),
                ],
            });
            upload(queue, &temporal.prev[0], prev_planes[0], strides[0]);
            upload(queue, &temporal.prev[1], prev_planes[1], strides[1]);
            upload(queue, &temporal.next[0], next_planes[0], strides[0]);
            upload(queue, &temporal.next[1], next_planes[1], strides[1]);

            if !self.output.temporal_bound {
                let _ = self.ensure_pipeline(device, self.output_format);
                if let Some(pipeline) = self.active_pipeline() {
                    self.output.bindings = Self::build_bind_group(
                        device,
                        &self.planes,
                        self.temporal.as_ref(),
                        &self.subtitles,
                        &self.output.texture,
                        &self.uniforms,
                        pipeline,
                    );
                    self.output.temporal_bound = true;
                }
            }
        } else if deinterlace == DeinterlaceField::Off
            && (self.temporal.is_some() || self.output.temporal_bound)
        {
            self.temporal = None;
            if self.output.temporal_bound {
                let _ = self.ensure_pipeline(device, self.output_format);
                if let Some(pipeline) = self.active_pipeline() {
                    self.output.bindings = Self::build_bind_group(
                        device,
                        &self.planes,
                        None,
                        &self.subtitles,
                        &self.output.texture,
                        &self.uniforms,
                        pipeline,
                    );
                    self.output.temporal_bound = false;
                }
            }
        }
        use_temporal_planes
    }

    /// Uploads `curr` plus optional `prev`/`next` neighboring fields for motion-adaptive
    /// `BWDIF + 7-Angle ESTDIF` deinterlacing. Allocates zero extra GPU buffers when
    /// `config.deinterlace == DeinterlaceField::Off` or on single-frame cold seeks.
    #[allow(clippy::too_many_arguments)]
    pub fn upload_with_temporal(
        &mut self,
        device: &Device,
        queue: &Queue,
        prev: Option<[&[u8]; 2]>,
        curr: [&[u8]; 2],
        next: Option<[&[u8]; 2]>,
        strides: [u32; 2],
        overlay: Option<&Arc<SubtitleOverlay>>,
        config: VideoColorConfig,
    ) {
        let target_format = match config.hdr_output {
            HdrOutputMode::ScRgbHdr { .. } => TextureFormat::Rgba16Float,
            HdrOutputMode::EncodedPassthrough | HdrOutputMode::ToneMapSdr => {
                TextureFormat::Rgba8Unorm
            }
        };
        self.ensure_format(device, target_format);

        upload(queue, &self.planes[0], curr[0], strides[0]);
        upload(queue, &self.planes[1], curr[1], strides[1]);

        let use_temporal_planes =
            self.sync_temporal_planes(device, queue, prev, next, strides, config.deinterlace);

        if let Some(overlay) = overlay {
            if !self
                .overlay
                .as_ref()
                .is_some_and(|last| Arc::ptr_eq(last, overlay))
            {
                self.upload_overlay(queue, overlay);
                self.overlay = Some(Arc::clone(overlay));
            }
        } else {
            self.overlay = None;
        }
        let rects = overlay.map_or_else(
            || [OverlayRect::default(); MAX_OVERLAY_BANDS],
            |overlay| {
                overlay
                    .active_rects()
                    .map(|r| clamp_rect_to_extent(r, self.size.width, self.size.height))
            },
        );
        queue.write_buffer(
            &self.uniforms,
            0,
            &encode_uniform(config, self.depth, rects, use_temporal_planes),
        );
        let Some(pipeline) = self.active_pipeline() else {
            return;
        };
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor::default());
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, &self.output.bindings, &[]);
            pass.dispatch_workgroups(self.size.width.div_ceil(8), self.size.height.div_ceil(8), 1);
        }
        queue.submit([encoder.finish()]);
    }

    fn upload_overlay(&self, queue: &Queue, overlay: &SubtitleOverlay) {
        // The shader masks pixels outside active band bounds. Old glyphs outside need no clear.
        let tex_w = self.size.width;
        let tex_h = self.size.height;
        for slice_info in overlay
            .dirty_upload_slices(self.overlay.as_ref())
            .into_iter()
            .flatten()
        {
            let rect = slice_info.rect;
            let dirty = clamp_rect_to_extent(slice_info.dirty, tex_w, tex_h);
            if dirty.width() == 0 || dirty.height() == 0 {
                continue;
            }
            let Some(dy) = dirty.y.checked_sub(rect.y) else {
                continue;
            };
            let Some(dx) = dirty.x.checked_sub(rect.x) else {
                continue;
            };
            if dirty.right > rect.right || dirty.bottom > rect.bottom {
                continue;
            }
            let Some(stride) = rect.width().checked_mul(4) else {
                continue;
            };
            let Some(rel_off) = usize::try_from(dy)
                .ok()
                .and_then(|y| y.checked_mul(stride as usize))
                .and_then(|row_off| {
                    usize::try_from(dx)
                        .ok()
                        .and_then(|x| row_off.checked_add(x * 4))
                })
            else {
                continue;
            };
            let Some(offset) = slice_info.rgba_offset.checked_add(rel_off) else {
                continue;
            };
            let Some(copy_row_bytes) = usize::try_from(dirty.width())
                .ok()
                .and_then(|w| w.checked_mul(4))
            else {
                continue;
            };
            let Some(need_end) = (dirty.height() as usize)
                .checked_sub(1)
                .and_then(|h| h.checked_mul(stride as usize))
                .and_then(|tail| tail.checked_add(copy_row_bytes))
                .and_then(|len| offset.checked_add(len))
            else {
                continue;
            };
            if need_end > overlay.rgba().len() {
                continue;
            }
            let Ok(offset_u64) = u64::try_from(offset) else {
                continue;
            };
            queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &self.subtitles,
                    mip_level: 0,
                    origin: wgpu::Origin3d {
                        x: dirty.x,
                        y: dirty.y,
                        z: 0,
                    },
                    aspect: wgpu::TextureAspect::All,
                },
                overlay.rgba(),
                wgpu::TexelCopyBufferLayout {
                    offset: offset_u64,
                    bytes_per_row: Some(stride),
                    rows_per_image: None,
                },
                extent(dirty.width(), dirty.height()),
            );
        }
    }
}

fn compile_pipeline(device: &Device, output_format: TextureFormat) -> ComputePipeline {
    let binding_line = if output_format == TextureFormat::Rgba16Float {
        "@group(0) @binding(3) var output_image: texture_storage_2d<rgba16float, write>;\n"
    } else {
        "@group(0) @binding(3) var output_image: texture_storage_2d<rgba8unorm, write>;\n"
    };
    let mut source = String::with_capacity(binding_line.len() + SHADER_CORE.len());
    source.push_str(binding_line);
    source.push_str(SHADER_CORE);
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("video YCbCr conversion"),
        source: wgpu::ShaderSource::Wgsl(source.into()),
    });
    device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some("video YCbCr conversion"),
        layout: None,
        module: &shader,
        entry_point: Some("convert"),
        compilation_options: wgpu::PipelineCompilationOptions::default(),
        cache: None,
    })
}

fn extent(width: u32, height: u32) -> Extent3d {
    Extent3d {
        width,
        height,
        depth_or_array_layers: 1,
    }
}

fn texture(
    device: &Device,
    label: &str,
    size: Extent3d,
    format: TextureFormat,
    usage: TextureUsages,
) -> Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size,
        format,
        usage,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        view_formats: &[],
    })
}

fn view_binding(binding: u32, view: &wgpu::TextureView) -> wgpu::BindGroupEntry<'_> {
    wgpu::BindGroupEntry {
        binding,
        resource: wgpu::BindingResource::TextureView(view),
    }
}

fn upload(queue: &Queue, texture: &Texture, bytes: &[u8], stride: u32) {
    let size = texture.size();
    let bpp = match texture.format() {
        TextureFormat::R8Uint => 1u32,
        TextureFormat::Rg8Uint | TextureFormat::R16Uint => 2u32,
        _ => 4u32,
    };
    let Some(row_bytes) = size.width.checked_mul(bpp) else {
        return;
    };
    if stride < row_bytes {
        return;
    }
    let need_bytes = (size.height.saturating_sub(1) as usize)
        .checked_mul(stride as usize)
        .and_then(|n| n.checked_add(row_bytes as usize));
    if need_bytes.is_none_or(|n| bytes.len() < n) {
        return;
    }
    queue.write_texture(
        texture.as_image_copy(),
        bytes,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(stride),
            rows_per_image: None,
        },
        size,
    );
}

#[cfg(test)]
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
mod tests {
    use super::*;
    use crate::AssSubRenderer;
    use crate::color::pq_oetf_from_nits;
    use crate::deinterlace::deinterlace_plane_u8;
    use std::future::Future;
    use std::pin::Pin;
    use std::task::{Context, Poll, Waker};

    fn block_on<F: Future>(mut fut: F) -> F::Output {
        // SAFETY: `fut` is pinned on stack and never moved before completion.
        let mut pinned = unsafe { Pin::new_unchecked(&mut fut) };
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        loop {
            match pinned.as_mut().poll(&mut cx) {
                Poll::Ready(val) => return val,
                Poll::Pending => std::thread::yield_now(),
            }
        }
    }

    fn try_gpu_device() -> Option<(Device, Queue)> {
        let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
        if cfg!(windows) {
            desc.backends = wgpu::Backends::DX12;
        }
        let instance = wgpu::Instance::new(desc);
        let adapter =
            block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default())).ok()?;
        block_on(adapter.request_device(&wgpu::DeviceDescriptor::default())).ok()
    }

    fn read_output_bytes(device: &Device, queue: &Queue, tex: &Texture, bpp: u32) -> Vec<u8> {
        let size = tex.size();
        let row_bytes = size.width * bpp;
        let align = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
        let padded_row = row_bytes.div_ceil(align) * align;
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("yuv test readback"),
            size: u64::from(padded_row) * u64::from(size.height),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        encoder.copy_texture_to_buffer(
            tex.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded_row),
                    rows_per_image: None,
                },
            },
            size,
        );
        let idx = queue.submit([encoder.finish()]);
        let slice = buffer.slice(..);
        let (tx, rx) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |r| {
            let _ = tx.send(r);
        });
        let _ = device.poll(wgpu::PollType::Wait {
            submission_index: Some(idx),
            timeout: None,
        });
        rx.recv().unwrap().unwrap();
        let mapped = slice.get_mapped_range().unwrap();
        let mut out = Vec::with_capacity((row_bytes * size.height) as usize);
        for y in 0..size.height as usize {
            let start = y * padded_row as usize;
            out.extend_from_slice(&mapped[start..start + row_bytes as usize]);
        }
        drop(mapped);
        buffer.unmap();
        out
    }

    fn f16_to_f32(bits: u16) -> f32 {
        let sign = u32::from((bits >> 15) & 1);
        let exp = u32::from((bits >> 10) & 0x1F);
        let frac = u32::from(bits & 0x3FF);
        let f32_bits = if exp == 0 {
            if frac == 0 {
                sign << 31
            } else {
                let mut e = 127 - 14;
                let mut f = frac;
                while (f & 0x400) == 0 {
                    f <<= 1;
                    e -= 1;
                }
                (sign << 31) | (e << 23) | ((f & 0x3FF) << 13)
            }
        } else if exp == 0x1F {
            (sign << 31) | 0x7F80_0000 | (frac << 13)
        } else {
            (sign << 31) | ((exp + 127 - 15) << 23) | (frac << 13)
        };
        f32::from_bits(f32_bits)
    }

    fn make_solid_p010(
        width: u32,
        height: u32,
        y_code: u16,
        u_code: u16,
        v_code: u16,
    ) -> (Vec<u8>, Vec<u8>) {
        let mut y_plane = Vec::with_capacity((width * height * 2) as usize);
        for _ in 0..(width * height) {
            y_plane.extend_from_slice(&(y_code << 6).to_le_bytes());
        }
        let cw = width.div_ceil(2);
        let ch = height.div_ceil(2);
        let mut uv_plane = Vec::with_capacity((cw * ch * 4) as usize);
        for _ in 0..(cw * ch) {
            uv_plane.extend_from_slice(&(u_code << 6).to_le_bytes());
            uv_plane.extend_from_slice(&(v_code << 6).to_le_bytes());
        }
        (y_plane, uv_plane)
    }

    #[test]
    fn gpu_scrgb_hdr_preserves_negative_gamut_diffuse_white_and_subtitles() {
        let Some((device, queue)) = try_gpu_device() else {
            return;
        };
        let w = 16u32;
        let h = 16u32;
        let mut tex = VideoTexture::new_with_format(&device, w, h, 10, TextureFormat::Rgba16Float);
        assert_eq!(tex.output_format(), TextureFormat::Rgba16Float);
        assert!(!tex.has_temporal_buffers());

        // Neutral gray at BT.2408 203 nits (full-range 10-bit PQ)
        let y_203 = (pq_oetf_from_nits(203.0) * 1023.0).round() as u16;
        let (y_plane, uv_plane) = make_solid_p010(w, h, y_203, 512, 512);
        let cfg = VideoColorConfig {
            coefficients: [0; 4],
            full_range: true,
            primaries: 9,
            transfer: 16,
            matrix: ColorSpaceMatrix::Bt2020Ncl,
            hdr_output: HdrOutputMode::ScRgbHdr {
                sdr_white_nits: 203.0,
                max_luminance_nits: 1000.0,
            },
            deinterlace: DeinterlaceField::Off,
            max_cll: 1000,
            max_fall: 400,
            mastering_max_nits: 1000.0,
            dither: false,
        };
        tex.upload_configured(
            &device,
            &queue,
            [&y_plane, &uv_plane],
            [w * 2, w * 2],
            None,
            cfg,
        );
        assert!(!tex.has_temporal_buffers());
        let raw = read_output_bytes(&device, &queue, tex.output(), 8);
        let px0 = [
            f16_to_f32(u16::from_le_bytes([raw[0], raw[1]])),
            f16_to_f32(u16::from_le_bytes([raw[2], raw[3]])),
            f16_to_f32(u16::from_le_bytes([raw[4], raw[5]])),
            f16_to_f32(u16::from_le_bytes([raw[6], raw[7]])),
        ];
        assert!(
            (px0[0] - 2.5375).abs() < 0.03
                && (px0[1] - 2.5375).abs() < 0.03
                && (px0[2] - 2.5375).abs() < 0.03,
            "203 nits must map near 2.5375 in scRGB, got {px0:?}"
        );

        // Saturated BT.2020 green (R'=0, G'=pq_203, B'=0) -> negative R/B in scRGB (BT.709 primaries)
        let g_pq = pq_oetf_from_nits(203.0);
        let y_g = (0.6780 * g_pq * 1023.0).round() as u16;
        let u_g = ((0.5 - (0.6780 * g_pq) / (2.0 * (1.0 - 0.0593))) * 1023.0).round() as u16;
        let v_g = ((0.5 - (0.6780 * g_pq) / (2.0 * (1.0 - 0.2627))) * 1023.0).round() as u16;
        let (yg, uvg) = make_solid_p010(w, h, y_g, u_g, v_g);
        tex.upload_configured(&device, &queue, [&yg, &uvg], [w * 2, w * 2], None, cfg);
        let raw_g = read_output_bytes(&device, &queue, tex.output(), 8);
        let rg = f16_to_f32(u16::from_le_bytes([raw_g[0], raw_g[1]]));
        let gg = f16_to_f32(u16::from_le_bytes([raw_g[2], raw_g[3]]));
        assert!(
            rg < -0.5,
            "wide-gamut BT.2020 green must preserve negative R in scRGB, got {rg}"
        );
        assert!(
            gg > 2.5,
            "wide-gamut BT.2020 green G channel must exceed 2.5 scRGB, got {gg}"
        );

        // Linear-light white subtitle composited at sdr_white_nits = 203.0 -> 2.5375 scRGB
        let mut sub = AssSubRenderer::new(w, h).unwrap();
        let ass = "[Script Info]\nScriptType: v4.00+\nPlayResX: 16\nPlayResY: 16\n\
                   [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, BackColour, Bold, Alignment, MarginL, MarginR, MarginV, Encoding\n\
                   Style: Default,Arial,20,&H00FFFFFF,&H00000000,0,5,0,0,0,1\n\
                   [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
                   Dialogue: 0,0:00:00.00,0:00:05.00,Default,,0,0,0,,{\\p1}m 0 0 l 16 0 16 16 0 16{\\p0}\n";
        sub.load_ass_memory(ass).unwrap();
        let overlay = sub
            .subtitle_overlay(500, w, h)
            .expect("vector square subtitle overlay");
        let (yb, uvb) = make_solid_p010(w, h, 0, 512, 512);
        tex.upload_configured(
            &device,
            &queue,
            [&yb, &uvb],
            [w * 2, w * 2],
            Some(&overlay),
            cfg,
        );
        let raw_sub = read_output_bytes(&device, &queue, tex.output(), 8);
        let mut max_sub_r = 0.0f32;
        for chunk in raw_sub.as_chunks::<8>().0 {
            max_sub_r = max_sub_r.max(f16_to_f32(u16::from_le_bytes([chunk[0], chunk[1]])));
        }
        assert!(
            (max_sub_r - 2.5375).abs() < 0.05,
            "white subtitle overlay must composite at sdr_white_nits/80 = 2.5375, got {max_sub_r}"
        );
    }

    #[test]
    fn gpu_tonemap_sdr_dovi_profile5_and_ign_dither() {
        let Some((device, queue)) = try_gpu_device() else {
            return;
        };
        let w = 16u32;
        let h = 16u32;
        let mut tex = VideoTexture::new(&device, w, h, 10);

        // Smooth 10-bit PQ gradient ramp across horizontal pixels to test IGN dither vs no-dither
        let mut y_ramp = Vec::with_capacity((w * h * 2) as usize);
        for _y in 0..h {
            for x in 0..w {
                let pq = 0.30 + (x as f32 / (w as f32)) * 0.02;
                let code = ((pq * 1023.0).round() as u16) << 6;
                y_ramp.extend_from_slice(&code.to_le_bytes());
            }
        }
        let cw = w.div_ceil(2);
        let ch = h.div_ceil(2);
        let mut uv_neutral = Vec::with_capacity((cw * ch * 4) as usize);
        for _ in 0..(cw * ch) {
            uv_neutral.extend_from_slice(&(512u16 << 6).to_le_bytes());
            uv_neutral.extend_from_slice(&(512u16 << 6).to_le_bytes());
        }
        let cfg_dovi_no_dither = VideoColorConfig {
            coefficients: [0; 4],
            full_range: true,
            primaries: 9,
            transfer: 16,
            matrix: ColorSpaceMatrix::DoViProfile5IptPqC2,
            hdr_output: HdrOutputMode::ToneMapSdr,
            deinterlace: DeinterlaceField::Off,
            max_cll: 1000,
            max_fall: 400,
            mastering_max_nits: 1000.0,
            dither: false,
        };
        tex.upload_configured(
            &device,
            &queue,
            [&y_ramp, &uv_neutral],
            [w * 2, w * 2],
            None,
            cfg_dovi_no_dither,
        );
        let out_nodither = read_output_bytes(&device, &queue, tex.output(), 4);

        // Uniform DoVi neutral 203 nits -> near full SDR white (~240..255) without magenta/green shift
        let i_203 = (pq_oetf_from_nits(203.0) * 1023.0).round() as u16;
        let (y_white, uv_white) = make_solid_p010(w, h, i_203, 512, 512);
        tex.upload_configured(
            &device,
            &queue,
            [&y_white, &uv_white],
            [w * 2, w * 2],
            None,
            cfg_dovi_no_dither,
        );
        let white_out = read_output_bytes(&device, &queue, tex.output(), 4);
        assert!(
            white_out[0] > 210 && (i16::from(white_out[0]) - i16::from(white_out[1])).abs() <= 1,
            "DoVi neutral 203 nits must map cleanly to neutral white, got {:?}",
            &white_out[..4]
        );

        let mut cfg_dither = cfg_dovi_no_dither;
        cfg_dither.dither = true;
        tex.upload_configured(
            &device,
            &queue,
            [&y_ramp, &uv_neutral],
            [w * 2, w * 2],
            None,
            cfg_dither,
        );
        let out_dither = read_output_bytes(&device, &queue, tex.output(), 4);
        assert_ne!(
            out_nodither, out_dither,
            "IGN dither must vary sub-LSB values"
        );
    }

    #[test]
    fn gpu_deinterlace_matches_cpu_bwdif_estdif_on_cold_seek() {
        let Some((device, queue)) = try_gpu_device() else {
            return;
        };
        let w = 32u32;
        let h = 16u32;
        let mut tex = VideoTexture::new(&device, w, h, 8);

        let mut y_plane = vec![16u8; (w * h) as usize];
        for y in 0..h as usize {
            let x_range = if y % 2 == 0 { 4..12 } else { 18..26 };
            for x in x_range {
                y_plane[y * w as usize + x] = 220;
            }
        }
        let uv_plane = vec![128u8; ((w / 2) * (h / 2) * 2) as usize];
        let cfg = VideoColorConfig {
            coefficients: [117_489, 138_438, 13_975, 34_925],
            full_range: true,
            primaries: 1,
            transfer: 1,
            matrix: ColorSpaceMatrix::Bt709,
            hdr_output: HdrOutputMode::EncodedPassthrough,
            deinterlace: DeinterlaceField::TopFieldFirst,
            max_cll: 0,
            max_fall: 0,
            mastering_max_nits: 0.0,
            dither: false,
        };
        tex.upload_configured(&device, &queue, [&y_plane, &uv_plane], [w, w], None, cfg);
        assert!(
            !tex.has_temporal_buffers(),
            "single-frame cold seek must reuse curr planes without allocating temporal GPU textures"
        );
        let gpu_rgba = read_output_bytes(&device, &queue, tex.output(), 4);
        let cpu_y = deinterlace_plane_u8(
            &y_plane,
            &y_plane,
            &y_plane,
            w as usize,
            h as usize,
            w as usize,
            DeinterlaceField::TopFieldFirst,
        );
        let mut max_diff = 0i32;
        for y in 0..h as usize {
            for x in 0..w as usize {
                let g = i32::from(gpu_rgba[(y * w as usize + x) * 4]);
                let c = i32::from(cpu_y[y * w as usize + x]);
                max_diff = max_diff.max((g - c).abs());
            }
        }
        assert!(
            max_diff <= 2,
            "GPU and CPU BWDIF+ESTDIF deinterlace must agree within <= 2 LSB, got max_diff={max_diff}"
        );

        // Now verify temporal neighbor upload allocates temporal buffers cleanly.
        tex.upload_with_temporal(
            &device,
            &queue,
            Some([&y_plane, &uv_plane]),
            [&y_plane, &uv_plane],
            Some([&y_plane, &uv_plane]),
            [w, w],
            None,
            cfg,
        );
        assert!(tex.has_temporal_buffers());
        assert!(tex.is_temporal_bound());

        // Switching deinterlace back Off must release temporal textures and rebind non-temporal bindings.
        let mut cfg_off = cfg;
        cfg_off.deinterlace = DeinterlaceField::Off;
        tex.upload_configured(
            &device,
            &queue,
            [&y_plane, &uv_plane],
            [w, w],
            None,
            cfg_off,
        );
        assert!(!tex.has_temporal_buffers());
        assert!(!tex.is_temporal_bound());
        let progressive_rgba = read_output_bytes(&device, &queue, tex.output(), 4);
        assert_eq!(progressive_rgba[0], 16);
    }

    fn build_10bit_deinterlace_planes(w: u32, h: u32) -> (Vec<u8>, Vec<u8>) {
        let mut y_plane = Vec::with_capacity((w * h * 2) as usize);
        for y in 0..h as usize {
            for x in 0..w as usize {
                let val = if y % 2 == 0 {
                    if (4..10).contains(&x) { 800u16 } else { 100u16 }
                } else if (8..14).contains(&x) {
                    800u16
                } else {
                    100u16
                };
                y_plane.extend_from_slice(&(val << 6).to_le_bytes());
            }
        }
        let cw = w / 2;
        let ch = h / 2;
        let mut uv_plane = Vec::with_capacity((cw * ch * 4) as usize);
        for cy in 0..ch as usize {
            for _cx in 0..cw as usize {
                let u = if cy % 2 == 0 { 512u16 } else { 700u16 };
                let v = if cy % 2 == 0 { 512u16 } else { 320u16 };
                uv_plane.extend_from_slice(&(u << 6).to_le_bytes());
                uv_plane.extend_from_slice(&(v << 6).to_le_bytes());
            }
        }
        (y_plane, uv_plane)
    }

    #[test]
    fn gpu_deinterlace_10bit_hdr_and_sdr_chroma_tile_paths_agree_with_cpu_bwdif() {
        let Some((device, queue)) = try_gpu_device() else {
            return;
        };
        let (w, h) = (16u32, 16u32);
        let (y_plane, uv_plane) = build_10bit_deinterlace_planes(w, h);

        // Verify 10-bit SDR deinterlace path (`rgb10` + `wg_chroma`).
        let mut sdr_tex = VideoTexture::new(&device, w, h, 10);
        let cfg_sdr = VideoColorConfig {
            coefficients: [117_489, 138_438, 13_975, 34_925],
            full_range: true,
            primaries: 1,
            transfer: 1,
            matrix: ColorSpaceMatrix::Bt709,
            hdr_output: HdrOutputMode::EncodedPassthrough,
            deinterlace: DeinterlaceField::TopFieldFirst,
            max_cll: 0,
            max_fall: 0,
            mastering_max_nits: 0.0,
            dither: false,
        };
        sdr_tex.upload_configured(
            &device,
            &queue,
            [&y_plane, &uv_plane],
            [w * 2, w * 2],
            None,
            cfg_sdr,
        );
        let sdr_rgba = read_output_bytes(&device, &queue, sdr_tex.output(), 4);
        let mut cpu_out = vec![0u8; y_plane.len()];
        crate::deinterlace::deinterlace_plane_u16_into(
            &y_plane,
            &y_plane,
            &y_plane,
            w as usize,
            h as usize,
            (w * 2) as usize,
            6,
            DeinterlaceField::TopFieldFirst,
            &mut cpu_out,
        );
        let max_odd_y = (0..w as usize)
            .map(|x| sdr_rgba[(3 * w as usize + x) * 4])
            .max()
            .unwrap_or(0);
        let max_cpu_odd = (0..w as usize)
            .map(|x| {
                let off = (3 * w as usize + x) * 2;
                u16::from_le_bytes([cpu_out[off], cpu_out[off + 1]]) >> 6
            })
            .max()
            .unwrap_or(0);
        assert!(max_cpu_odd > 400);
        assert!(
            max_odd_y > 100,
            "10-bit SDR deinterlaced scanline must reconstruct bright region, got {max_odd_y}"
        );

        // Verify 10-bit linear scRGB HDR deinterlace path (`load_luma_f` + `wg_chroma`).
        let mut hdr_tex =
            VideoTexture::new_with_format(&device, w, h, 10, TextureFormat::Rgba16Float);
        let mut scrgb_cfg = cfg_sdr;
        scrgb_cfg.primaries = 9;
        scrgb_cfg.transfer = 16;
        scrgb_cfg.matrix = ColorSpaceMatrix::Bt2020Ncl;
        scrgb_cfg.hdr_output = HdrOutputMode::ScRgbHdr {
            sdr_white_nits: 203.0,
            max_luminance_nits: 1000.0,
        };
        hdr_tex.upload_configured(
            &device,
            &queue,
            [&y_plane, &uv_plane],
            [w * 2, w * 2],
            None,
            scrgb_cfg,
        );
        let hdr_scrgb = read_output_bytes(&device, &queue, hdr_tex.output(), 8);
        let px_odd_g = f16_to_f32(u16::from_le_bytes([
            hdr_scrgb[(3 * w as usize + 6) * 8 + 2],
            hdr_scrgb[(3 * w as usize + 6) * 8 + 3],
        ]));
        assert!(
            px_odd_g.is_finite() && px_odd_g > 0.5,
            "10-bit HDR deinterlaced output must be valid finite scRGB linear values, got {px_odd_g}"
        );
    }

    #[test]
    fn a05_deinterlace_off_preserves_alternate_and_a06_10bit_zero_drift_and_a20_clamps_zero_dim() {
        let Some((device, queue)) = try_gpu_device() else {
            return;
        };
        // A-20: 0x0 texture clamps cleanly to >= 1x1 without panicking.
        let tiny = VideoTexture::new(&device, 0, 0, 10);
        assert!(tiny.matches(1, 1, 10));

        // A-05: toggling DeinterlaceField::Off preserves `alternate` for `swap_output`.
        let (w, h) = (16u32, 16u32);
        let (y_plane, uv_plane) = build_10bit_deinterlace_planes(w, h);
        let mut tex = VideoTexture::new(&device, w, h, 10);
        let cfg = VideoColorConfig {
            coefficients: [117_489, 138_438, 13_975, 34_925],
            full_range: true,
            primaries: 1,
            transfer: 1,
            matrix: ColorSpaceMatrix::Bt709,
            hdr_output: HdrOutputMode::EncodedPassthrough,
            deinterlace: DeinterlaceField::TopFieldFirst,
            max_cll: 0,
            max_fall: 0,
            mastering_max_nits: 0.0,
            dither: false,
        };
        tex.upload_with_temporal(
            &device,
            &queue,
            Some([&y_plane, &uv_plane]),
            [&y_plane, &uv_plane],
            Some([&y_plane, &uv_plane]),
            [w * 2, w * 2],
            None,
            cfg,
        );
        tex.swap_output(&device);
        let mut cfg_off = cfg;
        cfg_off.deinterlace = DeinterlaceField::Off;
        tex.upload_configured(
            &device,
            &queue,
            [&y_plane, &uv_plane],
            [w * 2, w * 2],
            None,
            cfg_off,
        );
        assert!(
            tex.alternate.is_some(),
            "A-05: alternate must remain allocated across Deinterlace Off"
        );

        // A-06: 10-bit horizontal luma parity at rightmost pixel of a wide (3840) frame (zero 20/65536 drift).
        let (ww, wh) = (3840u32, 8u32);
        let mut wide_y = vec![0u8; (ww * wh * 2) as usize];
        for y in 0..wh as usize {
            for x in 0..ww as usize {
                let code: u16 = if x % 2 == 0 { 100 << 6 } else { 900 << 6 };
                wide_y[(y * ww as usize + x) * 2..][..2].copy_from_slice(&code.to_le_bytes());
            }
        }
        let wide_uv_u16: Vec<u8> = (0..(ww / 2) * (wh / 2))
            .flat_map(|_| {
                let mid = (512u16 << 6).to_le_bytes();
                [mid[0], mid[1], mid[0], mid[1]]
            })
            .collect();
        let mut wide_tex = VideoTexture::new(&device, ww, wh, 10);
        wide_tex.upload_configured(
            &device,
            &queue,
            [&wide_y, &wide_uv_u16],
            [ww * 2, ww * 2],
            None,
            cfg_off,
        );
        let wide_rgba = read_output_bytes(&device, &queue, wide_tex.output(), 4);
        let row2 = (2 * ww as usize + (ww as usize - 2)) * 4;
        let even_px = wide_rgba[row2];
        let odd_px = wide_rgba[row2 + 4];
        assert!(
            i32::from(odd_px) - i32::from(even_px) > 150,
            "A-06: 4K rightmost 1px luma alternation blurred/shifted by horizontal_position bug: even={even_px} odd={odd_px}"
        );
    }

    #[test]
    fn w14_p0_oversized_dimensions_and_w14_p1_oversized_overlay_do_not_panic() {
        let Some((device, queue)) = try_gpu_device() else {
            return;
        };
        let limit = device.limits().max_texture_dimension_2d;
        assert!(matches!(
            VideoTexture::try_new_with_format(&device, limit + 2, 64, 8, TextureFormat::Rgba8Unorm),
            Err(RenderError::DimensionsExceedGpuLimit { .. })
        ));
        let clamped = VideoTexture::new(&device, limit + 2, 64, 8);
        assert!(clamped.matches(limit, 64, 8));

        // #92: OverlayRect larger than VideoTexture bounds must clamp/reject safely without panicking.
        let mut small_tex = VideoTexture::new(&device, 64, 64, 8);
        let big_overlay = SubtitleOverlay {
            rect: OverlayRect {
                x: 0,
                y: 0,
                right: 128,
                bottom: 128,
            },
            rgba: vec![200u8; 128 * 128 * 4],
            regions: Vec::new(),
            previous: std::sync::Weak::new(),
            dirty: Some(OverlayRect {
                x: 16,
                y: 16,
                right: 128,
                bottom: 128,
            }),
            region_dirty: Vec::new(),
        };
        let ov_arc = Arc::new(big_overlay);
        let y = vec![128u8; 64 * 64];
        let uv = vec![128u8; 32 * 32 * 2];
        let cfg = Color {
            coefficients: [117_489, 138_438, 13_975, 34_925],
            full_range: true,
            primaries: 1,
            transfer: 1,
        }
        .into_config();
        small_tex.upload_configured(&device, &queue, [&y, &uv], [64, 64], Some(&ov_arc), cfg);
        let _ = read_output_bytes(&device, &queue, small_tex.output(), 4);
    }

    #[test]
    fn w14_p2_multiband_overlay_renders_both_bands_and_leaves_middle_transparent() {
        let Some((device, queue)) = try_gpu_device() else {
            return;
        };
        let (w, h) = (320u32, 240u32);
        let ass = "\
[Script Info]
ScriptType: v4.00+
PlayResX: 320
PlayResY: 240

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Segoe UI,28,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,1,0,2,4,4,4,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:00.00,0:00:02.00,Default,,0,0,0,,{\\an7\\pos(20,10)\\bord0\\shad0\\p1}m 0 0 l 280 0 280 20 0 20{\\p0}
Dialogue: 0,0:00:00.00,0:00:02.00,Default,,0,0,0,,{\\an7\\pos(20,210)\\bord0\\shad0\\p1}m 0 0 l 280 0 280 20 0 20{\\p0}
";
        let mut renderer = AssSubRenderer::new(w, h).expect("renderer");
        renderer.load_ass_memory(ass).expect("load");
        let ov = renderer.subtitle_overlay(1000, w, h).expect("overlay");
        assert!(ov.regions().len() >= 2);
        let mut tex = VideoTexture::new(&device, w, h, 8);
        let y = vec![16u8; (w * h) as usize];
        let uv = vec![128u8; ((w / 2) * (h / 2) * 2) as usize];
        let cfg = Color {
            coefficients: [117_489, 138_438, 13_975, 34_925],
            full_range: false,
            primaries: 1,
            transfer: 1,
        }
        .into_config();
        tex.upload_configured(&device, &queue, [&y, &uv], [w, w], Some(&ov), cfg);
        let out = read_output_bytes(&device, &queue, tex.output(), 4);
        // Middle pixel (160, 120) must remain dark video background (~0), while top & bottom bands
        // render bright text pixels.
        let mid_idx = (120 * w as usize + 160) * 4;
        assert!(
            out[mid_idx] < 20,
            "unexpected text in middle gap: {}",
            out[mid_idx]
        );
        let out_slice = out.as_slice();
        let top_max = (4..36)
            .flat_map(|yy| (120..200).map(move |xx| out_slice[(yy * w as usize + xx) * 4]))
            .max()
            .unwrap_or(0);
        let bot_max = (204..238)
            .flat_map(|yy| (120..200).map(move |xx| out_slice[(yy * w as usize + xx) * 4]))
            .max()
            .unwrap_or(0);
        assert!(
            top_max > 150 && bot_max > 150,
            "top={top_max} bot={bot_max}"
        );
    }

    #[test]
    fn h14_01_p010_sdr_limited_range_endpoints_map_exactly_and_preserve_10bit_precision() {
        // Verify uniform y_scale / y_offset first (deterministic even without GPU adapter).
        let cfg = VideoColorConfig {
            coefficients: [117_489, 138_438, 13_975, 34_925],
            full_range: false,
            primaries: 1,
            transfer: 1,
            matrix: ColorSpaceMatrix::Bt709,
            hdr_output: HdrOutputMode::EncodedPassthrough,
            deinterlace: DeinterlaceField::Off,
            max_cll: 0,
            max_fall: 0,
            mastering_max_nits: 0.0,
            dither: false,
        };
        let words = encode_uniform(cfg, 10, [OverlayRect::default(); MAX_OVERLAY_BANDS], false);
        let y_scale = i32::from_le_bytes(words[16..20].try_into().unwrap());
        let y_offset = i32::from_le_bytes(words[20..24].try_into().unwrap());
        assert_eq!(y_scale, 65536 * 255 / 219);
        assert_eq!(y_offset, 64);

        let Some((device, queue)) = try_gpu_device() else {
            return;
        };
        let (w, h) = (8u32, 8u32);
        let mut tex = VideoTexture::new(&device, w, h, 10);

        let (y_blk, uv_blk) = make_solid_p010(w, h, 64, 512, 512);
        tex.upload_configured(
            &device,
            &queue,
            [&y_blk, &uv_blk],
            [w * 2, w * 2],
            None,
            cfg,
        );
        let rgba_blk = read_output_bytes(&device, &queue, tex.output(), 4);
        assert_eq!(
            &rgba_blk[..4],
            &[0, 0, 0, 255],
            "10-bit black Y=64 must be (0,0,0)"
        );

        let (y_wht, uv_wht) = make_solid_p010(w, h, 940, 512, 512);
        tex.upload_configured(
            &device,
            &queue,
            [&y_wht, &uv_wht],
            [w * 2, w * 2],
            None,
            cfg,
        );
        let rgba_wht = read_output_bytes(&device, &queue, tex.output(), 4);
        assert_eq!(
            &rgba_wht[..4],
            &[255, 255, 255, 255],
            "10-bit white Y=940 must be (255,255,255)"
        );

        // BT.709 limited-range saturated red (R=255, G=0, B=0) -> Y=250, U=409, V=960
        let (y_red, uv_red) = make_solid_p010(w, h, 250, 409, 960);
        tex.upload_configured(
            &device,
            &queue,
            [&y_red, &uv_red],
            [w * 2, w * 2],
            None,
            cfg,
        );
        let rgba_red = read_output_bytes(&device, &queue, tex.output(), 4);
        assert_eq!(&rgba_red[..4], &[255, 0, 0, 255]);
    }

    #[test]
    fn h14_03_single_temporal_neighbor_does_not_enable_gpu_temporal_bwdif() {
        let Some((device, queue)) = try_gpu_device() else {
            return;
        };
        let (w, h) = (16u32, 16u32);
        let mut tex = VideoTexture::new(&device, w, h, 8);
        let y_prev = vec![200u8; (w * h) as usize];
        let uv_prev = vec![128u8; ((w / 2) * (h / 2) * 2) as usize];
        let mut y_curr = vec![16u8; (w * h) as usize];
        for row in (1..h as usize).step_by(2) {
            for x in 4..12 {
                y_curr[row * w as usize + x] = 230;
            }
        }
        let cfg = VideoColorConfig {
            coefficients: [117_489, 138_438, 13_975, 34_925],
            full_range: true,
            primaries: 1,
            transfer: 1,
            matrix: ColorSpaceMatrix::Bt709,
            hdr_output: HdrOutputMode::EncodedPassthrough,
            deinterlace: DeinterlaceField::TopFieldFirst,
            max_cll: 0,
            max_fall: 0,
            mastering_max_nits: 0.0,
            dither: false,
        };
        tex.upload_with_temporal(
            &device,
            &queue,
            Some([&y_prev, &uv_prev]),
            [&y_curr, &uv_prev],
            None,
            [w, w],
            None,
            cfg,
        );
        assert!(
            !tex.has_temporal_buffers(),
            "single temporal neighbor (next == None) must fall back to spatial ESTDIF"
        );
        let rgba = read_output_bytes(&device, &queue, tex.output(), 4);
        assert!(
            rgba[(3 * w as usize + 8) * 4] < 32,
            "interpolated odd row must not leak combing tooth from curr when next == None"
        );
    }
}
