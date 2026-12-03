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
    let check_sequential = args.next().is_some_and(|flag| flag == "--check-sequential");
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
                        if error.is_permanent_hardware_error() {
                            active_hardware = false;
                        }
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
    if hardware && check_sequential {
        verify_sequential(Path::new(&path), &options, &mut video)?;
    }
    Ok(())
}

fn verify_sequential(
    path: &Path,
    options: &BestSourceOptions,
    video: &mut BestSourceProvider,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut strict =
        BestSourceProvider::open_with_progress(path, options, &AtomicBool::new(false), |_, _| {})?;
    let count = video.info().num_frames;
    let mut expected = Vec::new();
    let mut actual = Vec::new();
    let mut checked = 0;
    let tail = count.saturating_sub(6);
    for start in [0, count / 2, count / 4, tail] {
        for frame in start..start.saturating_add(6).min(count) {
            let reference = match strict.decode_d3d11(frame) {
                Ok(reference) => reference,
                Err(err @ media::MediaError::BestSource(_)) if start == tail && frame == tail => {
                    println!("Strict D3D11VA tail seek at frame {frame}: {err}");
                    verify_software_fallback(path, options, &mut strict, frame)?;
                    break;
                }
                Err(err) => return Err(format!("strict D3D11VA frame {frame}: {err}").into()),
            };
            let playback = if frame == start {
                video
                    .decode_d3d11(frame)
                    .map_err(|err| format!("D3D11VA anchor frame {frame}: {err}"))?
            } else {
                video
                    .decode_d3d11_playback(frame)
                    .map_err(|err| format!("D3D11VA playback frame {frame} after {start}: {err}"))?
                    .ok_or("expected indexed hardware playback")?
            };
            assert_eq!(reference.pts_ms, playback.pts_ms, "frame {frame}");
            assert_eq!(reference.depth, playback.depth, "frame {frame}");
            expected.clear();
            actual.clear();
            for (reference, playback) in reference.planes.iter().zip(&playback.planes) {
                reference.copy_packed_to(&mut expected);
                playback.copy_packed_to(&mut actual);
            }
            assert!(
                expected == actual,
                "playback pixels differ at frame {frame}"
            );
            checked += 1;
        }
    }
    println!("{checked} playback frames matched strict seeks after forward and backward jumps");
    Ok(())
}

fn verify_software_fallback(
    path: &Path,
    options: &BestSourceOptions,
    source: &mut BestSourceProvider,
    frame: usize,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut reference =
        BestSourceProvider::open_with_progress(path, options, &AtomicBool::new(false), |_, _| {})?;
    let mut expected = Vec::new();
    let mut actual = Vec::new();
    let pts = source.decode_frame_into(frame, &mut actual)?;
    assert_eq!(pts, reference.decode_frame_into(frame, &mut expected)?);
    assert!(
        expected == actual,
        "software fallback differs at frame {frame}"
    );
    println!("Software fallback matched the indexed frame {frame} at {pts} ms");
    Ok(())
}
