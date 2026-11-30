//! Headless egui frame timing with the real native video and audio workers.
//! Set LOCALAPPDATA to a fresh directory for a cold persistent-index run.
//! Pass --warm for a cached reopen, --preview to measure startup and cancel the index,
//! --activity-preview to time playback with typing, or --scrub-preview for distant PCM reads.
//! Add --continue-verification to record verification completion after the playback window.
//! --observe-playback measures the same window without typing in a spectator process.

use app_core::{EditorApp, build_demo_script};
use app_native::{InstantClock, native_editor_with_gpu};
use egui_kittest::Harness;
use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

fn percentile(samples: &[Duration], p: usize) -> f64 {
    let index = (samples.len() * p).div_ceil(100) - 1;
    samples[index].as_secs_f64() * 1_000.0
}

fn main() -> anyhow::Result<()> {
    if media::dispatch_verify_helper()? {
        return Ok(());
    }
    let mut args = std::env::args_os().skip(1);
    let path = PathBuf::from(args.next().ok_or_else(|| {
        anyhow::anyhow!(
            "usage: index_ui VIDEO [--warm] [--preview] [--packet-preview] [--play] [--activity-preview] [--scrub-preview] [--scrub-point=PERCENT] [--baseline] [--gpu]"
        )
    })?);
    let flags: Vec<_> = args.collect();
    let _ = media::set_current_process_high_qos();
    let _ = media::set_current_thread_eco_qos(false);
    let gpu = flags.iter().any(|flag| flag == "--gpu").then(|| {
        let mut setup = egui_wgpu::WgpuSetupCreateNew::without_display_handle();
        setup.instance_descriptor.backends = egui_wgpu::wgpu::Backends::DX12;
        setup.power_preference = egui_wgpu::wgpu::PowerPreference::LowPower;
        let gpu = egui_kittest::wgpu::create_render_state(
            egui_wgpu::WgpuSetup::CreateNew(setup),
            egui_wgpu::RendererOptions::default(),
        );
        println!("wgpu adapter: {:?}", gpu.adapter.get_info());
        gpu
    });
    let (mut app, problems) = native_editor_with_gpu(build_demo_script(20_000), gpu);
    if flags.iter().any(|f| f == "--baseline") {
        app.factory = Some(Box::new(LegacyFactory::default()));
    }
    for p in problems {
        eprintln!("{p}");
    }
    let editor = Rc::new(RefCell::new(app));
    let ui_app = Rc::clone(&editor);
    let clock = Rc::new(InstantClock::default());
    let ui_clock = Rc::clone(&clock);
    let harness = Harness::builder()
        .with_size(egui::vec2(1400.0, 860.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| ui_app.borrow_mut().show(ui, ui_clock.as_ref()));
    let start = Instant::now();
    let cpu = media::process_cpu_time();
    editor
        .borrow_mut()
        .open_any(&path, &harness.ctx)
        .map_err(anyhow::Error::msg)?;
    run_probe(harness, &editor, &clock, start, cpu, &flags)
}

fn run_probe(
    mut harness: Harness<'_>,
    editor: &RefCell<EditorApp>,
    clock: &InstantClock,
    start: Instant,
    cpu: Duration,
    flags: &[std::ffi::OsString],
) -> anyhow::Result<()> {
    let warm = flags.iter().any(|f| f == "--warm");
    let preview = flags.iter().any(|f| f == "--preview");
    let packet_preview = flags.iter().any(|f| f == "--packet-preview");
    let activity = flags.iter().any(|f| f == "--activity-preview");
    let observe = flags.iter().any(|f| f == "--observe-playback");
    let continue_verification = flags.iter().any(|f| f == "--continue-verification");
    let scrub = flags.iter().any(|f| f == "--scrub-preview");
    let play = activity || observe || flags.iter().any(|f| f == "--play");
    let mut playback = PlaybackProbe::default();
    let mut startup = Startup::default();
    let mut samples = Vec::new();
    let mut saw_indexing = false;
    let period = Duration::from_micros(16_667);
    let mut next_frame = Instant::now();
    loop {
        let active = (activity || observe)
            && startup.playback_started
            && editor
                .borrow()
                .shell
                .playback
                .as_ref()
                .is_some_and(playback::PlaybackController::is_playing);
        if active && activity {
            playback.type_input(&mut harness);
        }
        let frame = Instant::now();
        {
            let _trace = perf_metrics::frame_trace::span(if active {
                "frame.active"
            } else {
                "frame.other"
            });
            harness.step();
        }
        let frame_time = frame.elapsed();

        let mut app = editor.borrow_mut();
        let started = startup.playback_started;
        startup.poll(&mut app, clock, start, play);
        if activity && !started && startup.playback_started {
            app.shell.editbox.request_focus = true;
        }
        if active {
            playback.record(
                frame_time,
                warm || observe
                    || continue_verification
                    || app.shell.video_indexing_progress.is_some(),
            );
        } else if playback.finish(&app, activity)? && !continue_verification {
            return Ok(());
        }
        if let Some(progress) = &app.shell.video_indexing_progress {
            if !saw_indexing {
                println!("initial index state {progress}");
            }
            saw_indexing = true;
            samples.push(frame_time);
        }
        anyhow::ensure!(app.notice.is_none(), "media open failed: {:?}", app.notice);
        let startup_ready = startup.first_frame.is_some()
            && startup.first_audio.is_some()
            && (!play || startup.audio_position.is_some());
        if scrub && startup_ready {
            return scrub_probe(&mut app, flags);
        }
        if warm && startup_ready {
            anyhow::ensure!(
                !saw_indexing && startup.first_packet_map.is_some(),
                "expected the verified cache on reopen"
            );
            if !(activity || observe) {
                return Ok(());
            }
        }
        if startup_ready && (preview || (packet_preview && startup.first_packet_map.is_some())) {
            return Ok(());
        }
        if (!(activity || observe) || (continue_verification && playback.reported))
            && saw_indexing
            && app.shell.video_indexing_progress.is_none()
            && startup_ready
        {
            break;
        }
        anyhow::ensure!(
            start.elapsed() < Duration::from_mins(45),
            "index run timed out"
        );
        drop(app);
        next_frame += period;
        if let Some(delay) = next_frame.checked_duration_since(Instant::now()) {
            std::thread::sleep(delay);
        } else {
            next_frame = Instant::now();
        }
    }
    print_index_result(&editor.borrow(), start, cpu, startup.first_frame, samples)
}

#[derive(Default)]
struct PlaybackProbe {
    samples: Vec<Duration>,
    typed: usize,
    start: Option<(Instant, Duration)>,
    reported: bool,
}

impl PlaybackProbe {
    fn type_input(&mut self, harness: &mut Harness<'_>) {
        if self.typed < 90 {
            harness
                .input_mut()
                .events
                .push(egui::Event::Text("a".to_owned()));
            self.typed += 1;
        }
    }

    fn record(&mut self, frame_time: Duration, eligible: bool) {
        self.start
            .get_or_insert_with(|| (Instant::now(), media::process_cpu_time()));
        if eligible {
            self.samples.push(frame_time);
        }
    }

    fn finish(&mut self, app: &EditorApp, typing: bool) -> anyhow::Result<bool> {
        let Some((window, cpu_start)) = self.start.take() else {
            return Ok(false);
        };
        anyhow::ensure!(!self.samples.is_empty(), "missing playback samples");
        if typing {
            anyhow::ensure!(
                self.typed > 0 && app.shell.editbox.text_buf.contains("aaa"),
                "expected subtitle typing during playback"
            );
        }
        let label = if typing {
            "playing + typing"
        } else {
            "spectator playback"
        };
        print_percentiles(label, &mut self.samples);
        let peak = media::process_memory_bytes().map(|(_, peak)| peak / (1024 * 1024));
        let cpu = media::process_cpu_time().saturating_sub(cpu_start);
        let cores = std::thread::available_parallelism()?.get();
        println!(
            "playback CPU {:.2}%, private commit peak {peak:?} MiB",
            cpu.as_secs_f64() / window.elapsed().as_secs_f64() / cores as f64 * 100.0
        );
        if let Some(path) = std::env::var_os("HLOUIS_FRAME_TRACE") {
            perf_metrics::frame_trace::write(std::io::BufWriter::new(std::fs::File::create(
                path,
            )?))?;
        }
        self.reported = true;
        Ok(true)
    }
}

fn print_percentiles(label: &str, samples: &mut [Duration]) {
    samples.sort_unstable();
    println!(
        "{label}: {} UI samples, p50 {:.3}ms, p99 {:.3}ms, max {:.3}ms, >16ms {}, >33ms {}",
        samples.len(),
        percentile(samples, 50),
        percentile(samples, 99),
        percentile(samples, 100),
        samples.len() - samples.partition_point(|t| *t <= Duration::from_millis(16)),
        samples.len() - samples.partition_point(|t| *t <= Duration::from_millis(33)),
    );
}

fn print_index_result(
    editor: &EditorApp,
    start: Instant,
    cpu: Duration,
    first_frame: Option<Duration>,
    mut samples: Vec<Duration>,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        !editor.video.keyframes().is_empty(),
        "index progress ended without an exact video"
    );
    samples.sort_unstable();
    let wall = start.elapsed().as_secs_f64();
    let cores = std::thread::available_parallelism()?.get();
    let cpu = media::process_cpu_time().saturating_sub(cpu).as_secs_f64();
    println!(
        "index wall {wall:.3}s, CPU {:.1}%, first frame {first_frame:?}, {} UI samples, p50 {:.3}ms, p99 {:.3}ms",
        cpu / wall / cores as f64 * 100.0,
        samples.len(),
        percentile(&samples, 50),
        percentile(&samples, 99),
    );
    println!("editor notice: {:?}", editor.notice);
    Ok(())
}

fn scrub_probe(app: &mut EditorApp, flags: &[std::ffi::OsString]) -> anyhow::Result<()> {
    let point = flags
        .iter()
        .find_map(|flag| flag.to_str()?.strip_prefix("--scrub-point="))
        .map(str::parse::<u64>)
        .transpose()?;
    anyhow::ensure!(
        point.is_none_or(|percent| (1..100).contains(&percent)),
        "scrub point must be in 1..100"
    );
    let points = point.as_slice();
    let points = if points.is_empty() {
        &[87, 77, 64]
    } else {
        points
    };
    let audio = app
        .audio
        .as_mut()
        .ok_or_else(|| anyhow::anyhow!("audio is missing"))?;
    let total = audio.duration_ms().cast_unsigned() * u64::from(audio.sample_rate()) / 1_000;
    let mut pcm = Vec::new();
    let mut events = Vec::new();
    for &percent in points {
        let sample = usize::try_from(total * percent / 100)?;
        let start = Instant::now();
        audio.read_mono_i16(sample, 4_096, &mut pcm);
        let already_nonzero = pcm.iter().any(|&value| value != 0);
        while !pcm.iter().any(|&value| value != 0) && start.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(1));
            events.clear();
            audio.poll(&mut events);
            if let Some(app_core::media::MediaEvent::Error(error)) = events
                .iter()
                .find(|event| matches!(event, app_core::media::MediaEvent::Error(_)))
            {
                anyhow::bail!("{error}");
            }
            audio.read_mono_i16(sample, 4_096, &mut pcm);
        }
        anyhow::ensure!(
            pcm.iter().any(|&value| value != 0),
            "no nonzero PCM at {percent}%"
        );
        println!(
            "scrub {percent}%: {:.2} ms (nonzero on first read: {already_nonzero})",
            start.elapsed().as_secs_f64() * 1_000.0
        );
    }
    Ok(())
}

#[derive(Default)]
struct Startup {
    first_frame: Option<Duration>,
    first_audio: Option<Duration>,
    first_packet_map: Option<Duration>,
    playback_started: bool,
    audio_position: Option<i64>,
    pcm: Vec<i16>,
}

impl Startup {
    fn poll(&mut self, app: &mut EditorApp, clock: &InstantClock, start: Instant, play: bool) {
        if self.first_frame.is_none() && app.video.presented_frame().is_some() {
            let elapsed = start.elapsed();
            self.first_frame = Some(elapsed);
            println!("first video {elapsed:?}");
        }
        if let Some(audio) = app.audio.as_ref() {
            if self.first_audio.is_none() && audio.duration_ms() > 0 {
                audio.read_mono_i16(0, 16_384, &mut self.pcm);
                if self.pcm.iter().any(|&sample| sample != 0) {
                    let elapsed = start.elapsed();
                    self.first_audio = Some(elapsed);
                    println!("first audio PCM {elapsed:?}");
                }
            }
            if play
                && self.audio_position.is_none()
                && let Some(pos) = audio.position_ms().filter(|&ms| ms > 0)
            {
                self.audio_position = Some(pos);
                println!(
                    "first advancing WASAPI clock {:?} (position {pos} ms)",
                    start.elapsed()
                );
            }
        }
        if play
            && !self.playback_started
            && self.first_audio.is_some()
            && self.first_frame.is_some()
        {
            app.play_range(0, 5_000, clock);
            self.playback_started = true;
        }
        if self.first_packet_map.is_none() && !app.video.keyframes().is_empty() {
            let elapsed = start.elapsed();
            self.first_packet_map = Some(elapsed);
            println!("first indexed video timing {elapsed:?}");
        }
    }
}

#[derive(Default)]
struct LegacyFactory(Option<std::sync::Arc<app_native::AudioGate>>);

impl app_core::media::MediaFactory for LegacyFactory {
    fn open_video(
        &mut self,
        path: &std::path::Path,
        ctx: &egui::Context,
        ass: String,
    ) -> Result<Box<dyn app_core::media::VideoProvider>, String> {
        let gate = std::sync::Arc::new(app_native::AudioGate::default());
        let video = app_native::NativeVideo::open(path, ctx, ass, std::sync::Arc::clone(&gate))?;
        self.0 = Some(gate);
        Ok(Box::new(video))
    }

    fn open_audio(
        &mut self,
        path: &std::path::Path,
        ctx: &egui::Context,
    ) -> Result<Box<dyn app_core::media::AudioProvider>, String> {
        Ok(Box::new(app_native::NativeAudio::open(
            path,
            ctx,
            self.0.clone(),
        )?))
    }
}
