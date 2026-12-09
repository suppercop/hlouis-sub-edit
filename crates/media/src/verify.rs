use crate::scene_feed::SceneFrameConsumer;
use crate::verify_scheduler::{
    VerifyActivity, VerifyMode, VerifyScheduler, recommended_verify_threads,
};
use crate::{
    AudioProvider, BestSourceAudio, BestSourceOptions, BestSourceProvider, IndexCache, MediaError,
    VideoProvider,
};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::thread;
use std::time::{Duration, Instant};

const ARG: &str = "--internal-verify-video";
const POLL: Duration = Duration::from_millis(25);
const ACTIVE_FOR: Duration = Duration::from_millis(250);
const START: u8 = b'S';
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
    let send_scene = args.next().as_deref() == Some(std::ffi::OsStr::new("scene"));
    let result = verify(&path, &cache, track, threads, send_prefix, send_scene);
    if let Err(err) = &result {
        // The editor is a Windows-subsystem executable. Send its diagnostic over the pipe.
        writeln!(std::io::stdout().lock(), "error {err}").map_err(helper_error)?;
    }
    result.map(|()| true)
}

type HelperScenePacket = (u32, u32, u32, Vec<u8>);

struct HelperSceneSender {
    tx: Option<mpsc::SyncSender<HelperScenePacket>>,
    recycle_rx: mpsc::Receiver<Vec<u8>>,
    broken: Arc<AtomicBool>,
    expected_idx: u32,
    sent_count: u64,
    worker: Option<thread::JoinHandle<()>>,
}

impl HelperSceneSender {
    fn spawn() -> io::Result<Self> {
        let (tx, rx) = mpsc::sync_channel::<HelperScenePacket>(16);
        let (recycle_tx, recycle_rx) = mpsc::sync_channel::<Vec<u8>>(16);
        let broken = Arc::new(AtomicBool::new(false));
        let broken_w = Arc::clone(&broken);
        let worker = thread::Builder::new()
            .name("verify-scene-tx".into())
            .spawn(move || {
                let mut writer = BufWriter::with_capacity(256 * 1024, std::io::stderr().lock());
                while let Ok((frame_idx, w, h, buf)) = rx.recv() {
                    if crate::scene_feed::write_scene_frame(&mut writer, frame_idx, w, h, &buf)
                        .is_err()
                    {
                        broken_w.store(true, Ordering::Release);
                        return;
                    }
                    let _ = recycle_tx.try_send(buf);
                }
                let _ = writer.flush();
            })?;
        Ok(Self {
            tx: Some(tx),
            recycle_rx,
            broken,
            expected_idx: 0,
            sent_count: 0,
            worker: Some(worker),
        })
    }

    fn push(&mut self, frame_idx: u32, plane: &[u8], w: usize, h: usize) -> bool {
        if self.broken.load(Ordering::Acquire) || frame_idx != self.expected_idx {
            self.broken.store(true, Ordering::Release);
            return false;
        }
        let (Ok(w32), Ok(h32)) = (u32::try_from(w), u32::try_from(h)) else {
            self.broken.store(true, Ordering::Release);
            return false;
        };
        let Some(tx) = &self.tx else {
            return false;
        };
        let mut buf = self.recycle_rx.try_recv().unwrap_or_default();
        buf.clear();
        buf.extend_from_slice(plane);
        match tx.try_send((frame_idx, w32, h32, buf)) {
            Ok(()) => {
                self.expected_idx = frame_idx.saturating_add(1);
                self.sent_count = self.sent_count.saturating_add(1);
                true
            }
            Err(mpsc::TrySendError::Full(_) | mpsc::TrySendError::Disconnected(_)) => {
                // Dropping a frame corrupts sequential `.scenekf` indices; abort scene tap.
                self.broken.store(true, Ordering::Release);
                false
            }
        }
    }

    fn finish(mut self) -> (u64, bool) {
        self.tx = None;
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        (self.sent_count, self.broken.load(Ordering::Acquire))
    }
}

impl Drop for HelperSceneSender {
    fn drop(&mut self) {
        self.tx = None;
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn configure_verify_threads_and_affinity(
    path: &Path,
    track: i32,
    configured_threads: i32,
    control: &Mutex<HelperMode>,
) -> Result<i32, MediaError> {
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
    Ok(threads)
}

struct PartialPublisher<'a> {
    partial: Option<&'a crate::PartialIndex>,
    sent: usize,
    batch: Vec<(i64, bool)>,
    line: String,
}

impl<'a> PartialPublisher<'a> {
    fn new(partial: Option<&'a crate::PartialIndex>) -> Self {
        Self {
            partial,
            sent: 0,
            batch: Vec::with_capacity(512),
            line: String::new(),
        }
    }

    fn flush(&mut self, output: &mut std::io::StdoutLock<'_>) -> io::Result<()> {
        if let Some(partial) = self.partial {
            loop {
                partial.read_batch(self.sent, &mut self.batch);
                if self.batch.is_empty() {
                    break;
                }
                crate::partial_protocol::encode_frame_batch(self.sent, &self.batch, &mut self.line);
                writeln!(output, "{}", self.line)?;
                self.sent += self.batch.len();
            }
        }
        Ok(())
    }
}

fn verify(
    path: &Path,
    cache: &Path,
    track: i32,
    configured_threads: i32,
    send_prefix: bool,
    send_scene: bool,
) -> Result<(), MediaError> {
    // Wait for the parent to establish lifetime tracking and start reading diagnostics.
    let mut first = [0];
    std::io::stdin()
        .read_exact(&mut first)
        .map_err(helper_error)?;
    crate::ffi::win::enter_process_background().map_err(helper_error)?;
    let control = Arc::new(Mutex::new(HelperMode::default()));
    let cancel = Arc::new(AtomicBool::new(false));
    spawn_mode_listener(&control, &cancel, first[0])?;
    let threads = configure_verify_threads_and_affinity(path, track, configured_threads, &control)?;
    let partial = send_prefix.then(crate::PartialIndex::new).transpose()?;
    let opts = BestSourceOptions {
        track,
        threads,
        cache: IndexCache::File(cache.to_path_buf()),
    };
    let mut last_report = Instant::now();
    let output = std::io::stdout();
    let mut io_error = None;
    let mut publisher = PartialPublisher::new(partial.as_ref());
    let mut scene_sender = if send_scene {
        Some(HelperSceneSender::spawn().map_err(helper_error)?)
    } else {
        None
    };
    let verified = {
        let mut on_progress = |cur: i64, total: i64| {
            pace_decoder(&control, &cancel);
            if last_report.elapsed() >= Duration::from_millis(200) && cur != i64::MAX {
                last_report = Instant::now();
                let mut output = output.lock();
                if let Err(e) = publisher
                    .flush(&mut output)
                    .and_then(|()| writeln!(output, "progress {cur} {total}"))
                    .and_then(|()| output.flush())
                {
                    io_error = Some(e);
                    cancel.store(true, Ordering::Relaxed);
                }
            }
        };
        if let Some(sender) = scene_sender.as_mut() {
            BestSourceProvider::open_with_partial_progress_and_scene(
                path,
                &opts,
                partial.as_ref(),
                &cancel,
                &mut on_progress,
                |frame_idx, plane, w, h| sender.push(frame_idx, plane, w, h),
            )
        } else {
            BestSourceProvider::open_with_partial_and_progress(
                path,
                &opts,
                partial.as_ref(),
                &cancel,
                &mut on_progress,
            )
        }
    };
    let scene_summary = scene_sender.take().map(HelperSceneSender::finish);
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
    let total_frames = verified.info().num_frames;
    if total_frames == 0 {
        return Err(MediaError::InvalidMetadata);
    }
    let mut output = output.lock();
    publisher.flush(&mut output).map_err(helper_error)?;
    writeln!(output, "progress {total_frames} {total_frames}").map_err(helper_error)?;
    if let Some((sent_count, had_gap)) = scene_summary {
        writeln!(output, "scene_summary {sent_count} {}", u8::from(had_gap))
            .map_err(helper_error)?;
    }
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
    first: u8,
) -> Result<(), MediaError> {
    let pipe_control = Arc::clone(control);
    let pipe_cancel = Arc::clone(cancel);
    thread::Builder::new()
        .name("verify-activity".into())
        .spawn(move || {
            let mut input = std::io::stdin().lock();
            let mut bytes = [0; 64];
            let mut boost = None;
            let mut first_mode = (first != START).then_some(first);
            loop {
                let read = if let Some(mode) = first_mode.take() {
                    bytes[0] = mode;
                    Ok(1)
                } else {
                    input.read(&mut bytes)
                };
                let was_boosted = boost.is_some();
                let result = match read {
                    Ok(0) => break,
                    Ok(n) => apply_mode_bytes(
                        &mut pipe_control
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner),
                        bytes[n - 1],
                        &mut boost,
                    ),
                    Err(err) => Err(helper_error(err)),
                }
                .and_then(|()| {
                    if boost.is_some() != was_boosted {
                        let mut output = std::io::stdout().lock();
                        writeln!(output, "boost {}", u8::from(boost.is_some()))
                            .and_then(|()| output.flush())
                            .map_err(helper_error)?;
                    }
                    Ok(())
                });
                if let Err(err) = result {
                    pipe_control
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .error = Some(err);
                    break;
                }
            }
            if boost.is_some()
                && let Err(err) = crate::ffi::win::enter_process_background()
            {
                pipe_control
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .error = Some(helper_error(err));
            }
            pipe_cancel.store(true, Ordering::Relaxed);
        })
        .map(|_| ())
        .map_err(helper_error)
}

fn apply_mode_bytes(
    control: &mut HelperMode,
    byte: u8,
    boost: &mut Option<crate::ffi::win::BoostLease>,
) -> Result<(), MediaError> {
    let requested =
        VerifyMode::from_wire_byte(byte).ok_or_else(|| helper_error("invalid scheduler mode"))?;
    let next = match (control.mode, requested) {
        (VerifyMode::Idle, VerifyMode::Idle) => VerifyMode::Idle,
        (_, VerifyMode::Idle) => {
            if let Some(lease) = crate::ffi::win::BoostLease::try_acquire().map_err(helper_error)? {
                control.apply_affinity(VerifyMode::Idle)?;
                if let Err(error) = crate::ffi::win::leave_process_background() {
                    control.apply_affinity(control.mode)?;
                    return Err(helper_error(error));
                }
                *boost = Some(lease);
                VerifyMode::Idle
            } else {
                // Resume paused work at eco priority while waiting for the lease.
                VerifyMode::Active
            }
        }
        (VerifyMode::Idle, next) => {
            crate::ffi::win::enter_process_background().map_err(helper_error)?;
            control.apply_affinity(next)?;
            *boost = None;
            next
        }
        (_, next) => next,
    };
    control.mode = next;
    if requested == VerifyMode::Active {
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

impl StagingDir {
    fn create(prefix: &Path) -> std::io::Result<Self> {
        let pid = std::process::id();
        let start = crate::ffi::win::process_start_time(pid)?
            .ok_or_else(|| io::Error::other("cannot identify staging owner"))?;
        loop {
            let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
            let mut name = prefix.as_os_str().to_os_string();
            name.push(format!(".{pid}-{start}-{id}.tmp"));
            let path = PathBuf::from(name);
            match std::fs::create_dir(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
        }
    }
}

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

fn cache_object(prefix: &Path, purpose: &str) -> io::Result<Vec<u16>> {
    use std::hash::Hasher as _;
    use std::os::windows::ffi::OsStrExt as _;
    let (dir, key) = prefix
        .parent()
        .zip(prefix.file_name())
        .ok_or_else(|| io::Error::other("invalid index cache path"))?;
    let mut hash = siphasher::sip::SipHasher24::new();
    let dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        std::fs::create_dir_all(dir)?;
        dir
    };
    for unit in dir.canonicalize()?.join(key).as_os_str().encode_wide() {
        hash.write_u16(unit);
    }
    Ok(format!(
        "Local\\hlouis-sub-edit-index-{purpose}-{:016x}",
        hash.finish()
    )
    .encode_utf16()
    .chain([0])
    .collect())
}

fn has_video_candidate(prefix: &Path, track: i32) -> std::io::Result<bool> {
    if track >= 0 {
        return index_path(prefix, track).try_exists();
    }
    let Some((directory, name)) = prefix.parent().zip(prefix.file_name()) else {
        return Ok(false);
    };
    let prefix = format!("{}.", name.to_string_lossy());
    for entry in std::fs::read_dir(directory)? {
        if entry?
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(&prefix) && name.ends_with(".bsindex"))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(crate) fn wait_for_cache_writer(
    prefix: &Path,
    purpose: &str,
    cancel: &AtomicBool,
) -> Result<crate::ffi::win::BoostLease, MediaError> {
    let name = cache_object(prefix, purpose).map_err(helper_error)?;
    let writer = crate::ffi::win::named_marker(&name).map_err(helper_error)?;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(MediaError::Cancelled);
        }
        if let Some(held) = crate::ffi::win::BoostLease::wait(&writer, 25).map_err(helper_error)? {
            return if cancel.load(Ordering::Relaxed) {
                Err(MediaError::Cancelled)
            } else {
                Ok(held)
            };
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build(
    path: &Path,
    opts: &BestSourceOptions,
    open: Option<(&crate::PartialIndex, &BestSourceOptions)>,
    scene: Option<Box<dyn SceneFrameConsumer>>,
    cancel: &AtomicBool,
    activity: &VerifyActivity,
    is_paused: impl Fn() -> bool,
    on_progress: impl FnMut(i64, i64),
) -> Result<BestSourceProvider, MediaError> {
    let IndexCache::File(prefix) = &opts.cache else {
        return Err(helper_error("a persistent index directory is required"));
    };
    // A foreground opener announces demand before waiting for the writer. A
    // paused sibling preindexer can then continue in eco mode to unblock it.
    let demand = cache_object(prefix, "demand").map_err(helper_error)?;
    let partial = open.map(|(partial, _)| partial);
    let foreground = if partial.is_some() {
        Some(crate::ffi::win::named_marker(&demand).map_err(helper_error)?)
    } else {
        None
    };
    let _writer = wait_for_cache_writer(prefix, "writer", cancel)?;
    // The holder's own foreground demand must never defeat its pause policy.
    drop(foreground);
    if has_video_candidate(prefix, opts.track).map_err(helper_error)?
        && let Ok(provider) = BestSourceProvider::open_cached_only(path, opts)
    {
        return Ok(provider);
    }

    let stage = StagingDir::create(prefix).map_err(helper_error)?;
    let temp_prefix = stage.0.join("video");
    let fingerprint_before = crate::IndexStore::key_for(path).map_err(helper_error)?;
    let (_job, mut child) = spawn_verifier(
        path,
        opts,
        &stage.0,
        &temp_prefix,
        partial.is_some(),
        scene.is_some(),
    )?;
    let track = monitor(
        &mut child.0,
        partial,
        scene,
        cancel,
        activity,
        || {
            is_paused()
                && match crate::ffi::win::marker_exists(&demand) {
                    Ok(demanded) => !demanded,
                    Err(error) => {
                        eprintln!("cannot check preindex demand: {error}");
                        false
                    }
                }
        },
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
    let provider = BestSourceProvider::open_cached_only(path, opts)?;
    if let Some((_, audio_opts)) = open {
        prune_after_repair(path, prefix, track, audio_opts, cancel)?;
    }
    Ok(provider)
}

fn spawn_verifier(
    path: &Path,
    opts: &BestSourceOptions,
    stage: &Path,
    temp_prefix: &Path,
    send_prefix: bool,
    send_scene: bool,
) -> Result<(Option<std::os::windows::io::OwnedHandle>, ChildGuard), MediaError> {
    use std::os::windows::process::CommandExt as _;
    let executable = EXECUTABLE
        .get()
        .ok_or_else(|| helper_error("helper was not registered"))?;
    let job = crate::ffi::win::verifier_job();
    let mut cmd = Command::new(executable);
    cmd.args([
        std::ffi::OsStr::new(ARG),
        path.as_os_str(),
        temp_prefix.as_os_str(),
    ])
    .arg(opts.track.to_string())
    .arg(opts.threads.to_string())
    .arg(if send_prefix { "prefix" } else { "no-prefix" });
    if send_scene {
        cmd.arg("scene");
    }
    let child = cmd
        .creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(if send_scene {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .spawn()
        .map_err(helper_error)?;
    let child = ChildGuard(child);
    let job = match job.and_then(|job| {
        crate::ffi::win::attach_verifier(&job, &child.0)?;
        Ok(job)
    }) {
        Ok(job) => Some(job),
        Err(error) => {
            // Some hosting jobs prohibit nested assignment. The helper also
            // cancels when its inherited control pipe reaches EOF.
            eprintln!("using pipe lifetime for video verification: {error}");
            None
        }
    };
    let pid = child.0.id();
    let start = crate::ffi::win::process_start_time(pid)
        .map_err(helper_error)?
        .ok_or_else(|| helper_error("cannot identify verifier process"))?;
    let marker = stage.join(crate::index_store::STAGING_HELPER_PID);
    let pending_marker = marker.with_extension("pid.part");
    std::fs::write(&pending_marker, format!("{pid} {start}")).map_err(helper_error)?;
    std::fs::rename(pending_marker, marker).map_err(helper_error)?;
    Ok((job, child))
}

fn parse_bsindex_track(file_name: &str, prefix_dot: &str) -> Option<i32> {
    let mid = file_name
        .strip_prefix(prefix_dot)?
        .strip_suffix(".bsindex")?;
    mid.parse::<i32>().ok()
}

fn is_valid_sibling_track_index(
    path: &Path,
    prefix: &Path,
    track: i32,
    track_types: Option<&[i32]>,
    audio_opts: &BestSourceOptions,
) -> bool {
    let Some(types) = track_types else {
        return true;
    };
    let Ok(idx) = usize::try_from(track) else {
        return false;
    };
    let file_cache = IndexCache::File(prefix.to_path_buf());
    match types.get(idx).copied() {
        Some(bestsource_sys::AVMEDIA_TYPE_VIDEO) => {
            let opts = BestSourceOptions {
                track,
                cache: file_cache,
                ..BestSourceOptions::default()
            };
            BestSourceProvider::open_cached_only(path, &opts).is_ok()
        }
        Some(bestsource_sys::AVMEDIA_TYPE_AUDIO) => {
            let opts = BestSourceOptions {
                track,
                cache: file_cache,
                ..audio_opts.clone()
            };
            BestSourceAudio::open_cached_only(path, &opts).is_ok()
        }
        _ => false,
    }
}

fn prune_after_repair(
    path: &Path,
    prefix: &Path,
    video_track: i32,
    audio_opts: &BestSourceOptions,
    cancel: &AtomicBool,
) -> Result<(), MediaError> {
    let Some((directory, name)) = prefix.parent().zip(prefix.file_name()) else {
        return Err(helper_error("invalid index cache path"));
    };
    let name = format!("{}.", name.to_string_lossy());
    let video = index_path(prefix, video_track);
    let list_others = || -> io::Result<Vec<PathBuf>> {
        let mut others = Vec::new();
        for entry in std::fs::read_dir(directory)? {
            let entry = entry?;
            if entry
                .file_name()
                .to_str()
                .is_some_and(|entry| entry.starts_with(&name) && entry.ends_with(".bsindex"))
                && entry.path() != video
            {
                others.push(entry.path());
            }
        }
        Ok(others)
    };
    if list_others().map_err(helper_error)?.is_empty() {
        return Ok(());
    }
    let _audio_writer = wait_for_cache_writer(prefix, "audio", cancel)?;
    // Recheck the directory and all valid track indices after acquiring the audio lock so another
    // track's valid `.bsindex` (`.1.bsindex`, `.2.bsindex`, ...) is preserved.
    let preserved = BestSourceAudio::open_cached_only(path, audio_opts)
        .ok()
        .map(|audio| index_path(prefix, audio.audio_info().track));
    let track_types = crate::track_types(path).ok();
    for entry in list_others().map_err(helper_error)? {
        if Some(&entry) == preserved.as_ref() {
            continue;
        }
        let valid_sibling = entry
            .file_name()
            .and_then(|s| s.to_str())
            .and_then(|fname| parse_bsindex_track(fname, &name))
            .is_some_and(|other_track| {
                is_valid_sibling_track_index(
                    path,
                    prefix,
                    other_track,
                    track_types.as_deref(),
                    audio_opts,
                )
            });
        if !valid_sibling
            && let Err(error) = std::fs::remove_file(&entry)
            && error.kind() != io::ErrorKind::NotFound
        {
            return Err(helper_error(format!(
                "cannot remove stale index {}: {error}",
                entry.display()
            )));
        }
    }
    Ok(())
}

enum MonitorEvent {
    Line(std::io::Result<String>),
    ReaderEof,
    Wake,
}

struct WakeGuard<'a>(&'a VerifyActivity);

impl Drop for WakeGuard<'_> {
    fn drop(&mut self) {
        self.0.clear_wake_hook();
    }
}

fn spawn_progress_reader(
    output: std::process::ChildStdout,
    tx: std::sync::mpsc::Sender<MonitorEvent>,
) -> Result<thread::JoinHandle<()>, MediaError> {
    thread::Builder::new()
        .name("verify-progress".into())
        .spawn(move || {
            let mut lines = BufReader::new(output).lines();
            while let Some(line) = {
                let _trace = perf_metrics::frame_trace::span("worker.helper_pipe_read");
                lines.next()
            } {
                if tx.send(MonitorEvent::Line(line)).is_err() {
                    return;
                }
            }
            let _ = tx.send(MonitorEvent::ReaderEof);
        })
        .map_err(helper_error)
}

type SceneReaderOutcome = (Option<Box<dyn SceneFrameConsumer>>, u64, bool);
type SceneReaderJoin = thread::JoinHandle<SceneReaderOutcome>;

fn consume_scene_stream<R: Read>(
    stream: R,
    consumer: &mut dyn SceneFrameConsumer,
    cancel: &AtomicBool,
) -> (u64, bool) {
    let mut reader = BufReader::with_capacity(256 * 1024, stream);
    let mut buf = Vec::new();
    let mut expected_idx = 0u32;
    let mut count = 0u64;
    loop {
        if cancel.load(Ordering::Acquire) {
            return (count, false);
        }
        match crate::scene_feed::read_scene_frame(&mut reader, &mut buf) {
            Ok(Some((frame_idx, w, h))) => {
                if frame_idx != expected_idx {
                    return (count, false);
                }
                expected_idx = frame_idx.saturating_add(1);
                count = count.saturating_add(1);
                if !consumer.on_downscaled_y8(frame_idx, &buf, w, h, w) {
                    return (count, false);
                }
            }
            Ok(None) => return (count, count > 0 && !cancel.load(Ordering::Acquire)),
            Err(_) => return (count, false),
        }
    }
}

fn spawn_scene_reader(
    stderr: std::process::ChildStderr,
    mut consumer: Box<dyn SceneFrameConsumer>,
    cancel: Arc<AtomicBool>,
) -> Result<SceneReaderJoin, MediaError> {
    thread::Builder::new()
        .name("verify-scene-rx".into())
        .spawn(move || {
            let _ = crate::ffi::win::set_current_thread_priority(
                crate::ffi::win::ThreadPriority::BelowNormal,
            );
            let _ = crate::ffi::win::set_current_thread_eco_qos(true);
            let (count, clean_eof) = consume_scene_stream(stderr, consumer.as_mut(), &cancel);
            // Never call `consumer.finish()` here on raw pipe EOF: wait until the helper exits
            // cleanly with `completed == total` and zero frame drops (`finish_monitor_child`).
            let consumer = clean_eof.then_some(consumer);
            (consumer, count, clean_eof)
        })
        .map_err(helper_error)
}

fn write_mode(input: &mut std::process::ChildStdin, mode: VerifyMode) -> std::io::Result<()> {
    let _trace = perf_metrics::frame_trace::span("worker.scheduler_pipe_write");
    input.write_all(&[mode.to_wire_byte()])
}

fn ingest_partial_batch(
    line: &str,
    acc: &mut crate::partial_protocol::PartialBatchAccumulator,
    partial: Option<&crate::PartialIndex>,
) -> Result<(), MediaError> {
    let _trace = perf_metrics::frame_trace::span("worker.partial_index_merge");
    let (start_idx, batch) = crate::partial_protocol::decode_frame_batch(line)
        .ok_or_else(|| helper_error("malformed frame prefix batch"))?;
    let start = acc.len();
    if start_idx > start {
        return Err(helper_error("gap in decoded frame prefix"));
    }
    if acc.ingest(start_idx, &batch)
        && let Some(target) = partial
    {
        acc.append_into(target, start)?;
    }
    Ok(())
}

struct MonitorSchedule {
    scheduler: VerifyScheduler,
    start: Instant,
    last_activity: Option<Instant>,
    next_power_poll: Instant,
    next_session_poll: Instant,
    next_idle_retry: Instant,
    session_playing: bool,
    boosted: bool,
}

impl MonitorSchedule {
    fn new() -> Self {
        let start = Instant::now();
        Self {
            scheduler: VerifyScheduler::default(),
            start,
            last_activity: None,
            next_power_poll: start,
            next_session_poll: start,
            next_idle_retry: start,
            session_playing: false,
            boosted: false,
        }
    }

    fn next(&mut self, activity: &VerifyActivity, paused: bool) -> Option<VerifyMode> {
        let now = Instant::now();
        let elapsed_ns = |time: Instant| {
            u64::try_from(time.saturating_duration_since(self.start).as_nanos()).unwrap_or(u64::MAX)
        };
        if now >= self.next_power_poll {
            self.scheduler
                .set_power_source(crate::ffi::win::power_source());
            self.next_power_poll = now + Duration::from_millis(500);
        }
        let (latest, playing) = activity.snapshot();
        if playing {
            // Never cache our own marker as another editor's playback.
            self.next_session_poll = now;
            self.session_playing = false;
        } else if now >= self.next_session_poll {
            self.session_playing = activity.other_editors_playing();
            self.next_session_poll = now + Duration::from_millis(500);
        }
        let activity_changed = latest != self.last_activity;
        if activity_changed && let Some(time) = latest {
            self.scheduler.note_activity(elapsed_ns(time));
            self.last_activity = latest;
        }
        self.scheduler
            .set_playing(playing || self.session_playing, elapsed_ns(now));
        self.scheduler.set_paused(paused);
        let mode = self.scheduler.evaluate(elapsed_ns(now)).or_else(|| {
            if self.scheduler.mode() == VerifyMode::Idle
                && !self.boosted
                && now >= self.next_idle_retry
            {
                Some(VerifyMode::Idle)
            } else {
                (activity_changed && self.scheduler.mode() == VerifyMode::Active)
                    .then_some(VerifyMode::Active)
            }
        });
        if mode == Some(VerifyMode::Idle) {
            self.next_idle_retry = now + ACTIVE_FOR;
        }
        mode
    }
}

struct MonitorLineState<'a> {
    schedule: &'a mut MonitorSchedule,
    partial: Option<&'a crate::PartialIndex>,
    partial_acc: &'a mut crate::partial_protocol::PartialBatchAccumulator,
    diagnostic: &'a mut Option<String>,
    track: &'a mut Option<i32>,
    scene_summary: &'a mut Option<(u64, bool)>,
    last_progress: &'a mut Option<(i64, i64)>,
}

fn handle_monitor_line(
    line: &str,
    st: &mut MonitorLineState<'_>,
    on_progress: &mut impl FnMut(i64, i64),
) -> Result<(), MediaError> {
    if line == "boost 1" {
        st.schedule.boosted = true;
    } else if line == "boost 0" {
        st.schedule.boosted = false;
    } else if let Some(msg) = line.strip_prefix("error ") {
        *st.diagnostic = Some(msg.to_owned());
    } else if let Some(value) = line.strip_prefix("track ") {
        *st.track = Some(value.parse().map_err(helper_error)?);
    } else if let Some(pair) = line.strip_prefix("scene_summary ")
        && let Some((cnt, gap)) = pair.split_once(' ')
    {
        let cnt = cnt.parse::<u64>().map_err(helper_error)?;
        let gap = gap.parse::<u8>().map_err(helper_error)? != 0;
        *st.scene_summary = Some((cnt, gap));
    } else if line.starts_with(crate::partial_protocol::FRAMES_LINE_PREFIX) {
        ingest_partial_batch(line, st.partial_acc, st.partial)?;
    } else if let Some(pair) = line.strip_prefix("progress ")
        && let Some((cur, total)) = pair.split_once(' ')
    {
        let cur_n = cur.parse::<i64>().map_err(helper_error)?;
        let tot_n = total.parse::<i64>().map_err(helper_error)?;
        *st.last_progress = Some((cur_n, tot_n));
        on_progress(cur_n, tot_n);
    }
    Ok(())
}

fn finalize_scene_consumer(
    scene_res: Option<SceneReaderOutcome>,
    scene_complete: bool,
    scene_summary: Option<(u64, bool)>,
) {
    if scene_complete
        && let Some((Some(mut consumer), count, clean_eof)) = scene_res
        && clean_eof
        && scene_summary
            .is_some_and(|(expected, had_gap)| !had_gap && count == expected && count > 0)
    {
        consumer.finish();
    }
}

fn finish_monitor_child(
    child: &mut Child,
    scene_cancel: &AtomicBool,
    scene_reader: Option<SceneReaderJoin>,
    scene_complete: bool,
    scene_summary: Option<(u64, bool)>,
    reader: thread::JoinHandle<()>,
    result: Result<i32, MediaError>,
) -> Result<i32, MediaError> {
    if result.is_err() || !scene_complete {
        scene_cancel.store(true, Ordering::Release);
    }
    if result.is_err() && !matches!(child.try_wait(), Ok(Some(_))) {
        // Reap before joining the reader so cancellation can never leave it blocked.
        if let Err(e) = child.kill() {
            eprintln!("cannot terminate cancelled verifier: {e}");
        }
        if let Err(e) = child.wait() {
            eprintln!("cannot reap cancelled verifier: {e}");
        }
    }
    let scene_res = scene_reader.and_then(|h| h.join().ok());
    let reader_result = reader
        .join()
        .map_err(|_| helper_error("progress reader stopped unexpectedly"));
    let track = result?;
    reader_result?;
    finalize_scene_consumer(scene_res, scene_complete, scene_summary);
    Ok(track)
}

fn monitor(
    child: &mut Child,
    partial: Option<&crate::PartialIndex>,
    scene: Option<Box<dyn SceneFrameConsumer>>,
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
    let scene_cancel = Arc::new(AtomicBool::new(false));
    let scene_reader = match (scene, child.stderr.take()) {
        (Some(consumer), Some(stderr)) => Some(spawn_scene_reader(
            stderr,
            consumer,
            Arc::clone(&scene_cancel),
        )?),
        _ => None,
    };
    let (tx, rx) = std::sync::mpsc::channel();
    let wake_queued = Arc::new(AtomicBool::new(false));
    let wake_tx = tx.clone();
    activity.install_wake_hook(
        Arc::clone(&wake_queued),
        Arc::new(move || {
            let _ = wake_tx.send(MonitorEvent::Wake);
        }),
    );
    let _wake_guard = WakeGuard(activity);
    let reader = spawn_progress_reader(output, tx)?;
    let mut last_progress: Option<(i64, i64)> = None;
    let mut scene_summary: Option<(u64, bool)> = None;
    let result = (|| {
        // BrokenPipe can accompany a useful startup diagnostic already on stdout.
        if let Err(error) = input.write_all(&[START])
            && error.kind() != io::ErrorKind::BrokenPipe
        {
            return Err(helper_error(error));
        }
        let mut track = None;
        let mut diagnostic = None;
        let mut status = None;
        let mut schedule = MonitorSchedule::new();
        let mut partial_acc = crate::partial_protocol::PartialBatchAccumulator::new();
        loop {
            wake_queued.store(false, Ordering::Release);
            if cancel.load(Ordering::Relaxed) {
                return Err(MediaError::Cancelled);
            }
            if status.is_none() {
                status = child.try_wait().map_err(helper_error)?;
            }
            if let Some(mode) = schedule.next(activity, is_paused())
                && status.is_none()
                && let Err(e) = write_mode(&mut input, mode)
                && e.kind() != std::io::ErrorKind::BrokenPipe
            {
                return Err(helper_error(e));
            }
            match rx.recv_timeout(POLL) {
                Ok(MonitorEvent::Line(Ok(line))) => {
                    let mut st = MonitorLineState {
                        schedule: &mut schedule,
                        partial,
                        partial_acc: &mut partial_acc,
                        diagnostic: &mut diagnostic,
                        track: &mut track,
                        scene_summary: &mut scene_summary,
                        last_progress: &mut last_progress,
                    };
                    handle_monitor_line(&line, &mut st, &mut on_progress)?;
                }
                Ok(MonitorEvent::Line(Err(e))) => return Err(helper_error(e)),
                Ok(MonitorEvent::Wake) | Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Ok(MonitorEvent::ReaderEof)
                | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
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
    })();
    drop(input);
    let scene_complete = result.is_ok()
        && !cancel.load(Ordering::Acquire)
        && last_progress.is_some_and(|(cur, tot)| tot > 0 && cur >= tot);
    finish_monitor_child(
        child,
        &scene_cancel,
        scene_reader,
        scene_complete,
        scene_summary,
        reader,
        result,
    )
}

#[cfg(test)]
#[test]
fn demand_tracks_waiters_without_an_exclusive_file_lock() {
    let dir = std::env::temp_dir().join(format!("hlouis-demand-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let prefix = dir.join("index");
    let name = cache_object(&prefix, "demand").unwrap();
    let writer = wait_for_cache_writer(&prefix, "writer", &AtomicBool::new(false)).unwrap();
    let demand = crate::ffi::win::named_marker(&name).unwrap();
    let other_demand = crate::ffi::win::named_marker(&name).unwrap();
    drop(demand);
    assert!(crate::ffi::win::marker_exists(&name).unwrap());

    let cancel = AtomicBool::new(false);
    thread::scope(|scope| {
        let worker = scope.spawn(|| {
            matches!(
                wait_for_cache_writer(&prefix, "writer", &cancel),
                Err(MediaError::Cancelled)
            )
        });
        thread::sleep(POLL);
        cancel.store(true, Ordering::Relaxed);
        assert!(worker.join().unwrap());
    });
    drop((writer, other_demand));
    assert!(!crate::ffi::win::marker_exists(&name).unwrap());
    std::fs::remove_dir(dir).unwrap();
}

#[cfg(test)]
#[test]
fn job_terminates_a_helper_when_its_editor_is_killed() {
    use crate::ffi::win::{attach_verifier, process_start_time, verifier_job};
    use std::ffi::OsString;
    use std::fs;

    let pid_file = std::env::temp_dir().join(format!("hlouis-job-{}.pid", std::process::id()));
    let spawn = |mode, path: OsString| {
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "verify::job_terminates_a_helper_when_its_editor_is_killed",
            ])
            .env("HLOUIS_VERIFY_JOB_TEST", mode)
            .env("HLOUIS_VERIFY_JOB_PID", path)
            .stdout(Stdio::null())
            .spawn()
            .unwrap()
    };
    match std::env::var("HLOUIS_VERIFY_JOB_TEST").as_deref() {
        Ok("helper") => thread::sleep(Duration::from_secs(30)),
        Ok("editor") => {
            let job = verifier_job().unwrap();
            let child = ChildGuard(spawn("helper", OsString::new()));
            attach_verifier(&job, &child.0).unwrap();
            fs::write(
                std::env::var_os("HLOUIS_VERIFY_JOB_PID").unwrap(),
                child.0.id().to_le_bytes(),
            )
            .unwrap();
            thread::sleep(Duration::from_secs(30));
        }
        _ => {
            let mut editor = ChildGuard(spawn("editor", pid_file.clone().into_os_string()));
            let deadline = Instant::now() + Duration::from_secs(10);
            let helper_pid = loop {
                if let Ok(bytes) = fs::read(&pid_file)
                    && let Ok(bytes) = <[u8; 4]>::try_from(bytes)
                {
                    break u32::from_le_bytes(bytes);
                }
                assert!(Instant::now() < deadline, "editor did not attach helper");
                thread::sleep(POLL);
            };
            let helper_start = process_start_time(helper_pid).unwrap().unwrap();
            editor.0.kill().unwrap();
            editor.0.wait().unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while process_start_time(helper_pid).unwrap() == Some(helper_start) {
                assert!(Instant::now() < deadline, "helper survived editor kill");
                thread::sleep(POLL);
            }
            fs::remove_file(pid_file).unwrap();
        }
    }
}

#[cfg(test)]
#[test]
fn w14_p1_verify_early_eof_and_gap_skip_consumer_finish() {
    struct MockConsumer(Arc<AtomicBool>);
    impl SceneFrameConsumer for MockConsumer {
        fn on_downscaled_y8(&mut self, _: u32, _: &[u8], _: usize, _: usize, _: usize) -> bool {
            true
        }
        fn on_y8(&mut self, _: u32, _: &[u8], _: usize, _: usize, _: usize) -> bool {
            true
        }
        fn on_y16(&mut self, _: u32, _: &[u16], _: usize, _: usize, _: usize, _: u8) -> bool {
            true
        }
        fn finish(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    let mut good_wire = Vec::new();
    crate::scene_feed::write_scene_frame(&mut good_wire, 0, 2, 2, &[1, 2, 3, 4]).unwrap();
    crate::scene_feed::write_scene_frame(&mut good_wire, 1, 2, 2, &[5, 6, 7, 8]).unwrap();

    let cancel = AtomicBool::new(false);
    // 1) Truncated pipe mid-frame must report clean_eof = false.
    let mut trunc_wire = good_wire.clone();
    trunc_wire.extend_from_slice(&[2, 0, 0, 0]);
    let f1 = Arc::new(AtomicBool::new(false));
    let (cnt_t, clean_t) = consume_scene_stream(
        io::Cursor::new(trunc_wire),
        &mut MockConsumer(Arc::clone(&f1)),
        &cancel,
    );
    assert!(!clean_t);
    assert_eq!(cnt_t, 2);
    assert!(!f1.load(Ordering::Acquire));

    // 2) Early helper termination (`scene_complete = false`, e.g. died at frame 500 of 1000)
    // must NOT finish consumer even if the binary pipe closed cleanly between frames.
    let f2 = Arc::new(AtomicBool::new(false));
    let mut c2 = MockConsumer(Arc::clone(&f2));
    let (cnt2, clean2) = consume_scene_stream(io::Cursor::new(&good_wire), &mut c2, &cancel);
    assert!(clean2);
    finalize_scene_consumer(
        Some((Some(Box::new(MockConsumer(Arc::clone(&f2)))), cnt2, clean2)),
        false,
        Some((2, false)),
    );
    assert!(!f2.load(Ordering::Acquire));

    // 3) Gapped stream (`frame 0` then `frame 2`) rejects finish().
    let mut gap_wire = Vec::new();
    crate::scene_feed::write_scene_frame(&mut gap_wire, 0, 2, 2, &[1; 4]).unwrap();
    crate::scene_feed::write_scene_frame(&mut gap_wire, 2, 2, 2, &[2; 4]).unwrap();
    let f3 = Arc::new(AtomicBool::new(false));
    let (_, clean3) = consume_scene_stream(
        io::Cursor::new(gap_wire),
        &mut MockConsumer(Arc::clone(&f3)),
        &cancel,
    );
    assert!(!clean3);

    // 4) Complete stream + matching summary + `scene_complete = true` finishes cleanly.
    let f4 = Arc::new(AtomicBool::new(false));
    let mut c4 = MockConsumer(Arc::clone(&f4));
    let (cnt4, clean4) = consume_scene_stream(io::Cursor::new(&good_wire), &mut c4, &cancel);
    assert!(clean4);
    finalize_scene_consumer(
        Some((Some(Box::new(MockConsumer(Arc::clone(&f4)))), cnt4, clean4)),
        true,
        Some((2, false)),
    );
    assert!(f4.load(Ordering::Acquire));
}

#[cfg(test)]
mod w17_verify_tests {
    use super::*;

    fn find_ffmpeg() -> Option<PathBuf> {
        if let Ok(p) = std::env::var("HLOUIS_FFMPEG") {
            return Some(PathBuf::from(p));
        }
        let native = std::env::var("HLOUIS_NATIVE_DIR").map_or_else(
            |_| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.native"),
            PathBuf::from,
        );
        let exe = native.join("tools").join("ffmpeg.exe");
        exe.exists().then_some(exe)
    }

    #[test]
    fn h13_06_cache_object_creates_missing_parent_directory() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let root = std::env::temp_dir().join(format!(
            "hlouis-w17-cacheobj-{}-{nanos}",
            std::process::id()
        ));
        let prefix = root.join("nested").join("cache").join("deadbeef");
        assert!(!prefix.parent().unwrap().exists());
        let obj = cache_object(&prefix, "audio").expect("cache_object must create missing dir");
        assert_ne!(obj.len(), 0);
        assert!(prefix.parent().unwrap().is_dir());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn h13_05_prune_after_repair_preserves_valid_sibling_track_indices() {
        let Some(ffmpeg) = find_ffmpeg() else {
            return;
        };
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let root =
            std::env::temp_dir().join(format!("hlouis-w17-prune-{}-{nanos}", std::process::id()));
        let media_dir = root.join("media");
        let cache_dir = root.join("cache");
        std::fs::create_dir_all(&media_dir).expect("media dir");
        std::fs::create_dir_all(&cache_dir).expect("cache dir");

        let clip = media_dir.join("multi.mkv");
        let status = std::process::Command::new(&ffmpeg)
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=black:s=32x32:r=24:d=0.1",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000:duration=0.1",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=880:sample_rate=48000:duration=0.1",
                "-map",
                "0:v",
                "-map",
                "1:a",
                "-map",
                "2:a",
                "-c:v",
                "ffv1",
                "-c:a",
                "pcm_s16le",
            ])
            .arg(&clip)
            .status()
            .expect("ffmpeg multi-track");
        assert!(status.success());

        let prefix = cache_dir.join("sample");
        let cancel = AtomicBool::new(false);
        let cache = IndexCache::File(prefix.clone());
        drop(
            BestSourceProvider::open_with_progress(
                &clip,
                &BestSourceOptions {
                    track: 0,
                    threads: 1,
                    cache: cache.clone(),
                },
                &cancel,
                |_, _| {},
            )
            .expect("index video 0"),
        );
        drop(
            BestSourceAudio::open_with_progress(
                &clip,
                &BestSourceOptions {
                    track: 1,
                    threads: 1,
                    cache: cache.clone(),
                },
                &cancel,
                |_, _| {},
            )
            .expect("index audio 1"),
        );
        drop(
            BestSourceAudio::open_with_progress(
                &clip,
                &BestSourceOptions {
                    track: 2,
                    threads: 1,
                    cache: cache.clone(),
                },
                &cancel,
                |_, _| {},
            )
            .expect("index audio 2"),
        );

        let idx0 = index_path(&prefix, 0);
        let idx1 = index_path(&prefix, 1);
        let idx2 = index_path(&prefix, 2);
        let idx99 = index_path(&prefix, 99);
        std::fs::write(&idx99, b"corrupt-stale-index").expect("write stale .99");
        assert!(idx0.is_file() && idx1.is_file() && idx2.is_file() && idx99.is_file());

        let audio1_opts = BestSourceOptions {
            track: 1,
            threads: 1,
            cache,
        };
        prune_after_repair(&clip, &prefix, 0, &audio1_opts, &cancel).expect("prune_after_repair");

        assert!(idx0.is_file(), ".0.bsindex must remain");
        assert!(idx1.is_file(), ".1.bsindex must remain");
        assert!(idx2.is_file(), ".2.bsindex valid sibling track must remain");
        assert!(!idx99.exists(), "stale/corrupt .99.bsindex must be pruned");

        let _ = std::fs::remove_dir_all(&root);
    }
}
