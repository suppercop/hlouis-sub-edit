use crate::verify_scheduler::{
    VerifyActivity, VerifyMode, VerifyScheduler, recommended_verify_threads,
};
use crate::{BestSourceOptions, BestSourceProvider, IndexCache, MediaError, VideoProvider};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

const ARG: &str = "--internal-verify-video";
const POLL: Duration = Duration::from_millis(25);
const ACTIVE_FOR: Duration = Duration::from_millis(250);
static NEXT_TEMP: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static EXECUTABLE: OnceLock<PathBuf> = OnceLock::new();

/// Dispatch the editor's private indexing mode before initializing the GUI.
/// Normal startup registers this executable for isolated verification.
pub fn dispatch_verify_helper() -> Result<bool, MediaError> {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(std::ffi::OsStr::new(ARG)) {
        let executable = std::env::current_exe().map_err(helper_error)?;
        let _ = EXECUTABLE.set(executable);
        return Ok(false);
    }
    let path = PathBuf::from(
        args.next()
            .ok_or_else(|| helper_error("missing video path"))?,
    );
    let cache = PathBuf::from(
        args.next()
            .ok_or_else(|| helper_error("missing cache path"))?,
    );
    let track = args
        .next()
        .and_then(|s| s.to_str().and_then(|s| s.parse().ok()))
        .ok_or_else(|| helper_error("invalid video track"))?;
    let threads = args
        .next()
        .and_then(|s| s.to_str().and_then(|s| s.parse().ok()))
        .ok_or_else(|| helper_error("invalid decoder thread count"))?;
    let send_prefix = args.next().as_deref() == Some(std::ffi::OsStr::new("prefix"));
    let result = verify(&path, &cache, track, threads, send_prefix);
    if let Err(err) = &result {
        // The editor is a Windows-subsystem executable. Send its diagnostic over the pipe.
        writeln!(std::io::stdout().lock(), "error {err}").map_err(helper_error)?;
    }
    result.map(|()| true)
}

fn verify(
    path: &Path,
    cache: &Path,
    track: i32,
    configured_threads: i32,
    send_prefix: bool,
) -> Result<(), MediaError> {
    crate::ffi::win::enter_process_background().map_err(helper_error)?;
    let control = Arc::new(Mutex::new(HelperMode::default()));
    let cancel = Arc::new(AtomicBool::new(false));
    spawn_mode_listener(&control, &cancel)?;
    let (width, height, codec) = crate::ffi::bestsource::verify_video_meta(path, track)?;
    let logical = thread::available_parallelism().map_or(4, std::num::NonZeroUsize::get);
    let policy_threads = recommended_verify_threads(width, height, codec, logical);
    let threads = if configured_threads > 0 {
        configured_threads.min(policy_threads)
    } else {
        policy_threads
    };
    if u64::from(width) * u64::from(height) > 1_920 * 1_080
        && logical <= usize::BITS as usize
        && threads > ACTIVE_CPU_LIMIT.cast_signed()
    {
        let mut control = control
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mask = crate::ffi::win::process_affinity().map_err(helper_error)?;
        if mask.count_ones() > ACTIVE_CPU_LIMIT {
            control.affinity = Some(mask);
            control.apply_affinity(control.mode)?;
        }
    }
    let partial = send_prefix.then(crate::PartialIndex::new).transpose()?;
    let opts = BestSourceOptions {
        track,
        threads,
        cache: IndexCache::File(cache.to_path_buf()),
    };
    let mut last_report = Instant::now();
    let mut output = std::io::stdout().lock();
    let mut io_error = None;
    let mut sent = 0;
    let mut batch = Vec::with_capacity(512);
    let mut line = String::new();
    let mut publish = |output: &mut std::io::StdoutLock<'_>| -> std::io::Result<()> {
        if let Some(partial) = &partial {
            loop {
                partial.read_batch(sent, &mut batch);
                if batch.is_empty() {
                    break;
                }
                crate::partial_protocol::encode_frame_batch(sent, &batch, &mut line);
                writeln!(output, "{line}")?;
                sent += batch.len();
            }
        }
        Ok(())
    };
    let verified = BestSourceProvider::open_with_partial_and_progress(
        path,
        &opts,
        partial.as_ref(),
        &cancel,
        |cur, total| {
            pace_decoder(&control, &cancel);
            if last_report.elapsed() >= Duration::from_millis(200) && cur != i64::MAX {
                last_report = Instant::now();
                if let Err(e) = publish(&mut output)
                    .and_then(|()| writeln!(output, "progress {cur} {total}"))
                    .and_then(|()| output.flush())
                {
                    io_error = Some(e);
                    cancel.store(true, Ordering::Relaxed);
                }
            }
        },
    );
    if let Some(err) = control
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .error
        .take()
    {
        return Err(err);
    }
    if let Some(err) = io_error {
        return Err(helper_error(err));
    }
    let verified = verified?;
    if verified.info().num_frames == 0 {
        return Err(MediaError::InvalidMetadata);
    }
    publish(&mut output).map_err(helper_error)?;
    writeln!(output, "track {}", verified.track())
        .and_then(|()| output.flush())
        .map_err(helper_error)
}

#[derive(Default)]
struct HelperMode {
    mode: VerifyMode,
    activity: Option<Instant>,
    error: Option<MediaError>,
    affinity: Option<usize>,
}

const ACTIVE_CPU_LIMIT: u32 = 2;

fn active_cpu_mask(original: usize) -> usize {
    let mut mask = original;
    while mask.count_ones() > ACTIVE_CPU_LIMIT {
        mask &= mask - 1;
    }
    mask
}

#[cfg(test)]
#[test]
fn active_affinity_preserves_the_original_cpu_subset() {
    assert_eq!(active_cpu_mask(0b1010), 0b1010);
    assert_eq!(active_cpu_mask(0b1010_1101), 0b1010_0000);
    assert_eq!(active_cpu_mask(0xffff), 0xc000);
}

impl HelperMode {
    fn apply_affinity(&self, mode: VerifyMode) -> Result<(), MediaError> {
        if let Some(original) = self.affinity {
            let mask = if mode == VerifyMode::Idle {
                original
            } else {
                active_cpu_mask(original)
            };
            crate::ffi::win::set_process_affinity(mask).map_err(helper_error)?;
        }
        Ok(())
    }
}

fn pace_decoder(control: &Mutex<HelperMode>, cancel: &AtomicBool) {
    while !cancel.load(Ordering::Relaxed) {
        let (mode, activity) = {
            let control = control
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (control.mode, control.activity)
        };
        if mode == VerifyMode::Paused {
            thread::sleep(POLL);
            continue;
        }
        if mode == VerifyMode::Active && activity.is_some_and(|time| time.elapsed() < ACTIVE_FOR) {
            thread::sleep(Duration::from_millis(4));
        }
        break;
    }
}

fn spawn_mode_listener(
    control: &Arc<Mutex<HelperMode>>,
    cancel: &Arc<AtomicBool>,
) -> Result<(), MediaError> {
    let pipe_control = Arc::clone(control);
    let pipe_cancel = Arc::clone(cancel);
    thread::Builder::new()
        .name("verify-activity".into())
        .spawn(move || {
            let mut input = std::io::stdin().lock();
            let mut bytes = [0; 64];
            loop {
                let result = match input.read(&mut bytes) {
                    Ok(0) => break,
                    Ok(n) => apply_mode_bytes(
                        &mut pipe_control
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner),
                        &bytes[..n],
                    ),
                    Err(err) => Err(helper_error(err)),
                };
                if let Err(err) = result {
                    pipe_control
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .error = Some(err);
                    break;
                }
            }
            pipe_cancel.store(true, Ordering::Relaxed);
        })
        .map(|_| ())
        .map_err(helper_error)
}

fn apply_mode_bytes(control: &mut HelperMode, bytes: &[u8]) -> Result<(), MediaError> {
    let next = bytes
        .last()
        .and_then(|&byte| VerifyMode::from_wire_byte(byte))
        .ok_or_else(|| helper_error("invalid scheduler mode"))?;
    match (control.mode, next) {
        (VerifyMode::Idle, VerifyMode::Idle) => {}
        (VerifyMode::Idle, _) => {
            crate::ffi::win::enter_process_background().map_err(helper_error)?;
            control.apply_affinity(next)?;
        }
        (_, VerifyMode::Idle) => {
            control.apply_affinity(next)?;
            crate::ffi::win::leave_process_background().map_err(helper_error)?;
        }
        _ => {}
    }
    control.mode = next;
    if next == VerifyMode::Active {
        control.activity = Some(Instant::now());
    }
    Ok(())
}

fn helper_error(err: impl std::fmt::Display) -> MediaError {
    MediaError::BestSource(format!("video verification helper: {err}"))
}

pub(crate) fn available() -> bool {
    EXECUTABLE.get().is_some()
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        // An exited child does not need termination. Always reap after a cancellation.
        if !matches!(self.0.try_wait(), Ok(Some(_))) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

struct StagingDir(PathBuf);
impl Drop for StagingDir {
    fn drop(&mut self) {
        // The only possible entries are the helper's temporary index files.
        if let Ok(entries) = std::fs::read_dir(&self.0) {
            for entry in entries.flatten() {
                let _ = std::fs::remove_file(entry.path());
            }
        }
        let _ = std::fs::remove_dir(&self.0);
    }
}

fn index_path(prefix: &Path, track: i32) -> PathBuf {
    let mut name = prefix.as_os_str().to_os_string();
    name.push(format!(".{track}.bsindex"));
    PathBuf::from(name)
}

pub(crate) fn build(
    path: &Path,
    opts: &BestSourceOptions,
    partial: Option<&crate::PartialIndex>,
    cancel: &AtomicBool,
    activity: &VerifyActivity,
    is_paused: impl Fn() -> bool,
    on_progress: impl FnMut(i64, i64),
) -> Result<BestSourceProvider, MediaError> {
    use std::os::windows::process::CommandExt as _;
    let executable = EXECUTABLE
        .get()
        .ok_or_else(|| helper_error("helper was not registered"))?;
    let IndexCache::File(prefix) = &opts.cache else {
        return Err(helper_error("a persistent index directory is required"));
    };
    let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
    let mut temp_name = prefix.as_os_str().to_os_string();
    temp_name.push(format!(".{}-{id}.tmp", std::process::id()));
    let temp_path = PathBuf::from(temp_name);
    std::fs::create_dir(&temp_path).map_err(helper_error)?;
    let stage = StagingDir(temp_path);
    let temp_prefix = stage.0.join("video");
    let fingerprint_before = crate::IndexStore::key_for(path).map_err(helper_error)?;
    let child = Command::new(executable)
        .args([
            std::ffi::OsStr::new(ARG),
            path.as_os_str(),
            temp_prefix.as_os_str(),
        ])
        .arg(opts.track.to_string())
        .arg(opts.threads.to_string())
        .arg(if partial.is_some() {
            "prefix"
        } else {
            "no-prefix"
        })
        .creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(helper_error)?;
    let mut child = ChildGuard(child);
    let track = monitor(
        &mut child.0,
        partial,
        cancel,
        activity,
        is_paused,
        on_progress,
    )?;
    if cancel.load(Ordering::Relaxed) {
        return Err(MediaError::Cancelled);
    }
    if crate::IndexStore::key_for(path).map_err(helper_error)? != fingerprint_before {
        return Err(helper_error("media changed during verification"));
    }
    drop(BestSourceProvider::open_cached_only(
        path,
        &BestSourceOptions {
            cache: IndexCache::File(temp_prefix.clone()),
            ..opts.clone()
        },
    )?);
    if let Err(rename) = std::fs::rename(index_path(&temp_prefix, track), index_path(prefix, track))
    {
        // Another verifier may already have published the same content-keyed index.
        return BestSourceProvider::open_cached_only(path, opts).map_err(|read| {
            helper_error(format!(
                "cannot install verified index: {rename}; cannot load existing index: {read}"
            ))
        });
    }
    BestSourceProvider::open_cached_only(path, opts)
}

fn spawn_progress_reader(
    output: std::process::ChildStdout,
    tx: std::sync::mpsc::Sender<std::io::Result<String>>,
) -> Result<thread::JoinHandle<()>, MediaError> {
    thread::Builder::new()
        .name("verify-progress".into())
        .spawn(move || {
            let mut lines = BufReader::new(output).lines();
            while let Some(line) = {
                let _trace = perf_metrics::frame_trace::span("worker.helper_pipe_read");
                lines.next()
            } {
                if tx.send(line).is_err() {
                    break;
                }
            }
        })
        .map_err(helper_error)
}

fn write_mode(input: &mut std::process::ChildStdin, mode: VerifyMode) -> std::io::Result<()> {
    let _trace = perf_metrics::frame_trace::span("worker.scheduler_pipe_write");
    input.write_all(&[mode.to_wire_byte()])
}

fn monitor(
    child: &mut Child,
    partial: Option<&crate::PartialIndex>,
    cancel: &AtomicBool,
    activity: &VerifyActivity,
    is_paused: impl Fn() -> bool,
    mut on_progress: impl FnMut(i64, i64),
) -> Result<i32, MediaError> {
    let mut input = child
        .stdin
        .take()
        .ok_or_else(|| helper_error("stdin pipe is missing"))?;
    let output = child
        .stdout
        .take()
        .ok_or_else(|| helper_error("stdout pipe is missing"))?;
    let (tx, rx) = std::sync::mpsc::channel();
    let reader = spawn_progress_reader(output, tx)?;
    let mut track = None;
    let mut diagnostic = None;
    let mut status = None;
    let start = Instant::now();
    let mut scheduler = VerifyScheduler::default();
    let mut last_activity = None;
    let mut next_power_poll = start;
    let mut partial_acc = crate::partial_protocol::PartialBatchAccumulator::new();
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(MediaError::Cancelled);
        }
        if status.is_none() {
            status = child.try_wait().map_err(helper_error)?;
        }
        let now = Instant::now();
        let elapsed_ns = |time: Instant| {
            u64::try_from(time.saturating_duration_since(start).as_nanos()).unwrap_or(u64::MAX)
        };
        if now >= next_power_poll {
            scheduler.set_power_source(crate::ffi::win::power_source());
            next_power_poll = now + Duration::from_millis(500);
        }
        let (latest, playing) = activity.snapshot();
        let activity_changed = latest != last_activity;
        if activity_changed && let Some(time) = latest {
            scheduler.note_activity(elapsed_ns(time));
            last_activity = latest;
        }
        scheduler.set_playing(playing, elapsed_ns(now));
        scheduler.set_paused(is_paused());
        let mode = scheduler.evaluate(elapsed_ns(now)).or_else(|| {
            (activity_changed && scheduler.mode() == VerifyMode::Active)
                .then_some(VerifyMode::Active)
        });
        if let Some(mode) = mode
            && status.is_none()
            && let Err(e) = write_mode(&mut input, mode)
            && e.kind() != std::io::ErrorKind::BrokenPipe
        {
            return Err(helper_error(e));
        }
        match rx.recv_timeout(POLL) {
            Ok(Ok(line)) => {
                if let Some(msg) = line.strip_prefix("error ") {
                    diagnostic = Some(msg.to_owned());
                } else if let Some(value) = line.strip_prefix("track ") {
                    track = Some(value.parse().map_err(helper_error)?);
                } else if line.starts_with(crate::partial_protocol::FRAMES_LINE_PREFIX) {
                    let _trace = perf_metrics::frame_trace::span("worker.partial_index_merge");
                    let (start_idx, batch) = crate::partial_protocol::decode_frame_batch(&line)
                        .ok_or_else(|| helper_error("malformed frame prefix batch"))?;
                    let start = partial_acc.len();
                    if start_idx > start {
                        return Err(helper_error("gap in decoded frame prefix"));
                    }
                    if partial_acc.ingest(start_idx, &batch)
                        && let Some(target) = partial
                    {
                        partial_acc.append_into(target, start)?;
                    }
                } else if let Some(pair) = line.strip_prefix("progress ")
                    && let Some((cur, total)) = pair.split_once(' ')
                {
                    on_progress(
                        cur.parse().map_err(helper_error)?,
                        total.parse().map_err(helper_error)?,
                    );
                }
            }
            Ok(Err(e)) => return Err(helper_error(e)),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
    reader
        .join()
        .map_err(|_| helper_error("progress reader stopped unexpectedly"))?;
    let status = match status {
        Some(s) => s,
        None => child.wait().map_err(helper_error)?,
    };
    if !status.success() {
        return Err(helper_error(
            diagnostic.unwrap_or_else(|| status.to_string()),
        ));
    }
    track.ok_or_else(|| helper_error("helper did not return a video track"))
}
