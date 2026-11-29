//! Paired 60-second editor playback probe with the real native workers and wgpu preview.

use app_core::{EditorApp, build_demo_script};
use app_native::{InstantClock, native_editor_with_gpu};
use egui_wgpu::wgpu;
use std::path::PathBuf;
use std::time::{Duration, Instant};

const PERIOD: Duration = Duration::from_micros(16_667);

fn main() -> anyhow::Result<()> {
    if media::dispatch_verify_helper()? {
        return Ok(());
    }
    let mut args = std::env::args_os().skip(1);
    let Some(path) = args.next().map(PathBuf::from) else {
        anyhow::bail!("usage: hw_playback VIDEO software|hardware");
    };
    let mode = args.next().unwrap_or_default();
    anyhow::ensure!(
        mode == "software" || mode == "hardware",
        "expected software|hardware"
    );

    let mut setup = egui_wgpu::WgpuSetupCreateNew::without_display_handle();
    setup.instance_descriptor.backends = wgpu::Backends::DX12;
    setup.power_preference = wgpu::PowerPreference::LowPower;
    let gpu = egui_kittest::wgpu::create_render_state(
        egui_wgpu::WgpuSetup::CreateNew(setup),
        egui_wgpu::RendererOptions::default(),
    );
    println!("wgpu adapter: {:?}", gpu.adapter.get_info());
    let (mut app, problems) = native_editor_with_gpu(
        build_demo_script(20_000),
        (mode == "hardware").then(|| gpu.clone()),
    );
    for problem in problems {
        eprintln!("{problem}");
    }
    let clock = InstantClock::default();
    let preview = Preview::new(gpu);
    app.open_video(&path, &preview.ctx)?;

    let open = Instant::now();
    loop {
        preview.step(&mut app, &clock);
        if app.shell.video_indexing_progress.is_none()
            && !app.video.keyframes().is_empty()
            && app.video.presented_frame().is_some()
            && app
                .audio
                .as_ref()
                .is_some_and(|audio| audio.duration_ms() > 0)
        {
            println!(
                "exact video and audio ready in {:.3}s",
                open.elapsed().as_secs_f64()
            );
            break;
        }
        anyhow::ensure!(
            open.elapsed() < Duration::from_mins(20),
            "timed out: {:?}",
            app.notice
        );
        std::thread::sleep(PERIOD);
    }
    measure_play(&preview, &mut app, &clock)
}

const SCREEN: [u32; 2] = [1400, 860];

struct Preview {
    ctx: egui::Context,
    gpu: egui_wgpu::RenderState,
    target: wgpu::TextureView,
}

impl Preview {
    fn new(gpu: egui_wgpu::RenderState) -> Self {
        let target = gpu
            .device
            .create_texture(&wgpu::TextureDescriptor {
                label: Some("benchmark preview"),
                size: wgpu::Extent3d {
                    width: SCREEN[0],
                    height: SCREEN[1],
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: gpu.target_format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                view_formats: &[],
            })
            .create_view(&wgpu::TextureViewDescriptor::default());
        Self {
            ctx: egui::Context::default(),
            gpu,
            target,
        }
    }

    fn step(&self, app: &mut EditorApp, clock: &InstantClock) {
        let mut output = self.ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(SCREEN[0] as f32, SCREEN[1] as f32),
                )),
                ..egui::RawInput::default()
            },
            |ui| app.show(ui, clock),
        );
        let jobs = self.ctx.tessellate(output.shapes, output.pixels_per_point);
        let screen = egui_wgpu::ScreenDescriptor {
            size_in_pixels: SCREEN,
            pixels_per_point: output.pixels_per_point,
        };
        let gpu = &self.gpu;
        let mut renderer = gpu.renderer.write();
        for (id, deltas) in output.textures_delta.set.drain() {
            for delta in deltas {
                renderer.update_texture(&gpu.device, &gpu.queue, id, &delta);
            }
        }
        let mut encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        let commands =
            renderer.update_buffers(&gpu.device, &gpu.queue, &mut encoder, &jobs, &screen);
        {
            let mut pass = encoder
                .begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("benchmark preview"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &self.target,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    ..wgpu::RenderPassDescriptor::default()
                })
                .forget_lifetime();
            renderer.render(&mut pass, &jobs, &screen);
        }
        gpu.queue
            .submit(commands.into_iter().chain([encoder.finish()]));
        for id in output.textures_delta.free.drain() {
            renderer.free_texture(&id);
        }
    }
}

fn measure_play(
    preview: &Preview,
    app: &mut EditorApp,
    clock: &InstantClock,
) -> anyhow::Result<()> {
    let duration_ms = 60_000;
    let mut seen = vec![false; app.video.frame_count() as usize];
    app.play_range(0, duration_ms, clock);
    let cpu = media::process_cpu_time();
    let start = Instant::now();
    let mut deadline = start;
    let mut samples = Vec::with_capacity(3_700);
    while start.elapsed() < Duration::from_millis(60_000) {
        let frame = Instant::now();
        preview.step(app, clock);
        samples.push(frame.elapsed());
        if let Some(frame) = app
            .video
            .presented_frame()
            .and_then(|i| seen.get_mut(i as usize))
        {
            *frame = true;
        }
        deadline += PERIOD;
        if let Some(delay) = deadline.checked_duration_since(Instant::now()) {
            std::thread::sleep(delay);
        } else {
            deadline = Instant::now();
        }
    }
    let cpu = media::process_cpu_time().saturating_sub(cpu).as_secs_f64();
    let capacity = std::thread::available_parallelism()?.get() as f64;
    samples.sort_unstable();
    let percentile =
        |p: usize| samples[(samples.len() * p).div_ceil(100_usize) - 1].as_secs_f64() * 1000.0;
    let expected = app
        .video
        .timecodes()
        .time_ms_to_frame(duration_ms - 1, keyframes::TimeType::Exact) as usize
        + 1;
    let shown = seen.iter().take(expected).filter(|&&shown| shown).count();
    println!(
        "CPU {:.2}% of logical capacity, {} of {expected} frames unseen, UI p50 {:.3} ms / p99 {:.3} ms",
        cpu * 100.0 / (start.elapsed().as_secs_f64() * capacity),
        expected - shown,
        percentile(50),
        percentile(99),
    );
    println!(
        "GPU preview active: {}, notice: {:?}",
        app.video.frame_texture(0).is_some(),
        app.notice
    );
    if shown < expected {
        let unseen: Vec<_> = seen
            .iter()
            .take(expected)
            .enumerate()
            .filter_map(|(index, &shown)| (!shown).then_some(index))
            .take(32)
            .collect();
        println!("Unseen frame indices (first 32): {unseen:?}");
    }
    Ok(())
}
