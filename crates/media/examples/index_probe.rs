//! Cold exact-index timing and readback on a local file.
//!
//! `cargo run --release -p media --example index_probe -- VIDEO MODE [VIDEO_THREADS] [PREVIEW_RGBA]`
//! MODE is `serial` (audio then video), `parallel`, `video`, `audio`, or `quick`.
//! With `PREVIEW_RGBA`, `quick` also dumps its midpoint preview as raw RGBA.

use media::{
    AudioProvider, BestSourceAudio, BestSourceOptions, BestSourceProvider, IndexCache, QuickVideo,
    ThreadPriority, VideoProvider, background_decode_threads, process_cpu_time,
    set_current_thread_priority,
};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

fn audio(path: &Path) -> Result<(), media::MediaError> {
    let options = BestSourceOptions {
        threads: 4,
        cache: IndexCache::Disabled,
        ..BestSourceOptions::default()
    };
    let cancel = AtomicBool::new(false);
    let t = Instant::now();
    let mut audio = BestSourceAudio::open_with_progress(path, &options, &cancel, |_, _| {})?;
    let info = audio.audio_info().clone();
    println!("audio index {:.3}s {info:?}", t.elapsed().as_secs_f64());
    let samples = usize::try_from(4096.min(info.num_samples)).expect("at most 4096 samples");
    let mut pcm = Vec::new();
    audio.samples_into(info.num_samples / 2, samples, &mut pcm)?;
    println!("audio readback {} bytes", pcm.len());
    Ok(())
}

fn video(path: &Path, threads: i32) -> Result<(), media::MediaError> {
    let options = BestSourceOptions {
        threads,
        cache: IndexCache::Disabled,
        ..BestSourceOptions::default()
    };
    let cancel = AtomicBool::new(false);
    let t = Instant::now();
    let mut video = BestSourceProvider::open_with_progress(path, &options, &cancel, |_, _| {})?;
    let frames = video.info().num_frames;
    println!(
        "video index {:.3}s {frames} frames",
        t.elapsed().as_secs_f64()
    );
    let mut rgba = Vec::new();
    for n in [0, frames - 1, frames / 2, 1] {
        let t = Instant::now();
        let pts = video.decode_frame_into(n, &mut rgba)?;
        println!("seek {n} -> {pts}ms in {:.3}s", t.elapsed().as_secs_f64());
    }
    Ok(())
}

fn report(t: Instant, cpu: Duration) {
    let wall = t.elapsed().as_secs_f64();
    let cores = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
    let used = process_cpu_time().saturating_sub(cpu).as_secs_f64();
    println!(
        "total {wall:.3}s, process CPU {:.1}% ({used:.3} core-s)",
        used / wall / cores as f64 * 100.0
    );
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1);
    let path = PathBuf::from(args.next().ok_or("expected a video path")?);
    let mode = args.next().ok_or("expected a mode")?;
    let threads = if let Some(arg) = args.next() {
        arg.to_str().ok_or("invalid thread count")?.parse()?
    } else {
        background_decode_threads()
    };
    let _ = set_current_thread_priority(ThreadPriority::BelowNormal);
    let t = Instant::now();
    let cpu = process_cpu_time();
    match mode.to_str() {
        Some("quick") => {
            let mut video = QuickVideo::open(&path, -1, threads)?;
            let mut rgba = Vec::new();
            video.decode_frame_into(0, &mut rgba)?;
            println!("first frame in {:.3}s", t.elapsed().as_secs_f64());
            if let Some(out) = args.next() {
                let midpoint = video.info().num_frames / 2;
                let pts = video.decode_frame_into(midpoint, &mut rgba)?;
                std::fs::write(out, rgba)?;
                println!(
                    "preview {}x{} at {pts}ms",
                    video.info().width,
                    video.info().height
                );
            }
        }
        Some("parallel") => std::thread::scope(|scope| {
            let task = scope.spawn(|| {
                let _ = set_current_thread_priority(ThreadPriority::BelowNormal);
                audio(&path)
            });
            let video = video(&path, threads);
            task.join().expect("audio thread")?;
            video
        })?,
        Some("serial") => {
            audio(&path)?;
            video(&path, threads)?;
        }
        Some("video") => video(&path, threads)?,
        Some("audio") => audio(&path)?,
        _ => return Err("expected serial, parallel, video, audio, or quick".into()),
    }
    report(t, cpu);
    Ok(())
}
