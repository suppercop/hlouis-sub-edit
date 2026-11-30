use criterion::{Criterion, criterion_group, criterion_main};
use spectrum::{
    ColorLut, GPU_TILE_BINS, GpuTileKey, RealtimeSpectrumRenderer, SpectrumCache,
    SpectrumColorScheme, SpectrumFreqScale, SpectrumQuality, SpectrumShaderUniforms,
    SpectrumViewportSpec, TiledSpectrumLru, compute_gpu_tile_with, eval_spectrum_pixel_cpu,
};
use std::hint::black_box;
use theme::{Rgba8, ThemeSpec};

#[allow(clippy::too_many_lines, clippy::cast_possible_truncation)]
fn bench_spectrum(c: &mut Criterion) {
    // 24 minutes of 48 kHz mono = 69,120,000 samples (~264 MB f32).
    let samples_24m = vec![0.25f32; 24 * 60 * 48_000];
    let mut g = c.benchmark_group("spectrum_24min");
    g.sample_size(10);
    g.bench_function("spectrum_build_24min_48khz_mono", |b| {
        b.iter(|| {
            let cache = SpectrumCache::build_from_mono(
                black_box(&samples_24m),
                48_000,
                SpectrumQuality::Regular,
                1.0,
            );
            black_box(cache.tile_count());
        });
    });
    g.finish();

    let cache = SpectrumCache::build_from_mono(
        &samples_24m[..48_000 * 60],
        48_000,
        SpectrumQuality::Regular,
        1.0,
    );
    let pal = theme::palette(ThemeSpec::Dark);
    let lut = ColorLut::build(SpectrumColorScheme::IcyBlue, &pal);
    let mut rgba = vec![0u8; 256 * 128 * 4];
    c.bench_function("spectrum_scroll_tile_256x128", |b| {
        let mut col = 0usize;
        b.iter(|| {
            col = (col + 7) % 1_000;
            cache.render_viewport_into(0, col, 256, 128, Some((50, 120)), &lut, &mut rgba);
            black_box(rgba[0]);
        });
    });

    // Hot-path: RealtimeSpectrumRenderer full viewport + incremental 8-col scroll
    let pcm_i16: Vec<i16> = (0..48_000 * 10)
        .map(|i| {
            let t = i as f32 / 48_000.0;
            ((0.4 * (2.0 * std::f32::consts::PI * 440.0 * t).sin()) * 32_767.0) as i16
        })
        .collect();
    let mut rt = RealtimeSpectrumRenderer::new(512);
    let rt_lut = ColorLut::build(SpectrumColorScheme::Perceptual, &pal);
    let spec_full = SpectrumViewportSpec {
        width_px: 1200,
        height_px: 140,
        start_ms: 0,
        end_ms: 4_000,
        sample_rate: 48_000,
        v_zoom: 1.0,
        freq_scale: SpectrumFreqScale::Log,
    };
    let mut pixels_out = vec![Rgba8::rgb(0, 0, 0); spec_full.width_px * spec_full.height_px];
    c.bench_function("realtime_spectrum_full_1200x140_log", |b| {
        b.iter(|| {
            rt.reset_calibration();
            rt.render_columns_range_with(
                spec_full,
                0..spec_full.width_px,
                &rt_lut,
                |s0, count, buf| {
                    buf.clear();
                    let s1 = (s0 + count).min(pcm_i16.len());
                    if s0 < s1 {
                        buf.extend_from_slice(&pcm_i16[s0..s1]);
                    }
                },
                &mut pixels_out,
            );
            black_box(pixels_out[0]);
        });
    });

    c.bench_function("realtime_spectrum_scroll_8cols_140px", |b| {
        b.iter(|| {
            rt.render_columns_range_with(
                spec_full,
                0..8,
                &rt_lut,
                |s0, count, buf| {
                    buf.clear();
                    let s1 = (s0 + count).min(pcm_i16.len());
                    if s0 < s1 {
                        buf.extend_from_slice(&pcm_i16[s0..s1]);
                    }
                },
                &mut pixels_out,
            );
            black_box(pixels_out[0]);
        });
    });

    // Hot-path: compute_gpu_tile_with (256x256 Rg8Unorm tile)
    let mut tile_rt = RealtimeSpectrumRenderer::new(GPU_TILE_BINS * 2);
    let key = GpuTileKey {
        zoom_bucket: 2,
        tile_idx: 1,
    };
    c.bench_function("compute_gpu_tile_256x256", |b| {
        b.iter(|| {
            let tile = compute_gpu_tile_with(&mut tile_rt, key, 1, 48_000, |s0, count, buf| {
                buf.clear();
                let s1 = (s0 + count).min(pcm_i16.len());
                if s0 < s1 {
                    buf.extend_from_slice(&pcm_i16[s0..s1]);
                }
            });
            black_box(tile.rg8[0]);
        });
    });

    // Hot-path: TiledSpectrumLru get / get_with_fallback / insert
    let sample_tile = compute_gpu_tile_with(&mut tile_rt, key, 1, 48_000, |s0, count, buf| {
        buf.clear();
        let s1 = (s0 + count).min(pcm_i16.len());
        if s0 < s1 {
            buf.extend_from_slice(&pcm_i16[s0..s1]);
        }
    });
    let mut lru = TiledSpectrumLru::new(64);
    for i in 0..64u32 {
        let mut t = sample_tile.clone();
        t.key.tile_idx = i;
        lru.insert(t);
    }
    c.bench_function("tiled_spectrum_lru_get_hit", |b| {
        let mut i = 0u32;
        b.iter(|| {
            i = (i + 7) % 64;
            let hit = lru.get(GpuTileKey {
                zoom_bucket: 2,
                tile_idx: i,
            });
            black_box(hit.is_some());
        });
    });
    c.bench_function("tiled_spectrum_lru_insert_evict", |b| {
        let mut i = 64u32;
        b.iter(|| {
            i = i.wrapping_add(1);
            let mut t = sample_tile.clone();
            t.key.tile_idx = i;
            let arc = lru.insert(t);
            black_box(arc.revision);
        });
    });

    // Hot-path: eval_spectrum_pixel_cpu 256x128 fallback viewport
    let uniforms = SpectrumShaderUniforms::from_params(
        0.0,
        1.0,
        1.2,
        -72.0,
        -12.0,
        SpectrumFreqScale::Log,
        48_000,
    );
    c.bench_function("eval_spectrum_pixel_cpu_256x128", |b| {
        b.iter(|| {
            let mut acc = 0u8;
            for y in 0..128usize {
                let uv_y = (y as f32 + 0.5) / 128.0;
                for x in 0..256usize {
                    let uv_x = (x as f32 + 0.5) / 256.0;
                    let px = eval_spectrum_pixel_cpu(&sample_tile, &rt_lut, uv_x, uv_y, &uniforms);
                    acc ^= px.r;
                }
            }
            black_box(acc);
        });
    });
}

criterion_group!(benches, bench_spectrum);
criterion_main!(benches);
