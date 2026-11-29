//! Paired deterministic seek probe. Run with "software", then "hardware" for each cache state.

use media::{BestSourceOptions, BestSourceProvider, IndexCache, IndexStore, VideoProvider};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1);
    let path = args
        .next()
        .ok_or("usage: hw_seek VIDEO CACHE_DIR software|hardware")?;
    let cache = args.next().ok_or("missing CACHE_DIR")?;
    if cache == "--editor-cache-key" {
        println!("{}", IndexStore::key_for(Path::new(&path))?);
        return Ok(());
    }
    let mode = args.next().ok_or("missing software|hardware")?;
    if mode != "hardware" && mode != "software" {
        return Err("expected software|hardware".into());
    }
    let hardware = mode == "hardware";
    let mode = if hardware { "hardware" } else { "software" };
    let dir = PathBuf::from(cache);
    std::fs::create_dir_all(&dir)?;
    let options = BestSourceOptions {
        cache: IndexCache::Dir(dir),
        ..BestSourceOptions::default()
    };
    let start = Instant::now();
    let mut video = BestSourceProvider::open_with_progress(
        Path::new(&path),
        &options,
        &AtomicBool::new(false),
        |_, _| {},
    )?;
    println!(
        "index/open {:.3}s, {} frames",
        start.elapsed().as_secs_f64(),
        video.info().num_frames
    );
    let count = video.info().num_frames;
    let mut rgba = Vec::new();
    let mut active_hardware = hardware;
    let mut reported_format = false;
    let mut seed = 372usize;
    let requests: Vec<_> = (0..40)
        .map(|_| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            seed % count
        })
        .collect();
    for pass in 1..=2 {
        let mut times = Vec::with_capacity(requests.len());
        for &frame in &requests {
            let start = Instant::now();
            let read_on_gpu = if active_hardware {
                match video.decode_d3d11(frame) {
                    Ok(display) => {
                        if !reported_format {
                            println!(
                                "D3D11VA {}-bit, matrix {}, full range {}, primaries {}, transfer {}",
                                display.depth,
                                display.matrix,
                                display.full_range,
                                display.primaries,
                                display.transfer,
                            );
                            reported_format = true;
                        }
                        std::hint::black_box(display.planes);
                        true
                    }
                    Err(error) => {
                        println!("frame {frame}: D3D11VA fallback: {error}");
                        active_hardware = false;
                        false
                    }
                }
            } else {
                false
            };
            if !read_on_gpu {
                video.decode_frame_into(frame, &mut rgba)?;
            }
            times.push(start.elapsed());
        }
        times.sort_unstable();
        let ms = |time: Duration| time.as_secs_f64() * 1000.0;
        println!(
            "{mode} pass {pass}: p50 {:.2} ms, p95 {:.2} ms, worst {:.2} ms",
            ms(times[19]),
            ms(times[37]),
            ms(times[39])
        );
    }
    Ok(())
}
