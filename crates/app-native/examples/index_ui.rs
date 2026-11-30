//! Headless egui frame timing with the real native video and audio workers.
//! Set LOCALAPPDATA to a fresh directory for a cold persistent-index run.
//! Pass --warm for a cached reopen, --preview to measure startup and cancel the index,
//! or --play to exercise audio during indexing.

use app_core::{EditorApp, build_demo_script};
use app_native::{InstantClock, native_editor};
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
            "usage: index_ui VIDEO [--warm] [--preview] [--packet-preview] [--play] [--baseline]"
        )
    })?);
    let flags: Vec<_> = args.collect();
    let _ = media::set_current_process_high_qos();
    let _ = media::set_current_thread_eco_qos(false);
    let (mut app, problems) = native_editor(build_demo_script(20_000));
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
    let play = flags.iter().any(|f| f == "--play");
    let mut startup = Startup::default();
    let mut samples = Vec::new();
    let mut saw_indexing = false;
    let period = Duration::from_micros(16_667);
    let mut next_frame = Instant::now();
    loop {
        let frame = Instant::now();
        harness.step();
        let frame_time = frame.elapsed();

        let mut app = editor.borrow_mut();
        startup.poll(&mut app, clock, start, play);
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
        if warm && startup_ready {
            anyhow::ensure!(
                !saw_indexing && startup.first_packet_map.is_some(),
                "expected the verified cache on reopen"
            );
            return Ok(());
        }
        if startup_ready && (preview || (packet_preview && startup.first_packet_map.is_some())) {
            return Ok(());
        }
        if saw_indexing && app.shell.video_indexing_progress.is_none() && startup_ready {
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
    anyhow::ensure!(
        !editor.borrow().video.keyframes().is_empty(),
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
        first_frame = startup.first_frame,
    );
    println!("editor notice: {:?}", editor.borrow().notice);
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
