//! CLI generating `docs/perf-report.md` from Criterion JSON + `--bench-ui` stdout.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use perf_report::{
    BenchmarkRow, collect_criterion_estimates, known_reference, parse_bench_ui_output,
    render_markdown_report,
};
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;

struct CliArgs {
    criterion_dir: PathBuf,
    bench_ui_file: Option<PathBuf>,
    output_path: PathBuf,
}

fn parse_cli_args(args: &[String]) -> Result<CliArgs, String> {
    const USAGE: &str =
        "Usage: perf-report [--criterion <dir>] [--bench-ui-log <file>] [--output <file>]";
    let mut criterion_dir = PathBuf::from("target/criterion");
    let mut bench_ui_file = None;
    let mut output_path = PathBuf::from("docs/perf-report.md");

    let mut it = args.iter().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--criterion" => {
                let Some(val) = it.next() else {
                    return Err(format!(
                        "perf-report: missing value for --criterion\n{USAGE}"
                    ));
                };
                criterion_dir = PathBuf::from(val);
            }
            "--bench-ui-log" => {
                let Some(val) = it.next() else {
                    return Err(format!(
                        "perf-report: missing value for --bench-ui-log\n{USAGE}"
                    ));
                };
                bench_ui_file = Some(PathBuf::from(val));
            }
            "--output" => {
                let Some(val) = it.next() else {
                    return Err(format!("perf-report: missing value for --output\n{USAGE}"));
                };
                output_path = PathBuf::from(val);
            }
            _ => {}
        }
    }

    Ok(CliArgs {
        criterion_dir,
        bench_ui_file,
        output_path,
    })
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let CliArgs {
        criterion_dir,
        bench_ui_file,
        output_path,
    } = match parse_cli_args(&args) {
        Ok(parsed) => parsed,
        Err(msg) => {
            eprintln!("{msg}");
            return ExitCode::FAILURE;
        }
    };

    let estimates = match collect_criterion_estimates(&criterion_dir) {
        Ok(m) => m,
        Err(e) => {
            eprintln!(
                "perf-report: failed to read criterion estimates from {}: {e}",
                criterion_dir.display()
            );
            return ExitCode::FAILURE;
        }
    };
    let rows: Vec<BenchmarkRow> = estimates
        .into_iter()
        .map(|(name, measured_us)| {
            let (ceiling_us, aegisub_us) = known_reference(&name);
            BenchmarkRow {
                name,
                measured_us,
                ceiling_us,
                aegisub_us,
            }
        })
        .collect();

    let ui_summary = match bench_ui_file {
        Some(p) => match fs::read_to_string(&p) {
            Ok(raw) => Some(parse_bench_ui_output(&raw)),
            Err(e) => {
                eprintln!(
                    "perf-report: failed to read --bench-ui-log {}: {e}",
                    p.display()
                );
                return ExitCode::FAILURE;
            }
        },
        None => None,
    };

    if rows.is_empty() && ui_summary.is_none() {
        eprintln!(
            "perf-report: warning: no Criterion estimates found under {}",
            criterion_dir.display()
        );
    }

    let md = render_markdown_report(&rows, ui_summary.as_ref());
    if let Some(parent) = output_path.parent()
        && !parent.as_os_str().is_empty()
        && let Err(e) = fs::create_dir_all(parent)
    {
        eprintln!(
            "perf-report: failed to create output directory {}: {e}",
            parent.display()
        );
        return ExitCode::FAILURE;
    }
    if let Err(e) = fs::write(&output_path, md) {
        eprintln!(
            "perf-report: failed to write {}: {e}",
            output_path.display()
        );
        return ExitCode::FAILURE;
    }
    println!("Wrote performance report to {}", output_path.display());
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::parse_cli_args;
    use std::path::PathBuf;

    #[test]
    fn parse_cli_args_rejects_trailing_flag_without_value_and_accepts_valid_flags() {
        let to_vec = |s: &[&str]| s.iter().map(|v| (*v).to_owned()).collect::<Vec<_>>();

        let ok = parse_cli_args(&to_vec(&[
            "perf-report",
            "--criterion",
            "custom/crit",
            "--bench-ui-log",
            "ui.log",
            "--output",
            "out.md",
        ]))
        .expect("valid cli args");
        assert_eq!(ok.criterion_dir, PathBuf::from("custom/crit"));
        assert_eq!(ok.bench_ui_file, Some(PathBuf::from("ui.log")));
        assert_eq!(ok.output_path, PathBuf::from("out.md"));

        for flag in ["--criterion", "--output", "--bench-ui-log"] {
            let err = parse_cli_args(&to_vec(&["perf-report", flag]))
                .err()
                .expect("missing value must return error");
            assert!(err.contains(flag), "expected {flag} in {err}");
            assert!(err.contains("Usage:"), "expected usage in {err}");
        }
    }
}
