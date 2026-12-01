//! `frame-check <video> <ass | file.mkv> [--max N] [--track N]`: prints every event whose
//! libass visibility disagrees with our frame timing.
//! Exit code 0 = clean, 1 = mismatches, 2 = could not run.

use std::path::PathBuf;
use std::process::ExitCode;

fn usage() {
    eprintln!("usage: frame-check <video> <script.ass | file.mkv> [--max N] [--track N]");
}

fn main() -> ExitCode {
    let mut max = 50usize;
    let mut track: Option<u64> = None;
    let mut positional: Vec<String> = Vec::new();
    let mut args = std::env::args().skip(1);

    while let Some(arg) = args.next() {
        if arg == "--help" || arg == "-h" {
            usage();
            return ExitCode::SUCCESS;
        }
        if arg == "--frame-check" {
            continue;
        }
        if let Some(val) = arg.strip_prefix("--max=") {
            match val.parse() {
                Ok(v) => max = v,
                Err(_) => {
                    eprintln!("error: --max needs a number");
                    return ExitCode::from(2);
                }
            }
            continue;
        }
        if arg == "--max" {
            let Some(v) = args.next().and_then(|s| s.parse().ok()) else {
                eprintln!("error: --max needs a number");
                return ExitCode::from(2);
            };
            max = v;
            continue;
        }
        if let Some(val) = arg.strip_prefix("--track=") {
            match val.parse() {
                Ok(v) => track = Some(v),
                Err(_) => {
                    eprintln!("error: --track needs a track number");
                    return ExitCode::from(2);
                }
            }
            continue;
        }
        if arg == "--track" {
            let Some(v) = args.next().and_then(|s| s.parse().ok()) else {
                eprintln!("error: --track needs a track number");
                return ExitCode::from(2);
            };
            track = Some(v);
            continue;
        }
        if arg.starts_with('-') {
            eprintln!("error: unknown option '{arg}'");
            usage();
            return ExitCode::from(2);
        }
        positional.push(arg);
    }

    let [video, ass] = positional.as_slice() else {
        usage();
        return ExitCode::from(2);
    };
    let ass_path = PathBuf::from(ass);
    let is_mkv = ass_path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("mkv") || e.eq_ignore_ascii_case("mks"));
    if !is_mkv && track.is_some() {
        eprintln!("error: --track is only valid with .mkv / .mks inputs");
        return ExitCode::from(2);
    }
    let outcome = if is_mkv {
        frame_check::check_embedded_track(&PathBuf::from(video), &ass_path, track)
    } else {
        frame_check::check_files(&PathBuf::from(video), &ass_path)
    };
    match outcome {
        Ok(report) => {
            print!("{}", report.summary(max));
            if report.is_clean() {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(1)
            }
        }
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::from(2)
        }
    }
}
