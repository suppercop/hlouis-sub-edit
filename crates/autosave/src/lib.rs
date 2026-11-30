//! Crash-safe autosave, autobackup, unified PID + start-time session locks, path-namespaced
//! crash recovery, and off-UI-thread worker.
//!
//! Reference behaviour (Aegisub 3.5.1 `src/subs_controller.cpp` & `src/auto4_base.cpp`):
//! - Autosave files are named `<stem>.<path_hash>.AUTOSAVE.<timestamp>.ass` (with per-instance
//!   isolation when a second window opens the same file), while recovery also discovers legacy
//!   `<stem>.AUTOSAVE.<timestamp>.ass` files.
//! - Autobackup copies the prior saved file to `<stem>.ORIGINAL.ass` in the backup directory.
//! - All writes use write-to-temp in the same directory + `flush()` + `sync_all()` + atomic
//!   `std::fs::rename`, preventing half-written files on crash or power loss.
//! - Session locks record PID + process start time so crashed/killed instances are distinguished
//!   from live instances even across PID reuse.

#![deny(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use std::borrow::Cow;
#[cfg(windows)]
#[allow(unsafe_code)]
mod ffi;

use std::collections::{HashMap, VecDeque};
use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use thiserror::Error;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);
static INSTANCE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Typed errors returned by `autosave` operations.
#[derive(Debug, Error)]
pub enum AutosaveError {
    #[error("target path is read-only or permission denied: {path}")]
    ReadOnlyTarget {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("insufficient disk space writing {path}")]
    DiskFull {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("I/O error on {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("autosave operation was cancelled")]
    Cancelled,
    #[error("autosave worker thread failed to spawn: {0}")]
    WorkerSpawn(#[source] std::io::Error),
    #[error("autosave worker thread is no longer running")]
    WorkerDisconnected,
    #[error("the autosave was written, but old autosave {path} could not be removed: {source}")]
    PruneFailed {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("the system clock is set before 1970-01-01; cannot name the autosave file")]
    ClockBeforeEpoch,
}

fn classify_io_err(path: PathBuf, err: std::io::Error) -> AutosaveError {
    match err.kind() {
        ErrorKind::PermissionDenied => AutosaveError::ReadOnlyTarget { path, source: err },
        ErrorKind::StorageFull => AutosaveError::DiskFull { path, source: err },
        _ => {
            // Check POSIX ENOSPC (28) and Windows ERROR_DISK_FULL (112) as fallback.
            if matches!(err.raw_os_error(), Some(28 | 112)) {
                AutosaveError::DiskFull { path, source: err }
            } else {
                AutosaveError::Io { path, source: err }
            }
        }
    }
}

/// Configuration for autosave and autobackup directories and retention.
#[derive(Debug, Clone)]
pub struct AutosaveConfig {
    /// Directory where `<stem>.AUTOSAVE.<ts>.ass` and session lock markers are stored.
    pub autosave_dir: PathBuf,
    /// Directory where `<stem>.ORIGINAL.ass` autobackups are stored.
    pub backup_dir: PathBuf,
    /// Autosave interval in seconds (used by UI schedulers / worker timers).
    pub interval: Duration,
    /// Maximum number of autosave files retained per document stem (`>= 1`).
    pub max_keep: usize,
}

impl AutosaveConfig {
    /// Creates a configuration rooted under `base_dir/autosave` and `base_dir/autoback`.
    #[must_use]
    pub fn from_base_dir(base_dir: &Path) -> Self {
        Self {
            autosave_dir: base_dir.join("autosave"),
            backup_dir: base_dir.join("autoback"),
            interval: Duration::from_secs(60),
            max_keep: 10,
        }
    }
}

/// Computes a stable 64-bit FNV-1a hash of the canonicalized document path so files sharing a
/// basename in different directories never collide in the autosave directory.
#[must_use]
pub fn canonical_path_hash(path: &Path) -> u64 {
    let canonical = fs::canonicalize(path).unwrap_or_else(|_| {
        if let (Some(parent), Some(file_name)) = (path.parent(), path.file_name()) {
            let parent_dir = if parent.as_os_str().is_empty() {
                Path::new(".")
            } else {
                parent
            };
            if let Ok(canon_parent) = fs::canonicalize(parent_dir) {
                return canon_parent.join(file_name);
            }
        }
        path.to_path_buf()
    });
    let lossy = canonical.to_string_lossy();
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in lossy.bytes() {
        let norm = if b == b'\\' {
            b'/'
        } else if cfg!(windows) {
            b.to_ascii_lowercase()
        } else {
            b
        };
        h ^= u64::from(norm);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// Returns a path-namespaced autosave stem (`<safe_stem>.<hash16>`) when `doc_path` is `Some`,
/// or `<safe_stem>` for unsaved/untitled documents.
#[must_use]
pub fn namespaced_doc_stem(doc_path: Option<&Path>, fallback_stem: &str) -> String {
    match doc_path {
        Some(path) => {
            let base = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(fallback_stem);
            let safe = sanitize_stem(base);
            let hash = canonical_path_hash(path);
            format!("{safe}.{hash:016x}")
        }
        None => sanitize_stem(fallback_stem).into_owned(),
    }
}

/// Metadata recorded in a unified session lock file (`pid`, process `start_time`, timestamp).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockOwner {
    pub pid: u32,
    pub start_time: Option<u64>,
    pub ts: u64,
}

/// Liveness classification of an on-disk session lock file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LockStatus {
    /// No lock file exists on disk.
    Absent,
    /// A lock file exists, but its owner process has exited (or PID was recycled) or the file is
    /// corrupted â€” indicating an unclean shutdown / crash.
    Stale,
    /// A lock file exists and its owner process is confirmed alive.
    Live { pid: u32, start_time: Option<u64> },
}

/// Returns the current process's monotonic start time token (clock ticks since boot on Linux),
/// used alongside PID to detect PID recycling.
#[must_use]
pub fn current_process_start_time() -> Option<u64> {
    process_start_time(std::process::id())
}

/// Reads the OS start-time token for `pid`, returning `None` if the process does not exist or
/// start-time inspection is unavailable on this platform.
#[must_use]
pub fn process_start_time(pid: u32) -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let rparen = stat.rfind(')')?;
        let rest = stat.get(rparen + 1..)?;
        let mut fields = rest.split_ascii_whitespace();
        // Field 3 (index 0 after `)`) is process state; treat zombie/dead as not alive.
        if matches!(fields.next(), Some("Z" | "X" | "x")) {
            return None;
        }
        // Field 22 is starttime; after consuming field 3, index 18 is field 22.
        fields.nth(18)?.parse::<u64>().ok()
    }
    #[cfg(windows)]
    {
        // A missing or inaccessible process has no usable start-time token.
        ffi::live_start_time(pid).ok().flatten()
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = pid;
        None
    }
}

/// Returns `true` if `pid` is currently alive and (when `expected_start_time` is known on a
/// platform that supports start-time inspection) matches `expected_start_time`.
#[must_use]
pub fn is_process_alive(pid: u32, expected_start_time: Option<u64>) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        let Some(actual) = process_start_time(pid) else {
            return false;
        };
        expected_start_time.is_none_or(|exp| exp == actual)
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        let _ = expected_start_time;
        std::process::Command::new("ps")
            .args(["-p", &pid.to_string(), "-o", "pid="])
            .output()
            .is_ok_and(|out| {
                out.status.success() && !String::from_utf8_lossy(&out.stdout).trim().is_empty()
            })
    }
    #[cfg(windows)]
    {
        ffi::live_start_time(pid).is_ok_and(|actual| {
            actual
                .is_some_and(|actual| expected_start_time.is_none_or(|expected| expected == actual))
        })
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = expected_start_time;
        pid == std::process::id()
    }
}

fn parse_lock_owner(content: &str) -> Option<LockOwner> {
    let mut pid: Option<u32> = None;
    let mut start_time: Option<u64> = None;
    let mut ts: u64 = 0;
    for line in content.lines() {
        if let Some(v) = line.strip_prefix("pid=") {
            pid = v.trim().parse::<u32>().ok();
        } else if let Some(v) = line.strip_prefix("start_time=") {
            start_time = v.trim().parse::<u64>().ok();
        } else if let Some(v) = line.strip_prefix("ts=") {
            ts = v.trim().parse::<u64>().unwrap_or(0);
        }
    }
    Some(LockOwner {
        pid: pid?,
        start_time,
        ts,
    })
}

/// Inspects a session lock file on disk and classifies it as [`LockStatus::Absent`],
/// [`LockStatus::Stale`], or [`LockStatus::Live`].
#[must_use]
pub fn inspect_lock_file(lock_path: &Path) -> LockStatus {
    let content = match fs::read_to_string(lock_path) {
        Ok(c) => c,
        Err(e) if e.kind() == ErrorKind::NotFound => return LockStatus::Absent,
        Err(_) => return LockStatus::Stale,
    };
    let Some(owner) = parse_lock_owner(&content) else {
        return LockStatus::Stale;
    };
    if is_process_alive(owner.pid, owner.start_time) {
        LockStatus::Live {
            pid: owner.pid,
            start_time: owner.start_time,
        }
    } else {
        LockStatus::Stale
    }
}

/// Writes the current process's unified PID + start-time lock file atomically to `lock_path`.
///
/// # Errors
/// Returns an [`AutosaveError`] on I/O, permission, disk-full, or clock failures.
pub fn write_lock_file(lock_path: &Path) -> Result<LockOwner, AutosaveError> {
    let ts_str = timestamp_tag()?;
    let ts = ts_str.parse::<u64>().unwrap_or(0);
    let owner = LockOwner {
        pid: std::process::id(),
        start_time: current_process_start_time(),
        ts,
    };
    let mut marker = format!("pid={}\n", owner.pid);
    if let Some(st) = owner.start_time {
        let _ = writeln!(marker, "start_time={st}");
    }
    let _ = writeln!(marker, "ts={ts_str}");
    write_atomic(lock_path, marker.as_bytes())?;
    Ok(owner)
}

/// Removes `lock_path` only if it is still owned by `owner` (matching PID and start time).
///
/// # Errors
/// Returns any underlying I/O error other than `NotFound`.
pub fn remove_lock_file_if_owned(lock_path: &Path, owner: &LockOwner) -> std::io::Result<()> {
    let content = match fs::read_to_string(lock_path) {
        Ok(c) => c,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let Some(on_disk) = parse_lock_owner(&content) else {
        return Ok(());
    };
    if on_disk.pid != owner.pid || on_disk.start_time != owner.start_time {
        return Ok(());
    }
    match fs::remove_file(lock_path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// Crash-safely writes `bytes` to `dest` by writing a sibling temp file, flushing, calling
/// `sync_all()`, and atomically renaming over `dest`.
///
/// # Errors
/// Returns an [`AutosaveError`] on I/O, permission, disk-full, or worker failures.
pub fn write_atomic(dest: &Path, bytes: &[u8]) -> Result<(), AutosaveError> {
    write_atomic_inner(dest, bytes, true)
}

fn write_atomic_inner(
    dest: &Path,
    bytes: &[u8],
    check_existing_dest: bool,
) -> Result<(), AutosaveError> {
    let parent = match dest.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };

    if check_existing_dest {
        // Fail fast if an existing target is a directory or marked read-only.
        if let Ok(meta) = fs::metadata(dest) {
            if meta.is_dir() {
                return Err(AutosaveError::Io {
                    path: dest.to_path_buf(),
                    source: std::io::Error::new(
                        ErrorKind::IsADirectory,
                        "target path is a directory",
                    ),
                });
            }
            if meta.permissions().readonly() {
                return Err(AutosaveError::ReadOnlyTarget {
                    path: dest.to_path_buf(),
                    source: std::io::Error::new(ErrorKind::PermissionDenied, "target is read-only"),
                });
            }
        }
    }

    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let file_name = dest
        .file_name()
        .map_or_else(|| "file".to_owned(), |n| n.to_string_lossy().into_owned());
    // Cap temp-file prefix length so valid filenames near the 255-byte FS limit never fail with ENAMETOOLONG.
    let short_name = if file_name.len() > 160 {
        let mut cut = 64.min(file_name.len());
        while cut > 0 && !file_name.is_char_boundary(cut) {
            cut -= 1;
        }
        &file_name[..cut]
    } else {
        file_name.as_str()
    };
    let temp_path = parent.join(format!(".{short_name}.tmp-{pid}-{seq}"));

    let write_res = (|| -> Result<(), std::io::Error> {
        let mut f = match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)
        {
            Ok(file) => file,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                fs::create_dir_all(parent)?;
                OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&temp_path)?
            }
            Err(e) => return Err(e),
        };
        f.write_all(bytes)?;
        f.flush()?;
        f.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&temp_path);
        return Err(classify_io_err(temp_path, err));
    }

    if let Err(err) = fs::rename(&temp_path, dest) {
        let _ = fs::remove_file(&temp_path);
        return Err(classify_io_err(dest.to_path_buf(), err));
    }

    // Sync parent directory entry so the atomic rename survives power loss on POSIX filesystems.
    #[cfg(unix)]
    if let Ok(dir) = fs::File::open(parent) {
        let _ = dir.sync_all();
    }

    Ok(())
}

/// Writes one autosave snapshot `<stem>.AUTOSAVE.<epoch_ms>-<seq>.ass` and prunes older
/// autosaves for `stem` beyond `max_keep`.
///
/// # Errors
/// Returns an [`AutosaveError`] on I/O, permission, disk-full, or worker failures.
pub fn write_autosave_now(
    autosave_dir: &Path,
    doc_stem: &str,
    bytes: &[u8],
    max_keep: usize,
    cancel: Option<&AtomicBool>,
) -> Result<PathBuf, AutosaveError> {
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err(AutosaveError::Cancelled);
    }
    let safe_stem = sanitize_stem(doc_stem);
    let ts = timestamp_tag()?;
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = format!("{safe_stem}.AUTOSAVE.{ts}-{seq:04}.ass");
    let target = autosave_dir.join(file_name);

    write_atomic_inner(&target, bytes, false)?;
    prune_old_autosaves(autosave_dir, &safe_stem, max_keep.max(1), Some(&target))?;
    Ok(target)
}

/// Creates an Aegisub-style `<stem>.ORIGINAL.ass` autobackup of `saved_file` inside `backup_dir`.
///
/// Copies the existing `saved_file` before an overwrite save so the original version is preserved.
///
/// # Errors
/// Returns an [`AutosaveError`] on I/O, permission, disk-full, or worker failures.
pub fn create_autobackup(saved_file: &Path, backup_dir: &Path) -> Result<PathBuf, AutosaveError> {
    let bytes = fs::read(saved_file).map_err(|e| classify_io_err(saved_file.to_path_buf(), e))?;
    let stem = saved_file.file_stem().map_or_else(
        || "untitled".to_owned(),
        |s| s.to_string_lossy().into_owned(),
    );
    let safe_stem = sanitize_stem(&stem);
    let dest = backup_dir.join(format!("{safe_stem}.ORIGINAL.ass"));
    write_atomic(&dest, &bytes)?;
    Ok(dest)
}

/// Active session lock marker (`<stem>.session.lock`) recording PID + process start time to
/// distinguish live instances from crashed/stale locks and isolate multi-instance autosaves.
pub struct SessionLock {
    lock_path: PathBuf,
    owner: Option<LockOwner>,
    secondary: Option<(PathBuf, LockOwner)>,
    other_live_pid: Option<u32>,
    had_stale_lock: bool,
    autosave_stem: String,
}

impl SessionLock {
    /// Acquires a session lock in `autosave_dir` for `doc_stem`.
    ///
    /// Returns `(lock, had_stale_lock)`:
    /// - If no lock existed: acquires ownership (`is_primary_owner() == true`, `had_stale_lock == false`).
    /// - If a stale lock from a dead/killed process existed: replaces it (`is_primary_owner() == true`,
    ///   `had_stale_lock == true`).
    /// - If a live instance already holds the lock: does **not** overwrite the live lock, sets
    ///   `other_live_pid() == Some(pid)`, `had_stale_lock == false`, and assigns a disjoint
    ///   per-instance `autosave_stem()` so the two instances never overwrite or prune each other's
    ///   autosaves.
    ///
    /// # Errors
    /// Returns an [`AutosaveError`] on I/O, permission, disk-full, or clock failures.
    pub fn acquire(autosave_dir: &Path, doc_stem: &str) -> Result<(Self, bool), AutosaveError> {
        fs::create_dir_all(autosave_dir)
            .map_err(|e| classify_io_err(autosave_dir.to_path_buf(), e))?;
        let safe_stem = sanitize_stem(doc_stem);
        let lock_path = autosave_dir.join(format!("{safe_stem}.session.lock"));

        // Serialize check, secondary scan, and marker publish across concurrent processes.
        let _guard = lock_session_guard(&lock_path)?;

        let status = inspect_lock_file(&lock_path);
        let primary_live_pid = match status {
            LockStatus::Live { pid, .. } => Some(pid),
            _ => None,
        };
        let (secondary_live_pid, had_stale_secondary) =
            inspect_secondary_markers(autosave_dir, &safe_stem)?;
        let live_pid = primary_live_pid.or(secondary_live_pid);
        if let Some(pid) = live_pid {
            let seq = INSTANCE_SEQ.fetch_add(1, Ordering::Relaxed);
            let cur_pid = std::process::id();
            let isolated_stem = format!("{safe_stem}.p{cur_pid}-{seq}");
            let sec_path = autosave_dir.join(format!("{isolated_stem}.session.lock"));
            let sec_owner = write_lock_file(&sec_path)?;
            return Ok((
                Self {
                    lock_path,
                    owner: None,
                    secondary: Some((sec_path, sec_owner)),
                    other_live_pid: Some(pid),
                    had_stale_lock: false,
                    autosave_stem: isolated_stem,
                },
                false,
            ));
        }
        let had_stale_lock = status == LockStatus::Stale || had_stale_secondary;
        let owner = write_lock_file(&lock_path)?;
        Ok((
            Self {
                lock_path,
                owner: Some(owner),
                secondary: None,
                other_live_pid: None,
                had_stale_lock,
                autosave_stem: safe_stem.into_owned(),
            },
            had_stale_lock,
        ))
    }

    /// Acquires a path-namespaced session lock for `doc_path` (using [`namespaced_doc_stem`]).
    ///
    /// # Errors
    /// Returns an [`AutosaveError`] on I/O, permission, disk-full, or clock failures.
    pub fn acquire_for_path(
        autosave_dir: &Path,
        doc_path: Option<&Path>,
        fallback_stem: &str,
    ) -> Result<(Self, bool), AutosaveError> {
        let stem = namespaced_doc_stem(doc_path, fallback_stem);
        Self::acquire(autosave_dir, &stem)
    }

    /// Path to the session lock file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.lock_path
    }

    /// If another live instance already holds this document's lock, returns its PID.
    #[must_use]
    pub const fn other_live_pid(&self) -> Option<u32> {
        self.other_live_pid
    }

    /// Returns `true` if this handle owns the lock file on disk.
    #[must_use]
    pub const fn is_primary_owner(&self) -> bool {
        self.owner.is_some()
    }

    /// Returns `true` if acquiring this lock replaced a stale lock left by a crashed instance.
    #[must_use]
    pub const fn had_stale_lock(&self) -> bool {
        self.had_stale_lock
    }

    /// Autosave stem to use for this session (isolated per secondary instance so concurrent
    /// windows never overwrite or prune each other's autosaves).
    #[must_use]
    pub fn autosave_stem(&self) -> &str {
        &self.autosave_stem
    }
}

impl Drop for SessionLock {
    fn drop(&mut self) {
        let lock = self
            .owner
            .as_ref()
            .map(|owner| (&self.lock_path, owner))
            .or_else(|| self.secondary.as_ref().map(|(path, owner)| (path, owner)));
        let Some((path, owner)) = lock else {
            return;
        };
        let _guard = lock_session_guard(&self.lock_path).ok();
        if let Err(e) = remove_lock_file_if_owned(path, owner) {
            eprintln!(
                "autosave: could not remove session lock {}: {e}",
                path.display()
            );
        }
    }
}

fn lock_session_guard(lock_path: &Path) -> Result<fs::File, AutosaveError> {
    let guard_path = lock_path.with_extension("guard");
    let guard = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&guard_path)
        .map_err(|e| classify_io_err(guard_path.clone(), e))?;
    guard.lock().map_err(|e| classify_io_err(guard_path, e))?;
    Ok(guard)
}

fn inspect_secondary_markers(dir: &Path, stem: &str) -> Result<(Option<u32>, bool), AutosaveError> {
    let mut live_pid = None;
    let mut had_stale = false;
    let mut stale_markers: Vec<(String, PathBuf)> = Vec::new();
    let mut autosave_names: Vec<String> = Vec::new();
    for entry in fs::read_dir(dir).map_err(|e| classify_io_err(dir.to_path_buf(), e))? {
        let Ok(entry) = entry else {
            continue;
        };
        let fname = entry.file_name();
        let Some(name) = fname.to_str() else {
            continue;
        };
        if is_secondary_marker(name, stem) {
            match inspect_lock_file(&entry.path()) {
                LockStatus::Live { pid, .. } => {
                    live_pid.get_or_insert(pid);
                }
                LockStatus::Stale => {
                    had_stale = true;
                    if let Some(sec_stem) = name.strip_suffix(".session.lock") {
                        stale_markers.push((format!("{sec_stem}.AUTOSAVE."), entry.path()));
                    }
                }
                LockStatus::Absent => {}
            }
        } else if name.contains(".AUTOSAVE.") {
            autosave_names.push(name.to_owned());
        }
    }
    // Prune stale secondary markers that have no remaining autosaves so they never accumulate.
    for (prefix, path) in stale_markers {
        if !autosave_names.iter().any(|n| n.starts_with(&prefix)) {
            let _ = fs::remove_file(path);
        }
    }
    Ok((live_pid, had_stale))
}

fn is_secondary_marker(name: &str, stem: &str) -> bool {
    name.strip_prefix(stem)
        .and_then(|name| name.strip_prefix(".p"))
        .and_then(|name| name.strip_suffix(".session.lock"))
        .is_some_and(is_instance_tag)
}

fn crashed_secondary_snapshot(name: &str, stem: Option<&str>, dir: &Path) -> bool {
    let Some(((snapshot, _), stem)) = name.rsplit_once(".AUTOSAVE.").zip(stem) else {
        return false;
    };
    let marker = format!("{snapshot}.session.lock");
    is_secondary_marker(&marker, stem)
        && matches!(inspect_lock_file(&dir.join(marker)), LockStatus::Stale)
}

/// Candidate autosave file discovered for crash recovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryCandidate {
    pub path: PathBuf,
    pub modified: SystemTime,
}

/// Result of scanning for recoverable autosaves on startup.
#[derive(Debug, Clone, Default)]
pub struct RecoveryReport {
    /// `true` if a stale `.session.lock` file from a dead/crashed process was present.
    pub unclean_shutdown_detected: bool,
    /// PID of another live instance currently holding a lock on this document, if any.
    pub locked_by_live_pid: Option<u32>,
    /// Valid autosaves, including older snapshots of a crashed secondary window, newest first.
    pub candidates: Vec<RecoveryCandidate>,
    /// Human-readable reasons for autosave files that could not be inspected (never silently skipped),
    /// plus a note when the saved file's modification time could not be read.
    pub warnings: Vec<String>,
}

/// Returns `true` if `file_name` is an autosave for `base_stem`, matching both primary
/// `<base_stem>.AUTOSAVE.<ts>.ass` and secondary-instance `<base_stem>.p<pid>-<seq>.AUTOSAVE.<ts>.ass`.
fn matches_autosave_stem(file_name: &str, base_stem: &str) -> bool {
    let Some(rest) = file_name.strip_prefix(base_stem) else {
        return false;
    };
    if rest.starts_with(".AUTOSAVE.") {
        return true;
    }
    if let Some(after_p) = rest.strip_prefix(".p")
        && let Some((tag, _)) = after_p.split_once(".AUTOSAVE.")
        && is_instance_tag(tag)
    {
        return true;
    }
    false
}

fn is_instance_tag(tag: &str) -> bool {
    !tag.is_empty() && tag.bytes().all(|b| b.is_ascii_digit() || b == b'-')
}

fn inspect_recovery_locks(
    autosave_dir: &Path,
    namespaced_stem: Option<&str>,
    legacy_stem: &str,
) -> (bool, Option<u32>) {
    let mut unclean_shutdown_detected = false;
    let mut locked_by_live_pid: Option<u32> = None;
    for stem in namespaced_stem
        .into_iter()
        .chain(std::iter::once(legacy_stem))
    {
        let lock_path = autosave_dir.join(format!("{stem}.session.lock"));
        match inspect_lock_file(&lock_path) {
            LockStatus::Stale => unclean_shutdown_detected = true,
            LockStatus::Live { pid, .. } => {
                if locked_by_live_pid.is_none() {
                    locked_by_live_pid = Some(pid);
                }
            }
            LockStatus::Absent => {}
        }
    }
    (unclean_shutdown_detected, locked_by_live_pid)
}

fn snapshot_mtime(
    entry: &fs::DirEntry,
    path: &Path,
    warnings: &mut Vec<String>,
) -> Option<SystemTime> {
    let meta = match entry.metadata() {
        Ok(m) => m,
        Err(e) => {
            warnings.push(format!(
                "could not inspect autosave {} ({e})",
                path.display()
            ));
            return None;
        }
    };
    if meta.len() == 0 {
        warnings.push(format!("ignored empty autosave {}", path.display()));
        return None;
    }
    match meta.modified() {
        Ok(t) => Some(t),
        Err(e) => {
            warnings.push(format!(
                "could not inspect autosave {} ({e}); it was not offered for recovery",
                path.display()
            ));
            None
        }
    }
}

/// Scans `autosave_dir` for autosaves matching `doc_stem` (and, when `saved_file` is `Some`, its
/// path-namespaced stem as well as legacy `<stem>.AUTOSAVE.<ts>.ass` names) that are newer than
/// `saved_file` (or all valid autosaves if `saved_file` is `None` or missing).
///
/// # Errors
/// Returns an [`AutosaveError`] on I/O, permission, disk-full, or worker failures.
pub fn discover_recoveries(
    autosave_dir: &Path,
    doc_stem: &str,
    saved_file: Option<&Path>,
) -> Result<RecoveryReport, AutosaveError> {
    let legacy_stem = sanitize_stem(doc_stem);
    let namespaced_stem = saved_file.map(|p| namespaced_doc_stem(Some(p), doc_stem));
    let (mut unclean_shutdown_detected, mut locked_by_live_pid) =
        inspect_recovery_locks(autosave_dir, namespaced_stem.as_deref(), &legacy_stem);

    if !autosave_dir.exists() {
        return Ok(RecoveryReport {
            unclean_shutdown_detected,
            locked_by_live_pid,
            candidates: Vec::new(),
            warnings: Vec::new(),
        });
    }

    let mut warnings = Vec::new();
    let saved_mtime = saved_file.and_then(|p| match fs::metadata(p).and_then(|m| m.modified()) {
        Ok(t) => Some(t),
        Err(e) if e.kind() == ErrorKind::NotFound => None,
        Err(e) => {
            warnings.push(format!(
                "could not read the modification time of {} ({e}); offering every autosave",
                p.display()
            ));
            None
        }
    });

    let mut candidates = Vec::new();
    let entries =
        fs::read_dir(autosave_dir).map_err(|e| classify_io_err(autosave_dir.to_path_buf(), e))?;

    for entry in entries {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                warnings.push(format!("could not read autosave directory entry ({e})"));
                continue;
            }
        };
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if namespaced_stem
            .as_deref()
            .is_some_and(|stem| is_secondary_marker(name, stem))
        {
            match inspect_lock_file(&path) {
                LockStatus::Stale => unclean_shutdown_detected = true,
                LockStatus::Live { pid, .. } => {
                    locked_by_live_pid.get_or_insert(pid);
                }
                LockStatus::Absent => {}
            }
            continue;
        }
        if name.starts_with('.')
            || !Path::new(name)
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("ass"))
        {
            continue;
        }
        let matches = namespaced_stem
            .as_deref()
            .is_some_and(|ns| matches_autosave_stem(name, ns))
            || matches_autosave_stem(name, &legacy_stem);
        if !matches {
            continue;
        }
        let Some(mtime) = snapshot_mtime(&entry, &path, &mut warnings) else {
            continue;
        };
        if saved_mtime.is_none_or(|sm| mtime > sm)
            || crashed_secondary_snapshot(name, namespaced_stem.as_deref(), autosave_dir)
        {
            candidates.push(RecoveryCandidate {
                path,
                modified: mtime,
            });
        }
    }

    // Sort newest first (tie-break by filename descending).
    candidates.sort_by(|a, b| {
        b.modified
            .cmp(&a.modified)
            .then_with(|| b.path.cmp(&a.path))
    });

    Ok(RecoveryReport {
        unclean_shutdown_detected,
        locked_by_live_pid,
        candidates,
        warnings,
    })
}

/// Background worker running autosave I/O off the UI thread.
pub struct AutosaveWorker {
    queue: Arc<(Mutex<WorkerQueue>, Condvar)>,
    rx: mpsc::Receiver<Result<PathBuf, AutosaveError>>,
    cancel: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

enum PendingJob {
    Bytes(Vec<u8>),
    Closure(Box<dyn FnOnce() -> Vec<u8> + Send>),
}

struct WorkerQueue {
    /// Single-document fast-path slot avoiding `HashMap` hashing and String allocation when
    /// repeated coalesced enqueues target the same `doc_stem`.
    active_stem: String,
    active_job: Option<PendingJob>,
    order: VecDeque<String>,
    pending: HashMap<String, PendingJob>,
    waiting: bool,
    shutdown: bool,
    worker_exited: bool,
}

impl AutosaveWorker {
    /// Spawns the background autosave worker thread.
    ///
    /// # Errors
    /// Returns an [`AutosaveError`] on I/O, permission, disk-full, or worker failures.
    pub fn spawn(config: AutosaveConfig) -> Result<Self, AutosaveError> {
        let queue = Arc::new((
            Mutex::new(WorkerQueue {
                active_stem: String::new(),
                active_job: None,
                order: VecDeque::new(),
                pending: HashMap::new(),
                waiting: false,
                shutdown: false,
                worker_exited: false,
            }),
            Condvar::new(),
        ));
        let queue_clone = Arc::clone(&queue);
        let (res_tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_clone = Arc::clone(&cancel);

        let handle = thread::Builder::new()
            .name("hlouis-autosave".to_owned())
            .spawn(move || {
                let (lock, cvar) = &*queue_clone;
                let mut stem_buf = String::new();
                loop {
                    let next = {
                        let mut q = lock
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        while q.active_job.is_none() && q.order.is_empty() && !q.shutdown {
                            q.waiting = true;
                            q = cvar
                                .wait(q)
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            q.waiting = false;
                        }
                        if let Some(job) = q.active_job.take() {
                            stem_buf.clear();
                            stem_buf.push_str(&q.active_stem);
                            Some(job)
                        } else if let Some(stem) = q.order.pop_front() {
                            stem_buf = stem;
                            q.pending.remove(&stem_buf)
                        } else {
                            q.worker_exited = true;
                            None
                        }
                    };
                    let Some(job) = next else {
                        break;
                    };
                    let res = match job {
                        PendingJob::Bytes(bytes) => write_autosave_now(
                            &config.autosave_dir,
                            &stem_buf,
                            &bytes,
                            config.max_keep,
                            Some(&cancel_clone),
                        ),
                        PendingJob::Closure(produce) => {
                            if cancel_clone.load(Ordering::Relaxed) {
                                Err(AutosaveError::Cancelled)
                            } else {
                                let bytes = produce();
                                write_autosave_now(
                                    &config.autosave_dir,
                                    &stem_buf,
                                    &bytes,
                                    config.max_keep,
                                    Some(&cancel_clone),
                                )
                            }
                        }
                    };
                    let _ = res_tx.send(res);
                }
            })
            .map_err(AutosaveError::WorkerSpawn)?;

        Ok(Self {
            queue,
            rx,
            cancel,
            handle: Some(handle),
        })
    }

    fn enqueue_job(&self, doc_stem: &str, job: PendingJob) -> Result<(), AutosaveError> {
        if self.cancel.load(Ordering::Relaxed) {
            self.cancel.store(false, Ordering::Relaxed);
        }
        let (lock, cvar) = &*self.queue;
        let superseded = {
            let mut q = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if q.shutdown || q.worker_exited {
                return Err(AutosaveError::WorkerDisconnected);
            }
            if q.active_job.is_some() && q.active_stem == doc_stem {
                q.active_job.replace(job)
            } else if q.active_job.is_none() && q.order.is_empty() {
                if q.active_stem != doc_stem {
                    q.active_stem.clear();
                    q.active_stem.push_str(doc_stem);
                }
                q.active_job = Some(job);
                if q.waiting {
                    cvar.notify_one();
                }
                None
            } else if let Some(slot) = q.pending.get_mut(doc_stem) {
                Some(std::mem::replace(slot, job))
            } else {
                let owned = doc_stem.to_owned();
                q.order.push_back(owned.clone());
                q.pending.insert(owned, job);
                if q.waiting {
                    cvar.notify_one();
                }
                None
            }
        };
        drop(superseded);
        Ok(())
    }

    /// Hands off a serialized byte snapshot to the background worker (non-blocking, < 1 ms).
    ///
    /// # Errors
    /// Returns an [`AutosaveError`] on I/O, permission, disk-full, or worker failures.
    pub fn enqueue_bytes(
        &self,
        doc_stem: impl AsRef<str>,
        bytes: Vec<u8>,
    ) -> Result<(), AutosaveError> {
        self.enqueue_job(doc_stem.as_ref(), PendingJob::Bytes(bytes))
    }

    /// Hands off a snapshot-producing closure to run on the background worker thread.
    ///
    /// # Errors
    /// Returns an [`AutosaveError`] on I/O, permission, disk-full, or worker failures.
    pub fn enqueue_snapshot<F>(
        &self,
        doc_stem: impl AsRef<str>,
        produce: F,
    ) -> Result<(), AutosaveError>
    where
        F: FnOnce() -> Vec<u8> + Send + 'static,
    {
        self.enqueue_job(doc_stem.as_ref(), PendingJob::Closure(Box::new(produce)))
    }

    /// Signals cancellation of pending/in-flight autosave jobs.
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    /// Non-blocking drain of completed autosave results.
    #[must_use]
    pub fn drain_results(&self) -> Vec<Result<PathBuf, AutosaveError>> {
        let mut out = Vec::new();
        while let Ok(r) = self.rx.try_recv() {
            out.push(r);
        }
        out
    }

    /// Blocks until the next autosave result arrives.
    ///
    /// # Errors
    /// Returns an [`AutosaveError`] on I/O, permission, disk-full, or worker failures.
    pub fn recv_result(&self) -> Result<PathBuf, AutosaveError> {
        self.rx
            .recv()
            .map_err(|_| AutosaveError::WorkerDisconnected)?
    }
}

impl Drop for AutosaveWorker {
    fn drop(&mut self) {
        // Signal shutdown without cancelling the coalesced latest pending snapshot per document
        // so the newest state flushes cleanly before the worker thread exits.
        let (lock, cvar) = &*self.queue;
        {
            let mut q = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            q.shutdown = true;
            cvar.notify_all();
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn prune_old_autosaves(
    autosave_dir: &Path,
    safe_stem: &str,
    max_keep: usize,
    keep_target: Option<&Path>,
) -> Result<(), AutosaveError> {
    let prefix = format!("{safe_stem}.AUTOSAVE.");
    let mut files: Vec<PathBuf> = Vec::new();

    for entry in
        fs::read_dir(autosave_dir).map_err(|e| classify_io_err(autosave_dir.to_path_buf(), e))?
    {
        let entry = entry.map_err(|e| classify_io_err(autosave_dir.to_path_buf(), e))?;
        let path = entry.path();
        if let Some(name) = path.file_name().and_then(|n| n.to_str())
            && !name.starts_with('.')
            && name.starts_with(&prefix)
            && Path::new(name)
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("ass"))
        {
            files.push(path);
        }
    }

    if files.len() > max_keep {
        // Filenames carry monotonically increasing epoch-ms + seq, so lexicographical sort = oldest
        // first; explicitly skip `keep_target` so a backward clock step can never prune it.
        files.sort();
        let to_remove = files.len() - max_keep;
        let mut first_failure: Option<AutosaveError> = None;
        let mut removed = 0usize;
        for old in &files {
            if removed >= to_remove {
                break;
            }
            if keep_target.is_some_and(|kt| kt == old.as_path()) {
                continue;
            }
            if let Err(e) = fs::remove_file(old)
                && first_failure.is_none()
            {
                first_failure = Some(AutosaveError::PruneFailed {
                    path: old.clone(),
                    source: e,
                });
            }
            removed += 1;
        }
        if let Some(err) = first_failure {
            return Err(err);
        }
    }
    Ok(())
}

fn sanitize_stem(stem: &str) -> Cow<'_, str> {
    if !stem.is_empty()
        && !stem.starts_with('.')
        && stem.trim() == stem
        && !stem.bytes().any(|b| {
            matches!(
                b,
                b'/' | b'\\' | b':' | b'*' | b'?' | b'"' | b'<' | b'>' | b'|'
            )
        })
    {
        return Cow::Borrowed(stem);
    }
    let mut cleaned: String = stem
        .chars()
        .map(|c| {
            if matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                '_'
            } else {
                c
            }
        })
        .collect();
    // Avoid leading `.` so autosaves are never hidden dotfiles skipped by discovery/pruning.
    while cleaned.starts_with('.') {
        cleaned.remove(0);
    }
    let cleaned = cleaned.trim().to_owned();
    if cleaned.is_empty() {
        Cow::Borrowed("untitled")
    } else {
        Cow::Owned(cleaned)
    }
}

fn timestamp_tag() -> Result<String, AutosaveError> {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| AutosaveError::ClockBeforeEpoch)?;
    Ok(format!("{:013}", dur.as_millis()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_test_dir(name: &str) -> PathBuf {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "hlouis_autosave_test_{name}_{}_{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn autosave_prunes_older_files_and_autobackup_creates_original() {
        let base = temp_test_dir("prune_backup");
        let cfg = AutosaveConfig {
            max_keep: 3,
            ..AutosaveConfig::from_base_dir(&base)
        };

        for i in 0..5 {
            let payload = format!("version {i}");
            let path = write_autosave_now(
                &cfg.autosave_dir,
                "ep01",
                payload.as_bytes(),
                cfg.max_keep,
                None,
            )
            .expect("autosave");
            assert!(path.exists());
        }

        let report = discover_recoveries(&cfg.autosave_dir, "ep01", None).expect("discover");
        assert_eq!(
            report.candidates.len(),
            3,
            "must retain only last 3 autosaves"
        );
        let newest = fs::read_to_string(&report.candidates[0].path).expect("read newest");
        assert_eq!(newest, "version 4");

        // Autobackup copies saved file to <stem>.ORIGINAL.ass.
        let saved = base.join("ep01.ass");
        write_atomic(&saved, b"original content").expect("write saved");
        let bak = create_autobackup(&saved, &cfg.backup_dir).expect("autobackup");
        assert!(bak.ends_with("ep01.ORIGINAL.ass"));
        assert_eq!(fs::read(&bak).expect("read bak"), b"original content");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn crash_recovery_detects_stale_lock_ignores_tmp_and_worker_runs_off_thread() {
        let base = temp_test_dir("recovery_worker");
        let cfg = AutosaveConfig::from_base_dir(&base);

        // Simulate a saved file, then a stale lock from a dead process + a newer autosave + .tmp.
        let saved = base.join("ep02.ass");
        write_atomic(&saved, b"old saved").expect("write saved");
        std::thread::sleep(Duration::from_millis(20));

        fs::create_dir_all(&cfg.autosave_dir).expect("mkdir");
        let lock_path = cfg.autosave_dir.join("ep02.session.lock");
        // Write a stale lock belonging to a dead PID.
        write_atomic(&lock_path, b"pid=999999999\nstart_time=1\nts=1\n").expect("stale lock");

        // Write half-written temp file that must be ignored by recovery.
        let junk_tmp = cfg.autosave_dir.join(".ep02.AUTOSAVE.tmp-999-0");
        fs::File::create(&junk_tmp).expect("create tmp");

        let worker = AutosaveWorker::spawn(cfg.clone()).expect("spawn worker");
        worker
            .enqueue_bytes("ep02", b"recovered content".to_vec())
            .expect("enqueue");
        let saved_auto = worker.recv_result().expect("worker result");
        assert!(saved_auto.exists());

        let report =
            discover_recoveries(&cfg.autosave_dir, "ep02", Some(&saved)).expect("discover");
        assert!(report.unclean_shutdown_detected);
        assert_eq!(report.candidates.len(), 1);
        assert_eq!(report.candidates[0].path, saved_auto);

        let _ = fs::remove_file(lock_path);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn path_namespacing_isolates_same_basename_files_and_recovers_legacy_names() {
        let base = temp_test_dir("path_namespace");
        let dir_a = base.join("season1");
        let dir_b = base.join("season2");
        let autosave_dir = base.join("autosave");
        let file_a = dir_a.join("ep01.ass");
        let file_b = dir_b.join("ep01.ass");
        write_atomic(&file_a, b"s1 original").expect("write a");
        write_atomic(&file_b, b"s2 original").expect("write b");
        std::thread::sleep(Duration::from_millis(20));

        let stem_a = namespaced_doc_stem(Some(&file_a), "ep01");
        let stem_b = namespaced_doc_stem(Some(&file_b), "ep01");
        assert_ne!(stem_a, stem_b);

        // max_keep = 1 on both must NOT prune each other's autosaves!
        let auto_a = write_autosave_now(&autosave_dir, &stem_a, b"s1 auto", 1, None).expect("a");
        let auto_b = write_autosave_now(&autosave_dir, &stem_b, b"s2 auto", 1, None).expect("b");
        assert!(auto_a.exists());
        assert!(auto_b.exists());

        // Legacy `<stem>.AUTOSAVE.<ts>.ass` is still discovered during recovery.
        let legacy = write_autosave_now(&autosave_dir, "ep01", b"legacy auto", 1, None).expect("l");
        let rep_a = discover_recoveries(&autosave_dir, "ep01", Some(&file_a)).expect("rep a");
        let paths_a: Vec<&Path> = rep_a.candidates.iter().map(|c| c.path.as_path()).collect();
        assert!(paths_a.contains(&auto_a.as_path()));
        assert!(paths_a.contains(&legacy.as_path()));
        assert!(
            !paths_a.contains(&auto_b.as_path()),
            "different-folder ep01.ass autosave must not leak into season1 recovery"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn read_only_target_returns_typed_error() {
        let base = temp_test_dir("readonly");
        let target = base.join("locked.ass");
        write_atomic(&target, b"initial").expect("initial");
        let mut perms = fs::metadata(&target).expect("meta").permissions();
        perms.set_readonly(true);
        fs::set_permissions(&target, perms).expect("set readonly");

        let err = write_atomic(&target, b"overwrite");
        assert!(matches!(err, Err(AutosaveError::ReadOnlyTarget { .. })));

        // Restore write permission so cleanup succeeds.
        let mut perms2 = fs::metadata(&target).expect("meta2").permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perms2.set_readonly(false);
        let _ = fs::set_permissions(&target, perms2);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn prune_failure_is_reported_not_swallowed() {
        let dir = temp_test_dir("prune_fail");
        // A directory squatting on an old autosave name cannot be removed with remove_file.
        let blocker = dir.join("doc.AUTOSAVE.0000000000001-0000.ass");
        fs::create_dir_all(&blocker).unwrap();
        let res = write_autosave_now(&dir, "doc", b"x", 1, None);
        assert!(
            matches!(res, Err(AutosaveError::PruneFailed { .. })),
            "{res:?}"
        );
        let msg = res.unwrap_err().to_string();
        assert!(msg.contains("could not be removed"), "{msg}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn recovery_report_carries_warnings_field() {
        let dir = temp_test_dir("recovery_warn");
        let report = discover_recoveries(&dir, "doc", None).unwrap();
        assert_eq!(report.warnings.len(), 0);
        assert_eq!(report.candidates.len(), 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn coalesces_100k_enqueues_and_flushes_only_newest_on_drop() {
        use std::sync::atomic::AtomicUsize;
        let base = temp_test_dir("coalesce_100k");
        let cfg = AutosaveConfig {
            max_keep: 3,
            ..AutosaveConfig::from_base_dir(&base)
        };
        let executed = Arc::new(AtomicUsize::new(0));
        let t0 = std::time::Instant::now();
        {
            let worker = AutosaveWorker::spawn(cfg.clone()).expect("spawn");
            for i in 0..100_000usize {
                let exec = Arc::clone(&executed);
                worker
                    .enqueue_snapshot("burst", move || {
                        exec.fetch_add(1, Ordering::Relaxed);
                        format!("snapshot-{i}").into_bytes()
                    })
                    .expect("enqueue");
            }
        }
        let elapsed = t0.elapsed();
        assert!(
            elapsed < Duration::from_secs(10),
            "100k coalesced enqueues + drop took too long: {elapsed:?}"
        );
        let runs = executed.load(Ordering::Relaxed);
        assert!(runs < 25_000, "expected coalescing, got {runs} executions");
        let report = discover_recoveries(&cfg.autosave_dir, "burst", None).expect("discover");
        assert_ne!(report.candidates.len(), 0);
        let newest = fs::read_to_string(&report.candidates[0].path).expect("read newest");
        assert_eq!(newest, "snapshot-99999");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn canonical_path_hash_matches_before_and_after_file_creation() {
        let base = temp_test_dir("canon_new");
        let new_file = base.join("brand_new.ass");
        let before = canonical_path_hash(&new_file);
        write_atomic(&new_file, b"hello").expect("create");
        let after = canonical_path_hash(&new_file);
        assert_eq!(before, after);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn acquire_detects_crashed_secondary_and_prunes_orphan_stale_secondary_marker() {
        let base = temp_test_dir("stale_sec");
        let dir = base.join("autosave");
        fs::create_dir_all(&dir).expect("mkdir");
        let stale_sec = dir.join("ep09.p999999999-1.session.lock");
        write_atomic(&stale_sec, b"pid=999999999\nstart_time=1\nts=1\n").expect("write stale");

        let (lock, had_stale) = SessionLock::acquire(&dir, "ep09").expect("acquire");
        assert!(lock.is_primary_owner());
        assert!(
            had_stale,
            "reopening after secondary crash must report stale"
        );
        assert!(
            !stale_sec.exists(),
            "orphan stale secondary marker with no autosave must be pruned"
        );
        drop(lock);
        let _ = fs::remove_dir_all(&base);
    }
}
