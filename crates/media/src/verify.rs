use crate::{BestSourceOptions, BestSourceProvider, IndexCache, MediaError, VideoProvider};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

const ARG: &str = "--internal-verify-video";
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
    let result = verify(&path, &cache, track, threads);
    if let Err(err) = &result {
        // The editor is a Windows-subsystem executable. Send its diagnostic over the pipe.
        writeln!(std::io::stdout().lock(), "error {err}").map_err(helper_error)?;
    }
    result.map(|()| true)
}

fn verify(path: &Path, cache: &Path, track: i32, threads: i32) -> Result<(), MediaError> {
    crate::ffi::win::enter_process_background().map_err(helper_error)?;
    let active = Arc::new(Mutex::new(None::<Instant>));
    let cancel = Arc::new(AtomicBool::new(false));
    let thread_active = Arc::clone(&active);
    let thread_cancel = Arc::clone(&cancel);
    thread::Builder::new()
        .name("verify-activity".into())
        .spawn(move || {
            let mut input = std::io::stdin().lock();
            let mut bytes = [0; 64];
            while input.read(&mut bytes).is_ok_and(|count| count != 0) {
                *thread_active.lock().unwrap_or_else(PoisonError::into_inner) =
                    Some(Instant::now());
            }
            thread_cancel.store(true, Ordering::Relaxed);
        })
        .map_err(helper_error)?;
    let opts = BestSourceOptions {
        track,
        threads,
        cache: IndexCache::File(cache.to_path_buf()),
    };
    let mut last_report = Instant::now();
    let mut output = std::io::stdout().lock();
    let mut io_error = None;
    let verified = BestSourceProvider::open_with_progress(path, &opts, &cancel, |cur, total| {
        let recently_active = active
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some_and(|last| last.elapsed() < ACTIVE_FOR);
        if recently_active {
            thread::sleep(Duration::from_millis(4));
        }
        if last_report.elapsed() >= Duration::from_millis(200) && cur != i64::MAX {
            last_report = Instant::now();
            if let Err(e) = writeln!(output, "progress {cur} {total}").and_then(|()| output.flush())
            {
                io_error = Some(e);
                cancel.store(true, Ordering::Relaxed);
            }
        }
    });
    if let Some(err) = io_error {
        return Err(helper_error(err));
    }
    let verified = verified?;
    if verified.info().num_frames == 0 {
        return Err(MediaError::InvalidMetadata);
    }
    writeln!(output, "track {}", verified.track())
        .and_then(|()| output.flush())
        .map_err(helper_error)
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
    threads: i32,
    activity: &Mutex<Option<Instant>>,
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
        .arg(threads.to_string())
        .creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(helper_error)?;
    let mut child = ChildGuard(child);
    let track = monitor(&mut child.0, partial, cancel, activity, on_progress)?;
    if cancel.load(Ordering::Relaxed) {
        return Err(MediaError::Cancelled);
    }
    if crate::IndexStore::key_for(path).map_err(helper_error)? != fingerprint_before {
        return Err(helper_error("media changed during verification"));
    }
    let verified = BestSourceProvider::open_cached_only(
        path,
        &BestSourceOptions {
            cache: IndexCache::File(temp_prefix.clone()),
            ..opts.clone()
        },
    )?;
    std::fs::rename(index_path(&temp_prefix, track), index_path(prefix, track))
        .map_err(helper_error)?;
    Ok(verified)
}

fn monitor(
    child: &mut Child,
    partial: Option<&crate::PartialIndex>,
    cancel: &AtomicBool,
    activity: &Mutex<Option<Instant>>,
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
    let reader = thread::Builder::new()
        .name("verify-progress".into())
        .spawn(move || {
            for line in BufReader::new(output).lines() {
                if tx.send(line).is_err() {
                    break;
                }
            }
        })
        .map_err(helper_error)?;
    let mut track = None;
    let mut diagnostic = None;
    let mut status = None;
    let mut last_activity_sent = None;
    let mut partial_acc = crate::partial_protocol::PartialBatchAccumulator::new();
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(MediaError::Cancelled);
        }
        if status.is_none() {
            status = child.try_wait().map_err(helper_error)?;
        }
        let latest_activity = *activity.lock().unwrap_or_else(PoisonError::into_inner);
        if status.is_none()
            && latest_activity != last_activity_sent
            && latest_activity.is_some_and(|last| last.elapsed() < ACTIVE_FOR)
        {
            // The helper may have closed the pipe on successful completion.
            if let Err(e) = input.write_all(&[1])
                && e.kind() != std::io::ErrorKind::BrokenPipe
            {
                return Err(helper_error(e));
            }
            last_activity_sent = latest_activity;
        }
        match rx.recv_timeout(Duration::from_millis(25)) {
            Ok(Ok(line)) => {
                if let Some(msg) = line.strip_prefix("error ") {
                    diagnostic = Some(msg.to_owned());
                } else if let Some(value) = line.strip_prefix("track ") {
                    track = Some(value.parse().map_err(helper_error)?);
                } else if let Some((start_idx, batch)) =
                    crate::partial_protocol::decode_frame_batch(&line)
                {
                    if partial_acc.ingest(start_idx, &batch)
                        && let Some(target) = partial
                    {
                        let _ = partial_acc.flush_into(target);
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
