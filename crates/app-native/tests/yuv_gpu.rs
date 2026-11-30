//! Compare GPU readback with the editor's existing swscale preview on lossless test frames.

use egui_wgpu::wgpu;
use media::{BestSourceOptions, BestSourceProvider, IndexCache, PlanarFrame, VideoProvider};
use render::yuv::{Color, VideoTexture};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;

const WIDTH: u32 = 64;
const HEIGHT: u32 = 32;

fn ffmpeg() -> PathBuf {
    if let Some(exe) = std::env::var_os("HLOUIS_FFMPEG") {
        return exe.into();
    }
    std::env::var_os("HLOUIS_NATIVE_DIR")
        .map_or_else(
            || Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.native"),
            PathBuf::from,
        )
        .join("tools/ffmpeg.exe")
}

fn fixture(directory: &Path, depth: u32, full: bool, matrix: &str) -> PathBuf {
    let mut planar = Vec::new();
    for frame in 0_u32..3 {
        let samples = |plane: u32, len| {
            (0..len).map(move |i: u32| {
                let code = (17 * i + 7 * (i / 13) + 31 * plane + 41 * frame) % 256;
                let base = if full {
                    code
                } else {
                    16 + code * (if plane == 0 { 219 } else { 224 }) / 255
                };
                u16::try_from(if depth == 8 { base } else { base * 4 + (i % 4) }).unwrap()
            })
        };
        let pixels = WIDTH * HEIGHT;
        for value in samples(0, pixels)
            .chain(samples(1, pixels / 4))
            .chain(samples(2, pixels / 4))
        {
            if depth == 8 {
                planar.push(u8::try_from(value).unwrap());
            } else {
                planar.extend_from_slice(&value.to_le_bytes());
            }
        }
    }
    let raw = directory.join("fixture.yuv");
    std::fs::write(&raw, planar).unwrap();
    let clip = directory.join("fixture.mkv");
    let output = Command::new(ffmpeg())
        .args([
            "-v",
            "error",
            "-y",
            "-f",
            "rawvideo",
            "-video_size",
            "64x32",
            "-pixel_format",
        ])
        .arg(if depth == 8 { "yuv420p" } else { "yuv420p10le" })
        .arg("-i")
        .arg(raw)
        .args([
            "-c:v",
            "ffv1",
            "-colorspace",
            matrix,
            "-color_range",
            if full { "pc" } else { "tv" },
        ])
        .arg(&clip)
        .output()
        .expect("spawn the pinned ffmpeg");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    clip
}

fn semiplanar(planar: &PlanarFrame, depth: u32) -> [Vec<u8>; 2] {
    let [y, u, v] = &planar.planes;
    if depth == 8 {
        return [
            y.clone(),
            u.iter().zip(v).flat_map(|(&u, &v)| [u, v]).collect(),
        ];
    }
    let samples = |bytes: &[u8]| {
        bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&v| (u16::from_le_bytes(v) << 6).to_le_bytes())
            .collect::<Vec<_>>()
    };
    let y = samples(y).into_iter().flatten().collect();
    let uv = samples(u)
        .into_iter()
        .zip(samples(v))
        .flat_map(|(u, v)| [u, v])
        .flatten()
        .collect();
    [y, uv]
}

fn readback(device: &wgpu::Device, queue: &wgpu::Queue, texture: &VideoTexture) -> Vec<u8> {
    let buf = device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: u64::from(WIDTH * HEIGHT * 4),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
    encoder.copy_texture_to_buffer(
        texture.output().as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &buf,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(WIDTH * 4),
                rows_per_image: None,
            },
        },
        texture.output().size(),
    );
    let submission = queue.submit([encoder.finish()]);
    let slice = buf.slice(..);
    let (tx, rx) = std::sync::mpsc::channel();
    slice.map_async(wgpu::MapMode::Read, move |result| tx.send(result).unwrap());
    device
        .poll(wgpu::PollType::Wait {
            submission_index: Some(submission),
            timeout: None,
        })
        .unwrap();
    rx.recv().unwrap().unwrap();
    slice.get_mapped_range().unwrap().to_vec()
}

#[test]
fn gpu_matches_swscale_planes() {
    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
    descriptor.backends = wgpu::Backends::DX12;
    let instance = wgpu::Instance::new(descriptor);
    let adapter =
        pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default()))
            .expect("a wgpu adapter is required for the conversion test");
    eprintln!("shader test adapter: {:?}", adapter.get_info());
    let (device, queue) =
        pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default())).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let options = BestSourceOptions {
        cache: IndexCache::Disabled,
        threads: 1,
        ..BestSourceOptions::default()
    };
    for depth in [8, 10] {
        let texture = VideoTexture::new(&device, WIDTH, HEIGHT, depth);
        let stride = if depth == 8 { WIDTH } else { 2 * WIDTH };
        for (matrix, coefficients) in [
            ("smpte170m", [104_597, 132_201, 25_675, 53_279]),
            ("bt709", [117_489, 138_438, 13_975, 34_925]),
            ("bt2020nc", [110_013, 140_363, 12_277, 42_626]),
        ] {
            for full_range in [false, true] {
                eprintln!("checking {matrix}, depth {depth}, full range {full_range}");
                let clip = fixture(dir.path(), depth, full_range, matrix);
                let mut software = BestSourceProvider::open_with_progress(
                    &clip,
                    &options,
                    &AtomicBool::new(false),
                    |_, _| {},
                )
                .unwrap();
                let mut expected = Vec::new();
                assert_eq!(software.info().num_frames, 3);
                if depth == 8 && !full_range && matrix == "smpte170m" {
                    let Err(media::MediaError::BestSource(reason)) = software.decode_d3d11(0)
                    else {
                        panic!("FFV1 must report why D3D11VA cannot be used");
                    };
                    assert_ne!(reason, "");
                    // The same indexed source remains usable after the failure.
                }
                let mut planar = PlanarFrame::default();
                for frame in 0..3 {
                    software.decode_planar_into(frame, &mut planar).unwrap();
                    let [y, uv] = semiplanar(&planar, depth);
                    software.decode_frame_into(frame, &mut expected).unwrap();
                    texture.upload(
                        &device,
                        &queue,
                        [&y, &uv],
                        [stride; 2],
                        &[],
                        Color {
                            coefficients,
                            full_range,
                            primaries: 9,
                            transfer: 16,
                        },
                    );
                    let actual = readback(&device, &queue, &texture);
                    let delta = actual
                        .iter()
                        .zip(&expected)
                        .map(|(&a, &b)| a.abs_diff(b))
                        .max()
                        .unwrap();
                    assert!(
                        delta <= 1,
                        "{matrix} full={full_range} depth={depth} frame={frame}: max delta {delta}"
                    );
                }
            }
        }
    }
}
