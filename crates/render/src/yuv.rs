//! GPU conversion of D3D11VA readbacks. RGB remains transfer-encoded for egui and libass.

use crate::{OverlayRect, SubtitleOverlay};
use std::sync::Arc;
use wgpu::{
    BindGroup, ComputePipeline, Device, Extent3d, Queue, Texture, TextureFormat, TextureUsages,
};

/// Per-frame source color metadata, in `FFmpeg`'s enum and swscale coefficient domains.
#[derive(Clone, Copy)]
pub struct Color {
    pub coefficients: [i32; 4],
    pub full_range: bool,
    pub primaries: i32,
    pub transfer: i32,
}

impl Color {
    fn uniform(self, depth: u32, overlay: OverlayRect) -> [u8; 64] {
        let mut bytes = [0; 64];
        let [rv, bu, gu, gv] = self.coefficients;
        let coeff = [rv, bu, -gu, -gv].map(|value| {
            if self.full_range {
                #[allow(clippy::cast_possible_truncation)]
                {
                    (i64::from(value) * 224 / 255) as i32
                }
            } else {
                value
            }
        });
        let scale = if self.full_range {
            65536
        } else {
            65536 * 255 / 219
        };
        let (coeff, scale, offset) = if depth == 10 {
            let coeff = coeff.map(|c| {
                i32::try_from((i64::from(c) * 65536 + 32768) / i64::from(scale)).unwrap_or(0)
            });
            let offset = if self.full_range {
                0
            } else {
                326 * scale - 400 * 65536
            };
            (coeff, scale, offset)
        } else {
            (
                coeff.map(|c| (c + 4) >> 3),
                (scale + 4) >> 3,
                if self.full_range { 0 } else { 16 },
            )
        };
        let words = coeff
            .into_iter()
            .chain([scale, offset])
            .map(i32::to_le_bytes)
            .chain(
                [
                    depth,
                    u32::from_ne_bytes(self.primaries.to_ne_bytes()),
                    u32::from_ne_bytes(self.transfer.to_ne_bytes()),
                    0,
                    0,
                    0,
                    overlay.x,
                    overlay.y,
                    overlay.right,
                    overlay.bottom,
                ]
                .map(u32::to_le_bytes),
            );
        for (chunk, word) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(words) {
            *chunk = word;
        }
        bytes
    }
}

/// Reusable NV12/P010 input textures, subtitle texture and RGBA output for one frame size.
pub struct VideoTexture {
    size: Extent3d,
    depth: u32,
    planes: [Texture; 2],
    subtitles: Texture,
    overlay: Option<Arc<SubtitleOverlay>>,
    uniforms: wgpu::Buffer,
    pipeline: ComputePipeline,
    output: VideoOutput,
    alternate: Option<VideoOutput>,
}

struct VideoOutput {
    texture: Texture,
    bindings: BindGroup,
}

impl VideoTexture {
    #[must_use]
    pub fn new(device: &Device, width: u32, height: u32, depth: u32) -> Self {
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
            size: 64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("video YCbCr conversion"),
            source: wgpu::ShaderSource::Wgsl(include_str!("yuv.wgsl").into()),
        });
        let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("video YCbCr conversion"),
            layout: None,
            module: &shader,
            entry_point: Some("convert"),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            cache: None,
        });
        let output = Self::create_output(device, size, &planes, &subtitles, &uniforms, &pipeline);
        Self {
            size,
            depth,
            planes,
            subtitles,
            overlay: None,
            output,
            uniforms,
            pipeline,
            alternate: None,
        }
    }

    fn create_output(
        device: &Device,
        size: Extent3d,
        planes: &[Texture; 2],
        subtitles: &Texture,
        uniforms: &wgpu::Buffer,
        pipeline: &ComputePipeline,
    ) -> VideoOutput {
        let texture = texture(
            device,
            "converted video",
            size,
            TextureFormat::Rgba8Unorm,
            TextureUsages::STORAGE_BINDING
                | TextureUsages::TEXTURE_BINDING
                | TextureUsages::COPY_SRC,
        );
        let views = [&planes[0], &planes[1], subtitles, &texture]
            .map(|texture| texture.create_view(&wgpu::TextureViewDescriptor::default()));
        let bindings = device.create_bind_group(&wgpu::BindGroupDescriptor {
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
            ],
        });
        VideoOutput { texture, bindings }
    }

    /// Switches to the other RGBA output so a worker can upload while the previous
    /// frame is visible. Both outputs share the input textures and compute pipeline.
    pub fn swap_output(&mut self, device: &Device) {
        let other = self.alternate.get_or_insert_with(|| {
            Self::create_output(
                device,
                self.size,
                &self.planes,
                &self.subtitles,
                &self.uniforms,
                &self.pipeline,
            )
        });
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
        upload(queue, &self.planes[0], planes[0], strides[0]);
        upload(queue, &self.planes[1], planes[1], strides[1]);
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
        let rect = overlay.map_or_else(OverlayRect::default, |overlay| overlay.rect());
        queue.write_buffer(&self.uniforms, 0, &color.uniform(self.depth, rect));
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor::default());
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &self.output.bindings, &[]);
            pass.dispatch_workgroups(self.size.width.div_ceil(8), self.size.height.div_ceil(8), 1);
        }
        queue.submit([encoder.finish()]);
    }

    fn upload_overlay(&self, queue: &Queue, overlay: &SubtitleOverlay) {
        let rect = overlay.rect();
        // The shader masks pixels outside the new bounds. Old glyphs there need no clear/upload.
        let dirty = overlay.dirty_since(self.overlay.as_ref());
        let Some(dirty) = dirty else { return };
        let stride = rect.width() * 4;
        let offset =
            u64::from(dirty.y - rect.y) * u64::from(stride) + u64::from(dirty.x - rect.x) * 4;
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
                offset,
                bytes_per_row: Some(stride),
                rows_per_image: None,
            },
            extent(dirty.width(), dirty.height()),
        );
    }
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
    queue.write_texture(
        texture.as_image_copy(),
        bytes,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(stride),
            rows_per_image: None,
        },
        texture.size(),
    );
}
