//! `egui_wgpu` paint callback for GPU-accelerated spectrogram rendering using
//! [`spectrum::SPECTRUM_WGSL`], `Rg8Unorm` dB+speech tiles, and a `256 × 1` `Rgba8Unorm`
//! 1D palette LUT texture.
//!
//! Palette, theme, contrast, `v_zoom`, and frequency-scale (`Linear`/`Log`/`Mel`) changes update
//! only the tiny uniform buffer / 1D LUT texture — **zero FFTs are recomputed**.

use egui::PaintCallback;
use egui_wgpu::{Callback, CallbackResources, CallbackTrait, ScreenDescriptor, wgpu};
use spectrum::{
    ColorLut, GpuSpectrumTile, GpuTileKey, SPECTRUM_WGSL, SpectrumColorScheme,
    SpectrumShaderUniforms,
};
use std::collections::HashMap;
use std::sync::Arc;

/// Maximum number of resident GPU spectrum tile textures before evicting the least-recently-used
/// tile (never wipes the entire cache in one frame).
const MAX_CACHED_GPU_TILES: usize = 128;
const MAX_INTRA_FRAME_GPU_TILES: usize = 160;
const DEFAULT_GPU_TILE_BYTES: usize = spectrum::GPU_TILE_COLS * spectrum::GPU_TILE_BINS * 2;
const MAX_CACHED_GPU_BYTES: usize = MAX_CACHED_GPU_TILES * DEFAULT_GPU_TILE_BYTES;
const MAX_INTRA_FRAME_GPU_BYTES: usize = MAX_INTRA_FRAME_GPU_TILES * DEFAULT_GPU_TILE_BYTES;

/// The panel invalidates the tile LRU on quality changes, so each resident tile
/// costs the same number of bytes, regardless of zoom level.
pub(super) fn frame_tile_limit(tile_bytes: usize) -> usize {
    MAX_INTRA_FRAME_GPU_TILES.min(MAX_INTRA_FRAME_GPU_BYTES / tile_bytes)
}

pub(super) fn draws_fit_frame(draws: &[GpuTileDraw], limit: usize) -> bool {
    if draws.len() <= limit {
        return true;
    }
    // Ordered by time: within each bucket a tile index can only increase.
    // Shared parent slices count once, even when finer slices interrupt them.
    let mut last = [None; 13]; // spectrum zoom buckets 0..=12
    let mut unique = 0;
    for d in draws {
        let key = d.tile.key;
        let Some(slot) = last.get_mut(usize::from(key.zoom_bucket)) else {
            return false;
        };
        if slot.replace(key.tile_idx) != Some(key.tile_idx) {
            unique += 1;
            if unique > limit {
                return false;
            }
        }
    }
    true
}

/// One visible tile slice to be drawn by [`SpectrumGpuCallback`].
#[derive(Clone)]
pub struct GpuTileDraw {
    pub tile: Arc<GpuSpectrumTile>,
    pub uniforms: SpectrumShaderUniforms,
    /// Horizontal pixel fraction `[x0_frac, x1_frac]` inside the callback viewport (`0.0..=1.0`).
    pub x0_frac: f32,
    pub x1_frac: f32,
}

/// Paint callback submitted to `egui::Painter::add` when rendering on an `egui_wgpu` backend.
pub struct SpectrumGpuCallback {
    pub palette_rev: u64,
    pub scheme: SpectrumColorScheme,
    pub lut_rgba: Arc<[u8; 256 * 4]>,
    pub draws: Vec<GpuTileDraw>,
    pub target_format: Option<wgpu::TextureFormat>,
}

impl SpectrumGpuCallback {
    /// Converts a [`ColorLut`] into a tightly packed `256 × 1` `Rgba8Unorm` byte array.
    #[must_use]
    pub fn pack_lut_rgba(lut: &ColorLut) -> Arc<[u8; 256 * 4]> {
        let mut bytes = [0u8; 256 * 4];
        for (i, c) in lut.normal.iter().enumerate() {
            bytes[i * 4] = c.r;
            bytes[i * 4 + 1] = c.g;
            bytes[i * 4 + 2] = c.b;
            bytes[i * 4 + 3] = 255;
        }
        Arc::new(bytes)
    }

    /// Wraps this callback as an [`egui::PaintCallback`] covering `rect`.
    #[must_use]
    pub fn into_paint_callback(self, rect: egui::Rect) -> PaintCallback {
        Callback::new_paint_callback(rect, self)
    }
}

struct CachedGpuTile {
    revision: u64,
    cols: usize,
    bins: usize,
    byte_size: usize,
    last_used_frame: u64,
    last_used_seq: u64,
    _texture: wgpu::Texture,
    view: wgpu::TextureView,
}

struct DrawUniformSlot {
    uniform_buf: wgpu::Buffer,
    bind_group: Option<wgpu::BindGroup>,
    tile_key: GpuTileKey,
    tile_rev: u64,
    tile_cols: usize,
    tile_bins: usize,
    lut_rev: u64,
}

struct PreparedDraw {
    slot_idx: usize,
    tile_key: GpuTileKey,
    x0_frac: f32,
    x1_frac: f32,
}

/// Persistent GPU pipeline, sampler, 1D LUT texture, uploaded tile textures, and per-draw
/// uniform buffer pool stored in `egui_wgpu::CallbackResources`.
struct SpectrumGpuResources {
    target_format: wgpu::TextureFormat,
    pipeline: wgpu::RenderPipeline,
    bind_group_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    lut_texture: wgpu::Texture,
    lut_view: wgpu::TextureView,
    lut_rev: u64,
    lut_key: Option<(u64, SpectrumColorScheme)>,
    frame_counter: u64,
    access_counter: u64,
    tile_textures: HashMap<GpuTileKey, CachedGpuTile>,
    draw_slots: Vec<DrawUniformSlot>,
    prepared: Vec<PreparedDraw>,
}

impl SpectrumGpuResources {
    fn create_bind_group_layout(device: &wgpu::Device) -> wgpu::BindGroupLayout {
        device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("hlouis_spectrum_bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        })
    }

    fn create_tile_bind_group(
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        uniform_buf: &wgpu::Buffer,
        tile_view: &wgpu::TextureView,
        lut_view: &wgpu::TextureView,
        sampler: &wgpu::Sampler,
    ) -> wgpu::BindGroup {
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("hlouis_spectrum_bg"),
            layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: uniform_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(tile_view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(lut_view),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::Sampler(sampler),
                },
            ],
        })
    }

    fn create_pipeline(
        device: &wgpu::Device,
        bind_group_layout: &wgpu::BindGroupLayout,
        target_format: wgpu::TextureFormat,
    ) -> wgpu::RenderPipeline {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("hlouis_spectrum_wgsl"),
            source: wgpu::ShaderSource::Wgsl(SPECTRUM_WGSL.into()),
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("hlouis_spectrum_pl"),
            bind_group_layouts: &[Some(bind_group_layout)],
            immediate_size: 0,
        });
        device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("hlouis_spectrum_pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: target_format,
                    blend: Some(wgpu::BlendState::REPLACE),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        })
    }

    fn new(device: &wgpu::Device, target_format: wgpu::TextureFormat) -> Self {
        let bind_group_layout = Self::create_bind_group_layout(device);
        let pipeline = Self::create_pipeline(device, &bind_group_layout, target_format);
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("hlouis_spectrum_sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let lut_texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("hlouis_spectrum_lut"),
            size: wgpu::Extent3d {
                width: 256,
                height: 1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let lut_view = lut_texture.create_view(&wgpu::TextureViewDescriptor::default());
        Self {
            target_format,
            pipeline,
            bind_group_layout,
            sampler,
            lut_texture,
            lut_view,
            lut_rev: u64::MAX,
            lut_key: None,
            frame_counter: 0,
            access_counter: 0,
            tile_textures: HashMap::with_capacity(MAX_CACHED_GPU_TILES),
            draw_slots: Vec::with_capacity(8),
            prepared: Vec::with_capacity(8),
        }
    }

    fn ensure_target_format(&mut self, device: &wgpu::Device, target_format: wgpu::TextureFormat) {
        if self.target_format != target_format {
            self.target_format = target_format;
            self.pipeline = Self::create_pipeline(device, &self.bind_group_layout, target_format);
        }
    }

    #[inline]
    fn next_access_seq(&mut self) -> u64 {
        self.access_counter = self.access_counter.wrapping_add(1);
        self.access_counter
    }

    fn ensure_tile_uploaded(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        tile: &GpuSpectrumTile,
    ) -> Option<u64> {
        let required_bytes = tile
            .cols
            .checked_mul(tile.bins)
            .and_then(|n| n.checked_mul(2))?;
        if tile.cols == 0 || tile.bins == 0 || tile.rg8.len() < required_bytes {
            return None;
        }
        let current_frame = self.frame_counter;
        let cached = self.tile_textures.get(&tile.key);
        let cached_rev = cached.map(|c| c.revision);
        let dims_match = cached.is_some_and(|c| tile_dims_match((c.cols, c.bins), tile));
        if !tile_needs_upload(cached_rev, tile.revision) && dims_match {
            let seq = self.next_access_seq();
            if let Some(cached) = self.tile_textures.get_mut(&tile.key) {
                cached.last_used_frame = current_frame;
                cached.last_used_seq = seq;
                return Some(cached.revision);
            }
        }

        if !prepare_tile_slot_for_insert_bytes(
            &mut self.tile_textures,
            tile.key,
            required_bytes,
            current_frame,
            |c| (c.last_used_frame, c.last_used_seq),
            |c| c.byte_size,
        ) {
            return None;
        }
        let w = u32::try_from(tile.cols).ok()?;
        let h = u32::try_from(tile.bins).ok()?;
        let tex = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("hlouis_spectrum_tile"),
            size: wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rg8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &tex,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &tile.rg8[..required_bytes],
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(w * 2),
                rows_per_image: Some(h),
            },
            wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
        );
        let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
        let seq = self.next_access_seq();
        self.tile_textures.insert(
            tile.key,
            CachedGpuTile {
                revision: tile.revision,
                cols: tile.cols,
                bins: tile.bins,
                byte_size: required_bytes,
                last_used_frame: current_frame,
                last_used_seq: seq,
                _texture: tex,
                view,
            },
        );
        Some(tile.revision)
    }

    /// Binds and updates the per-draw uniform buffer slot `slot_idx` so draws sharing a fallback
    /// `GpuTileKey` never overwrite each other's uniforms within the same frame.
    #[allow(clippy::too_many_arguments)]
    fn prepare_draw_slot(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        slot_idx: usize,
        tile_key: GpuTileKey,
        tile_rev: u64,
        tile_cols: usize,
        tile_bins: usize,
        uniform_bytes: &[u8; 48],
    ) -> bool {
        while self.draw_slots.len() <= slot_idx {
            let uniform_buf = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("hlouis_spectrum_uniforms"),
                size: uniform_bytes.len() as u64,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            self.draw_slots.push(DrawUniformSlot {
                uniform_buf,
                bind_group: None,
                tile_key,
                tile_rev: u64::MAX,
                tile_cols: 0,
                tile_bins: 0,
                lut_rev: u64::MAX,
            });
        }
        let lut_rev = self.lut_rev;
        let slot = &mut self.draw_slots[slot_idx];
        let bound = slot
            .bind_group
            .as_ref()
            .map(|_| (slot.tile_key, slot.tile_rev, slot.lut_rev));
        let dims_changed = slot.tile_cols != tile_cols || slot.tile_bins != tile_bins;
        if dims_changed || draw_slot_needs_rebind(bound, tile_key, tile_rev, lut_rev) {
            let Some(cached) = self.tile_textures.get(&tile_key) else {
                return false;
            };
            slot.bind_group = Some(Self::create_tile_bind_group(
                device,
                &self.bind_group_layout,
                &slot.uniform_buf,
                &cached.view,
                &self.lut_view,
                &self.sampler,
            ));
            slot.tile_key = tile_key;
            slot.tile_rev = tile_rev;
            slot.tile_cols = tile_cols;
            slot.tile_bins = tile_bins;
            slot.lut_rev = lut_rev;
        }
        queue.write_buffer(&slot.uniform_buf, 0, uniform_bytes);
        true
    }
}

#[inline]
pub(crate) fn draw_slot_needs_rebind(
    bound: Option<(GpuTileKey, u64, u64)>,
    tile_key: GpuTileKey,
    tile_rev: u64,
    lut_rev: u64,
) -> bool {
    bound != Some((tile_key, tile_rev, lut_rev))
}

#[inline]
fn prepare_tile_slot_for_insert_bytes<V>(
    map: &mut HashMap<GpuTileKey, V>,
    key: GpuTileKey,
    new_bytes: usize,
    current_frame: u64,
    stamp: impl Fn(&V) -> (u64, u64),
    tile_bytes: impl Fn(&V) -> usize,
) -> bool {
    let already_present = map.contains_key(&key);
    let old_bytes = map.get(&key).map_or(0, &tile_bytes);
    let mut total_bytes: usize = map.values().map(&tile_bytes).sum();
    let mut projected_bytes = total_bytes
        .saturating_sub(old_bytes)
        .saturating_add(new_bytes);
    while (!already_present && map.len() >= MAX_CACHED_GPU_TILES)
        || projected_bytes > MAX_CACHED_GPU_BYTES
    {
        let Some(oldest_stale) = map
            .iter()
            .filter(|(k, v)| **k != key && stamp(v).0 != current_frame)
            .min_by_key(|(_, v)| stamp(v))
            .map(|(k, _)| *k)
        else {
            break;
        };
        if let Some(removed) = map.remove(&oldest_stale) {
            total_bytes = total_bytes.saturating_sub(tile_bytes(&removed));
            projected_bytes = total_bytes
                .saturating_sub(old_bytes)
                .saturating_add(new_bytes);
        }
    }
    let count_ok = already_present || map.len() < MAX_INTRA_FRAME_GPU_TILES;
    let bytes_ok = projected_bytes <= MAX_INTRA_FRAME_GPU_BYTES || map.is_empty();
    count_ok && bytes_ok
}

#[cfg(test)]
#[inline]
fn prepare_tile_slot_for_insert<V>(
    map: &mut HashMap<GpuTileKey, V>,
    key: GpuTileKey,
    current_frame: u64,
    stamp: impl Fn(&V) -> (u64, u64),
) -> bool {
    prepare_tile_slot_for_insert_bytes(
        map,
        key,
        DEFAULT_GPU_TILE_BYTES,
        current_frame,
        stamp,
        |_| DEFAULT_GPU_TILE_BYTES,
    )
}

#[inline]
fn trim_tile_map_lru_bytes<V>(
    map: &mut HashMap<GpuTileKey, V>,
    current_frame: u64,
    stamp: impl Fn(&V) -> (u64, u64),
    tile_bytes: impl Fn(&V) -> usize,
) {
    let mut total_bytes: usize = map.values().map(&tile_bytes).sum();
    while map.len() > MAX_CACHED_GPU_TILES || total_bytes > MAX_CACHED_GPU_BYTES {
        let Some(oldest_stale) = map
            .iter()
            .filter(|(_, v)| stamp(v).0 != current_frame)
            .min_by_key(|(_, v)| stamp(v))
            .map(|(k, _)| *k)
        else {
            break;
        };
        if let Some(removed) = map.remove(&oldest_stale) {
            total_bytes = total_bytes.saturating_sub(tile_bytes(&removed));
        }
    }
}

#[cfg(test)]
#[inline]
fn trim_tile_map_lru<V>(
    map: &mut HashMap<GpuTileKey, V>,
    current_frame: u64,
    stamp: impl Fn(&V) -> (u64, u64),
) {
    trim_tile_map_lru_bytes(map, current_frame, stamp, |_| DEFAULT_GPU_TILE_BYTES);
}

#[inline]
pub(crate) fn tile_needs_upload(cached_revision: Option<u64>, new_revision: u64) -> bool {
    cached_revision != Some(new_revision)
}

#[inline]
pub(crate) fn tile_dims_match(cached_dims: (usize, usize), tile: &GpuSpectrumTile) -> bool {
    cached_dims == (tile.cols, tile.bins)
}

#[inline]
pub(crate) fn lut_needs_upload(
    cached: Option<(u64, SpectrumColorScheme)>,
    palette_rev: u64,
    scheme: SpectrumColorScheme,
) -> bool {
    cached != Some((palette_rev, scheme))
}

pub(crate) fn resolve_target_format(
    resources: &CallbackResources,
    explicit: Option<wgpu::TextureFormat>,
) -> wgpu::TextureFormat {
    explicit
        .or_else(|| resources.get::<wgpu::TextureFormat>().copied())
        .or_else(|| {
            resources
                .get::<egui_wgpu::RenderState>()
                .map(|rs| rs.target_format)
        })
        .unwrap_or(wgpu::TextureFormat::Bgra8Unorm)
}

impl CallbackTrait for SpectrumGpuCallback {
    fn prepare(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        _screen_descriptor: &ScreenDescriptor,
        _egui_encoder: &mut wgpu::CommandEncoder,
        resources: &mut CallbackResources,
    ) -> Vec<wgpu::CommandBuffer> {
        let target_format = resolve_target_format(resources, self.target_format);
        if resources.get::<SpectrumGpuResources>().is_none() {
            resources.insert(SpectrumGpuResources::new(device, target_format));
        }
        let Some(res) = resources.get_mut::<SpectrumGpuResources>() else {
            return Vec::new();
        };
        res.ensure_target_format(device, target_format);
        res.frame_counter = res.frame_counter.wrapping_add(1);
        if lut_needs_upload(res.lut_key, self.palette_rev, self.scheme) {
            res.lut_key = Some((self.palette_rev, self.scheme));
            res.lut_rev = self.palette_rev;
            queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &res.lut_texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                &self.lut_rgba[..],
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(256 * 4),
                    rows_per_image: Some(1),
                },
                wgpu::Extent3d {
                    width: 256,
                    height: 1,
                    depth_or_array_layers: 1,
                },
            );
        }

        res.prepared.clear();
        for d in &self.draws {
            if !d.x0_frac.is_finite() || !d.x1_frac.is_finite() {
                continue;
            }
            let Some(tile_rev) = res.ensure_tile_uploaded(device, queue, &d.tile) else {
                continue;
            };
            let slot_idx = res.prepared.len();
            let uniform_bytes = d.uniforms.to_le_bytes();
            if !res.prepare_draw_slot(
                device,
                queue,
                slot_idx,
                d.tile.key,
                tile_rev,
                d.tile.cols,
                d.tile.bins,
                &uniform_bytes,
            ) {
                continue;
            }
            res.prepared.push(PreparedDraw {
                slot_idx,
                tile_key: d.tile.key,
                x0_frac: d.x0_frac,
                x1_frac: d.x1_frac,
            });
        }
        trim_tile_map_lru_bytes(
            &mut res.tile_textures,
            res.frame_counter,
            |c| (c.last_used_frame, c.last_used_seq),
            |c| c.byte_size,
        );
        Vec::new()
    }

    fn paint(
        &self,
        info: egui::PaintCallbackInfo,
        render_pass: &mut wgpu::RenderPass<'static>,
        resources: &CallbackResources,
    ) {
        let Some(res) = resources.get::<SpectrumGpuResources>() else {
            return;
        };
        let vp = info.viewport_in_pixels();
        if vp.width_px <= 0 || vp.height_px <= 0 {
            return;
        }
        let target_w = info.screen_size_px[0] as f32;
        let target_h = info.screen_size_px[1] as f32;
        let vp_left = (vp.left_px as f32).clamp(0.0, target_w);
        let vp_top = (vp.top_px as f32).clamp(0.0, target_h);
        let vp_right = ((vp.left_px + vp.width_px) as f32).clamp(vp_left, target_w);
        let vp_bottom = ((vp.top_px + vp.height_px) as f32).clamp(vp_top, target_h);
        let vp_w = vp_right - vp_left;
        let vp_h = vp_bottom - vp_top;
        if vp_w < 1.0 || vp_h < 1.0 {
            return;
        }
        render_pass.set_pipeline(&res.pipeline);
        for d in &res.prepared {
            if !d.x0_frac.is_finite() || !d.x1_frac.is_finite() {
                continue;
            }
            if !res.tile_textures.contains_key(&d.tile_key) {
                continue;
            }
            let Some(slot) = res.draw_slots.get(d.slot_idx) else {
                continue;
            };
            let Some(ref bg) = slot.bind_group else {
                continue;
            };
            // Round shared tile edges to exact physical pixels so adjacent tiles never leave
            // a 1px seam flicker while scrolling horizontally.
            let raw_x0 =
                (vp.left_px as f32 + d.x0_frac.clamp(0.0, 1.0) * vp.width_px as f32).round();
            let raw_x1 =
                (vp.left_px as f32 + d.x1_frac.clamp(0.0, 1.0) * vp.width_px as f32).round();
            let x0 = raw_x0.clamp(vp_left, vp_right);
            let x1 = raw_x1.clamp(x0, vp_right);
            let w = (x1 - x0).min(vp_right - x0);
            if !w.is_finite() || w < 1.0 {
                continue;
            }
            render_pass.set_viewport(x0, vp_top, w, vp_h, 0.0, 1.0);
            render_pass.set_bind_group(0, bg, &[]);
            render_pass.draw(0..6, 0..1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use spectrum::{GpuTileKey, TiledSpectrumLru};

    #[test]
    fn cross_lru_same_key_distinct_revisions_force_reupload_and_resolve_target_format() {
        let mut first_lru = TiledSpectrumLru::new(8);
        let mut second_lru = TiledSpectrumLru::new(8);
        let key = GpuTileKey {
            zoom_bucket: 2,
            tile_idx: 0,
        };
        let first_tile = first_lru.insert(GpuSpectrumTile {
            key,
            revision: 0,
            cols: 4,
            bins: 4,
            rg8: vec![1; 32],
        });
        let second_tile = second_lru.insert(GpuSpectrumTile {
            key,
            revision: 0,
            cols: 4,
            bins: 4,
            rg8: vec![2; 32],
        });

        assert!(tile_needs_upload(None, first_tile.revision));
        assert!(!tile_needs_upload(
            Some(first_tile.revision),
            first_tile.revision
        ));
        assert!(
            tile_needs_upload(Some(first_tile.revision), second_tile.revision),
            "second file tile with same GpuTileKey must trigger GPU texture re-upload"
        );

        let mut resources = CallbackResources::default();
        assert_eq!(
            resolve_target_format(&resources, None),
            wgpu::TextureFormat::Bgra8Unorm
        );
        resources.insert(wgpu::TextureFormat::Rgba8UnormSrgb);
        assert_eq!(
            resolve_target_format(&resources, None),
            wgpu::TextureFormat::Rgba8UnormSrgb
        );
        assert_eq!(
            resolve_target_format(&resources, Some(wgpu::TextureFormat::Rgba16Float)),
            wgpu::TextureFormat::Rgba16Float
        );

        assert!(draw_slot_needs_rebind(None, key, 1, 1));
        assert!(!draw_slot_needs_rebind(Some((key, 1, 1)), key, 1, 1));
        assert!(draw_slot_needs_rebind(Some((key, 1, 1)), key, 2, 1));
        assert!(draw_slot_needs_rebind(Some((key, 1, 1)), key, 1, 2));

        let tile_high = GpuSpectrumTile {
            key,
            revision: first_tile.revision,
            cols: 4,
            bins: 16,
            rg8: vec![3; 128],
        };
        assert!(tile_dims_match((4, 4), &first_tile));
        assert!(
            !tile_dims_match((4, 4), &tile_high),
            "Opus #12: GPU tile bin/col dimension change must invalidate texture even at identical revision"
        );
    }

    #[test]
    fn b30_lut_upload_key_tracks_spectrum_color_scheme_at_identical_palette_rev() {
        assert!(lut_needs_upload(None, 7, SpectrumColorScheme::IcyBlue));
        assert!(!lut_needs_upload(
            Some((7, SpectrumColorScheme::IcyBlue)),
            7,
            SpectrumColorScheme::IcyBlue
        ));
        for next in [
            SpectrumColorScheme::Green,
            SpectrumColorScheme::ThemePalette,
            SpectrumColorScheme::Perceptual,
        ] {
            assert!(
                lut_needs_upload(Some((7, SpectrumColorScheme::IcyBlue)), 7, next),
                "switching scheme to {next:?} at identical palette_rev=7 must trigger 1D LUT upload"
            );
        }
        assert!(lut_needs_upload(
            Some((7, SpectrumColorScheme::Perceptual)),
            8,
            SpectrumColorScheme::Perceptual
        ));
    }

    #[test]
    fn h09_04_intra_frame_gpu_tile_growth_is_bounded_and_trims_to_128_across_frames() {
        let mut cache: HashMap<GpuTileKey, (u64, u64)> = HashMap::new();
        let mut seq = 0u64;
        // Flood 200 distinct tiles within a single transitional frame (frame 1).
        for i in 0..200u32 {
            let k = GpuTileKey {
                zoom_bucket: 0,
                tile_idx: i,
            };
            if prepare_tile_slot_for_insert(&mut cache, k, 1, |&v| v) {
                seq += 1;
                cache.insert(k, (1, seq));
            }
        }
        assert_eq!(
            cache.len(),
            MAX_INTRA_FRAME_GPU_TILES,
            "single-frame growth must halt cleanly at MAX_INTRA_FRAME_GPU_TILES without evicting active frame draws"
        );
        for i in 0..u32::try_from(MAX_INTRA_FRAME_GPU_TILES).unwrap_or(0) {
            assert!(cache.contains_key(&GpuTileKey {
                zoom_bucket: 0,
                tile_idx: i,
            }));
        }

        // Next frame (frame 2) touches 8 visible tiles and introduces 4 new ones, then trims LRU.
        for i in 0..8u32 {
            seq += 1;
            cache.insert(
                GpuTileKey {
                    zoom_bucket: 0,
                    tile_idx: i,
                },
                (2, seq),
            );
        }
        for i in 500..504u32 {
            let k = GpuTileKey {
                zoom_bucket: 0,
                tile_idx: i,
            };
            assert!(prepare_tile_slot_for_insert(&mut cache, k, 2, |&v| v));
            seq += 1;
            cache.insert(k, (2, seq));
        }
        trim_tile_map_lru(&mut cache, 2, |&v| v);
        assert_eq!(
            cache.len(),
            MAX_CACHED_GPU_TILES,
            "cross-frame LRU trim must bring cache back down to <= 128 tiles"
        );
        for i in 0..8u32 {
            assert!(cache.contains_key(&GpuTileKey {
                zoom_bucket: 0,
                tile_idx: i,
            }));
        }
        for i in 500..504u32 {
            assert!(cache.contains_key(&GpuTileKey {
                zoom_bucket: 0,
                tile_idx: i,
            }));
        }
    }

    #[test]
    fn t19_gpu_tile_cache_byte_budget_caps_insane_tiles_and_keeps_better_128() {
        let insane_tile_bytes = spectrum::GPU_TILE_COLS * 1024 * 2; // 512 KiB (4x Better)
        let mut cache: HashMap<GpuTileKey, (u64, u64, usize)> = HashMap::new();
        let mut seq = 0u64;
        // Flood 80 Insane tiles in frame 1: intra-frame cap must halt at 40 tiles (20 MiB).
        for i in 0..80u32 {
            let k = GpuTileKey {
                zoom_bucket: 0,
                tile_idx: i,
            };
            if prepare_tile_slot_for_insert_bytes(
                &mut cache,
                k,
                insane_tile_bytes,
                1,
                |v| (v.0, v.1),
                |v| v.2,
            ) {
                seq += 1;
                cache.insert(k, (1, seq, insane_tile_bytes));
            }
        }
        assert_eq!(
            cache.len(),
            40,
            "T19: Insane intra-frame GPU tile growth must cap at 40 tiles (20 MiB VRAM)"
        );
        let total_intra: usize = cache.values().map(|v| v.2).sum();
        assert!(total_intra <= MAX_INTRA_FRAME_GPU_BYTES);

        // Next frame trims stale Insane tiles down to steady-state 32 tiles (16 MiB VRAM).
        for i in 0..4u32 {
            seq += 1;
            cache.insert(
                GpuTileKey {
                    zoom_bucket: 0,
                    tile_idx: i,
                },
                (2, seq, insane_tile_bytes),
            );
        }
        trim_tile_map_lru_bytes(&mut cache, 2, |v| (v.0, v.1), |v| v.2);
        assert_eq!(
            cache.len(),
            32,
            "T19: Insane cross-frame GPU tile trim must cap at 32 tiles (16 MiB VRAM)"
        );
        let total_steady: usize = cache.values().map(|v| v.2).sum();
        assert!(total_steady <= MAX_CACHED_GPU_BYTES);
        for i in 0..4u32 {
            assert!(cache.contains_key(&GpuTileKey {
                zoom_bucket: 0,
                tile_idx: i
            }));
        }
    }
}
