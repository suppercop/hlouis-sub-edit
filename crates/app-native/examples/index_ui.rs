//! Headless egui frame timing with the real native video and audio workers.
//! Set LOCALAPPDATA to a fresh directory for a cold persistent-index run.
//! Pass `--warm` for a cached reopen, or `--play` to exercise the audio device after indexing.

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
    let mut args = std::env::args_os().skip(1);
    let path = PathBuf::from(
        args.next()
            .ok_or_else(|| anyhow::anyhow!("usage: index_ui VIDEO [--warm] [--play]"))?,
    );
    let flags: Vec<_> = args.collect();
    let warm = flags.iter().any(|f| f == "--warm");
    let play = flags.iter().any(|f| f == "--play");
    let _ = media::set_current_process_high_qos();
    let _ = media::set_current_thread_eco_qos(false);
    let (app, problems) = native_editor(build_demo_script(20_000));
    for p in problems {
        eprintln!("{p}");
    }
    let editor = Rc::new(RefCell::new(app));
    let ui_app = Rc::clone(&editor);
    let clock = Rc::new(InstantClock::default());
    let ui_clock = Rc::clone(&clock);
    let mut harness = Harness::builder()
        .with_size(egui::vec2(1400.0, 860.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| ui_app.borrow_mut().show(ui, ui_clock.as_ref()));
    let start = Instant::now();
    let cpu = media::process_cpu_time();
    editor
        .borrow_mut()
        .open_any(&path, &harness.ctx)
        .map_err(anyhow::Error::msg)?;
    let mut samples = Vec::new();
    let mut first_frame = None;
    let mut saw_indexing = false;
    let period = Duration::from_micros(16_667);
    let mut next_frame = Instant::now();
    loop {
        let frame = Instant::now();
        harness.step();
        let frame_time = frame.elapsed();
        let app = editor.borrow();
        if first_frame.is_none() && app.video.frame_rgba(0).is_some() {
            first_frame = Some(start.elapsed());
        }
        if warm && first_frame.is_some() {
            anyhow::ensure!(
                !app.video.keyframes().is_empty(),
                "expected a cached exact video"
            );
            println!("cached first frame {first_frame:?}");
            drop(app);
            if play {
                exercise_audio(&mut harness, &editor, &clock)?;
            }
            return Ok(());
        }
        if app.shell.video_indexing_progress.is_some() {
            saw_indexing = true;
            samples.push(frame_time);
        } else if saw_indexing {
            break;
        }
        anyhow::ensure!(
            start.elapsed() < Duration::from_secs(360),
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
        "index wall {wall:.3}s, CPU {:.1}%, first frame {:?}, {} UI samples, p50 {:.3}ms, p99 {:.3}ms",
        cpu / wall / cores as f64 * 100.0,
        first_frame,
        samples.len(),
        percentile(&samples, 50),
        percentile(&samples, 99),
    );
    println!("editor notice: {:?}", editor.borrow().notice);
    if play {
        exercise_audio(&mut harness, &editor, &clock)?;
    }
    Ok(())
}

fn exercise_audio(
    harness: &mut Harness<'_>,
    app: &RefCell<EditorApp>,
    clock: &InstantClock,
) -> anyhow::Result<()> {
    let start = Instant::now();
    loop {
        harness.step();
        let channels = app
            .borrow()
            .audio
            .as_ref()
            .and_then(|audio| (audio.duration_ms() > 0).then(|| audio.channels()));
        if let Some(channels) = channels {
            println!("audio source ready with {channels} channels");
            break;
        }
        anyhow::ensure!(
            start.elapsed() < Duration::from_secs(15),
            "audio did not load"
        );
        std::thread::sleep(Duration::from_millis(16));
    }
    app.borrow_mut().play_range(0, 5_000, clock);
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(2) {
        harness.step();
        std::thread::sleep(Duration::from_millis(16));
    }
    let app = app.borrow();
    let position = app.audio.as_ref().and_then(|audio| audio.position_ms());
    anyhow::ensure!(
        position.is_some_and(|ms| ms > 0),
        "audio device did not advance, notice: {:?}",
        app.notice
    );
    println!("WASAPI playback position {position:?}ms");
    Ok(())
}
