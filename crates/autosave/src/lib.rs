//! Crash-safe autosave, autobackup, unified PID + start-time session locks, path-namespaced
//! crash recovery, and off-UI-thread worker.
//!
//! Reference behaviour (Aegisub 3.5.1 `src/subs_controller.cpp` & `src/auto4_base.cpp`):
//! - Autosave files are named `<stem>.<path_hash>.AUTOSAVE.<timestamp>.ass` (with per-instance
//!   isolation when a second window opens the same file), while recovery also discovers legacy
//!   `<stem>.AUTOSAVE.<timestamp>.ass` and Aegisub `<stem>.<YYYY-MM-DD-HH-MM-SS>.AUTOSAVE.ass`
//!   files.
//! - Autobackup copies the prior saved file to `<stem>.ORIGINAL.<ext>` (or path-namespaced
//!   `<stem>.<path_hash>.ORIGINAL.<ext>`) in the backup directory.
//! - All writes use write-to-temp in the same directory + `flush()` + `sync_all()` + atomic
//!   `std::fs::rename`, preventing half-written files on crash or power loss.
//! - Session locks record PID + process start time so crashed/killed instances are distinguished
//!   from live instances even across PID reuse.

#![deny(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use std::borrow::Cow;
#[cfg(windows)]
mod export_destination;
#[cfg(windows)]
#[allow(unsafe_code)]
mod ffi;
#[cfg(windows)]
pub use export_destination::{ExportDestination, ExportPublishError};
mod policy;
mod recovery_owner;
mod temp_cleanup;

pub use recovery_owner::{
    DiscardOutcome, SnapshotOwner, discard_snapshot, discard_snapshot_in_allowed_dirs,
};
pub use temp_cleanup::{
    StaleTempCleanupReport, cleanup_stale_temp_files, cleanup_stale_temp_files_in_dirs,
    cleanup_stale_temp_files_in_dirs_report, is_process_confirmed_dead, parse_stale_temp_pid,
};

pub use policy::{
    AutosaveFileGroup, AutosaveGroupsReport, AutosaveScheduler, AutosaveVersionEntry,
    cleanup_untitled_autosaves, cleanup_untitled_autosaves_for_pid, cleanup_untitled_for_editor,
    format_autosave_timestamp, is_autosave_filename, is_autosave_or_crash_recovery_filename,
    is_crash_recovery_filename, is_second_sub_autosave_filename, list_autosave_groups,
    list_autosave_groups_in_dirs, parse_autosave_or_recovery_parts, parse_crash_recovery_parts,
    prune_expired_autosaves,
};

/// Returns the active Windows ANSI code page (`GetACP()`), or `None` on non-Windows platforms.
#[must_use]
pub fn active_windows_ansi_codepage() -> Option<u32> {
    #[cfg(windows)]
    {
        ffi::active_ansi_codepage()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

use std::cmp::Ordering as CmpOrdering;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const AGE_PRUNE_INTERVAL: Duration = Duration::from_secs(3600);
use thiserror::Error;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);
static INSTANCE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Maximum byte length for any sanitized stem (including `.hash16` and optional `.p<pid>-<seq>`)
/// so suffixes (`.AUTOSAVE.<ts>-<seq>.ass`, `.session.lock`) stay well under the 255-byte
/// per-component filesystem limit.
const MAX_STEM_BYTES: usize = 160;

/// Reserved byte budget for secondary-instance suffix `.p<pid>-<seq>` (up to 10-digit PID + seq).
const MAX_INSTANCE_SUFFIX_BYTES: usize = 24;

/// Byte length of the path-namespace hash suffix `.<16 hex chars>`.
const HASH_SUFFIX_BYTES: usize = 17;

/// Maximum byte length for a base/namespaced stem (before any `.p<pid>-<seq>` secondary suffix)
/// so write, primary lock, secondary lock, and recovery discovery always agree on the exact stem.
const MAX_BASE_STEM_BYTES: usize = MAX_STEM_BYTES - MAX_INSTANCE_SUFFIX_BYTES;

/// Typed errors returned by `autosave` operations.
#[derive(Debug, Error)]
pub enum AutosaveError {
    #[error("target path is read-only or permission denied: {path}")]
    ReadOnlyTarget {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("target file is locked or in use by another process: {path}: {source}")]
    TargetInUse {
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
    #[error("the destination appeared before publication: {path}")]
    DestinationAppeared {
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
    #[error(
        "timed out waiting for save lock {path}; another program may still be using it, try again shortly: {source}"
    )]
    SaveLockBusy {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

impl AutosaveError {
    /// Returns `true` when the failure is a Windows sharing or byte-range lock violation
    /// (`ERROR_SHARING_VIOLATION` / `os error 32` or `ERROR_LOCK_VIOLATION` / `os error 33`),
    /// indicating another process currently holds the target file open.
    #[must_use]
    pub const fn is_sharing_violation(&self) -> bool {
        matches!(self, Self::TargetInUse { .. })
    }

    /// Returns `true` when the target path is read-only or denied by filesystem permissions.
    #[must_use]
    pub const fn is_read_only_or_denied(&self) -> bool {
        matches!(self, Self::ReadOnlyTarget { .. })
    }
}

/// Returns `true` when `err` represents a Windows sharing or byte-range lock violation
/// (`ERROR_SHARING_VIOLATION` / `os error 32` or `ERROR_LOCK_VIOLATION` / `os error 33`).
#[inline]
#[must_use]
pub fn is_sharing_violation_io_error(err: &std::io::Error) -> bool {
    // Guard on Windows because POSIX errno 32/33 are EPIPE/EDOM.
    cfg!(windows) && matches!(err.raw_os_error(), Some(32 | 33))
}

/// Longest time a save waits for an old `.save.lock` that another program keeps delete-pending.
#[cfg(windows)]
const SAVE_LOCK_DELETE_PENDING_BUDGET: Duration = Duration::from_secs(1);
/// Brief grace period when an open is denied but later probes cannot establish why.
#[cfg(windows)]
const SAVE_LOCK_AMBIGUOUS_DENIAL_BUDGET: Duration = Duration::from_millis(96);

pub(crate) fn classify_io_err(path: PathBuf, err: std::io::Error) -> AutosaveError {
    if is_sharing_violation_io_error(&err) {
        return AutosaveError::TargetInUse { path, source: err };
    }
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
    /// Autosave interval in seconds (used by UI schedulers / worker timers; default 30s).
    pub interval: Duration,
    /// Maximum number of autosave files retained per document stem (`>= 1`; default 20).
    pub max_keep: usize,
    /// Maximum age in days for retained autosave files (`0` = no age limit; default 14 days).
    pub max_age_days: u32,
}

impl AutosaveConfig {
    /// Creates a configuration rooted under `base_dir/autosave` and `base_dir/autoback`.
    #[must_use]
    pub fn from_base_dir(base_dir: &Path) -> Self {
        Self {
            autosave_dir: base_dir.join("autosave"),
            backup_dir: base_dir.join("autoback"),
            interval: Duration::from_secs(30),
            max_keep: 20,
            max_age_days: 14,
        }
    }
}

/// Computes a stable 64-bit FNV-1a hash of the canonicalized document path so files sharing a
/// basename in different directories never collide in the autosave directory.
#[must_use]
pub fn canonical_path_hash(path: &Path) -> u64 {
    hash_path(&canonical_destination(path).to_string_lossy())
}

fn canonical_destination(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| {
        // Walk up to the nearest existing ancestor so paths in not-yet-created subdirectories
        // produce the exact same hash before and after directory/file creation.
        let mut tail: Vec<&std::ffi::OsStr> = Vec::new();
        let mut cur = path;
        while let Some(name) = cur.file_name() {
            tail.push(name);
            let parent = cur.parent().unwrap_or_else(|| Path::new(""));
            let probe = if parent.as_os_str().is_empty() {
                Path::new(".")
            } else {
                parent
            };
            if let Ok(mut resolved) = fs::canonicalize(probe) {
                for comp in tail.into_iter().rev() {
                    resolved.push(comp);
                }
                return resolved;
            }
            if parent.as_os_str().is_empty() || parent == cur {
                break;
            }
            cur = parent;
        }
        path.to_path_buf()
    })
}

fn hash_path(lossy: &str) -> u64 {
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

const SECOND_SUFFIX_BYTES: usize = ".second".len();

/// Returns a per-process/per-instance untitled autosave stem (`untitled.p<pid>-<seq>` or
/// `second_sub.second.p<pid>-<seq>`) so concurrent untitled windows never collide on `.AUTOSAVE.`
/// filenames or misclassify another window's snapshots on clean exit.
#[must_use]
pub fn untitled_instance_stem(is_second_sub: bool, seq: u64) -> String {
    untitled_instance_stem_for_pid(is_second_sub, std::process::id(), seq)
}

/// Pure helper backing [`untitled_instance_stem`] with an explicit PID for deterministic testing.
#[must_use]
pub fn untitled_instance_stem_for_pid(is_second_sub: bool, pid: u32, seq: u64) -> String {
    if is_second_sub {
        format!("second_sub.second.p{pid}-{seq}")
    } else {
        format!("untitled.p{pid}-{seq}")
    }
}

/// Returns a path-namespaced autosave stem (`<safe_stem>.<hash16>`) when `doc_path` is `Some`,
/// or `<safe_stem>` for unsaved/untitled documents, capped to `<= MAX_BASE_STEM_BYTES` (136 bytes)
/// so adding a secondary-instance suffix (`.p<pid>-<seq>`) stays within `MAX_STEM_BYTES` (160)
/// consistently across write, lock, and recovery discovery.
#[must_use]
pub fn namespaced_doc_stem(doc_path: Option<&Path>, fallback_stem: &str) -> String {
    match doc_path {
        Some(path) => {
            let base = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(fallback_stem);
            let safe = sanitize_stem_with_limit(base, MAX_BASE_STEM_BYTES - HASH_SUFFIX_BYTES);
            let hash = canonical_path_hash(path);
            format!("{safe}.{hash:016x}")
        }
        None => sanitize_stem_with_limit(fallback_stem, MAX_BASE_STEM_BYTES).into_owned(),
    }
}

/// Returns a path-namespaced autosave stem for a second subtitle (`<safe>.<hash16>.second` or
/// `<safe>.second`), preserving the `.second` marker within `MAX_BASE_STEM_BYTES`.
#[must_use]
pub fn namespaced_second_sub_stem(doc_path: Option<&Path>, fallback_stem: &str) -> String {
    if let Some(path) = doc_path {
        let base = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(fallback_stem);
        let safe = sanitize_stem_with_limit(
            base,
            MAX_BASE_STEM_BYTES - HASH_SUFFIX_BYTES - SECOND_SUFFIX_BYTES,
        );
        let hash = canonical_path_hash(path);
        format!("{safe}.{hash:016x}.second")
    } else {
        let safe =
            sanitize_stem_with_limit(fallback_stem, MAX_BASE_STEM_BYTES - SECOND_SUFFIX_BYTES);
        format!("{safe}.second")
    }
}

/// Formats a collision-free emergency panic dump filename, placing any `.second` suffix BEFORE
/// stem truncation, followed by `.p<pid>-<seq>-<unix_ms>-CRASH-RECOVERY.ass` (`Opus #7`).
#[must_use]
pub fn crash_recovery_filename(
    doc_path: Option<&Path>,
    fallback_stem: &str,
    is_second_sub: bool,
    pid: u32,
    seq: u64,
    unix_ms: u128,
) -> String {
    let stem = if is_second_sub {
        namespaced_second_sub_stem(doc_path, fallback_stem)
    } else {
        namespaced_doc_stem(doc_path, fallback_stem)
    };
    format!("{stem}.p{pid}-{seq}-{unix_ms}-CRASH-RECOVERY.ass")
}

/// Convenience wrapper over [`crash_recovery_filename`] using the current PID and an atomic
/// monotonic sequence number so multiple open documents/windows never collide within the same ms.
#[must_use]
pub fn next_crash_recovery_filename(
    doc_path: Option<&Path>,
    fallback_stem: &str,
    is_second_sub: bool,
    unix_ms: u128,
) -> String {
    let seq = INSTANCE_SEQ.fetch_add(1, Ordering::Relaxed);
    crash_recovery_filename(
        doc_path,
        fallback_stem,
        is_second_sub,
        std::process::id(),
        seq,
        unix_ms,
    )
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
    /// The writer is confirmed to have exited (or its PID was recycled).
    Stale,
    /// The on-disk bytes were read successfully but cannot represent a session owner.
    Corrupt,
    /// An unreadable marker or ambiguous process probe is not proof of a crash.
    Unknown,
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

#[inline]
#[cfg(windows)]
fn is_alive_from_windows_probe(
    probe: &std::io::Result<Option<u64>>,
    expected_start_time: Option<u64>,
) -> bool {
    match probe {
        Ok(actual) => actual
            .is_some_and(|actual| expected_start_time.is_none_or(|expected| expected == actual)),
        // `OpenProcess` returning `ERROR_ACCESS_DENIED` means a live protected/elevated process
        // owns this PID; never misclassify it as dead/stale.
        Err(err) if ffi::is_access_denied_err(err) => true,
        Err(_) => false,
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
            .args(["-p", &pid.to_string(), "-o", "stat="])
            .output()
            .is_ok_and(|out| {
                if !out.status.success() {
                    return false;
                }
                let stat = String::from_utf8_lossy(&out.stdout);
                let trimmed = stat.trim();
                !trimmed.is_empty() && !trimmed.starts_with('Z') && !trimmed.starts_with('X')
            })
    }
    #[cfg(windows)]
    {
        is_alive_from_windows_probe(&ffi::live_start_time(pid), expected_start_time)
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
            // Optional diagnostic timestamp; 0 if missing or malformed.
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
/// [`LockStatus::Stale`], [`LockStatus::Corrupt`], [`LockStatus::Unknown`], or [`LockStatus::Live`].
#[must_use]
pub fn inspect_lock_file(lock_path: &Path) -> LockStatus {
    lock_status(recovery_owner::read_marker(lock_path))
}

fn lock_status(marker: std::io::Result<recovery_owner::Marker>) -> LockStatus {
    use recovery_owner::Marker;
    match marker {
        Ok(Marker::Live(owner)) => LockStatus::Live {
            pid: owner.pid,
            start_time: owner.start_time,
        },
        Ok(Marker::Stale(_)) => LockStatus::Stale,
        Ok(Marker::Absent) => LockStatus::Absent,
        Ok(Marker::Corrupt) => LockStatus::Corrupt,
        Ok(Marker::Unknown) | Err(_) => LockStatus::Unknown,
    }
}

fn inspect_before_acquire(lock_path: &Path) -> LockStatus {
    let marker = recovery_owner::read_marker(lock_path);
    #[cfg(windows)]
    let mut marker = marker;
    // Windows virus scans, sync clients and editor saves may briefly deny sharing.
    // Valid/absent markers never pay a sleep; an exhausted read error stays Unknown.
    #[cfg(windows)]
    for millis in [5, 15, 30, 50] {
        if !marker
            .as_ref()
            .is_err_and(|err| is_transient_rename_lock(err) || err.raw_os_error() == Some(303))
        {
            break;
        }
        thread::sleep(Duration::from_millis(millis));
        marker = recovery_owner::read_marker(lock_path);
    }
    lock_status(marker)
}

/// Writes the current process's unified PID + start-time lock file atomically to `lock_path`.
///
/// # Errors
/// Returns an [`AutosaveError`] on I/O, permission, disk-full, or clock failures.
pub fn write_lock_file(lock_path: &Path) -> Result<LockOwner, AutosaveError> {
    let ts = timestamp_millis()?;
    let owner = LockOwner {
        pid: std::process::id(),
        start_time: current_process_start_time(),
        ts,
    };
    let mut marker = String::with_capacity(64);
    // Writing to a String is infallible.
    let _ = writeln!(marker, "pid={}", owner.pid);
    if let Some(st) = owner.start_time {
        let _ = writeln!(marker, "start_time={st}");
    }
    let _ = writeln!(marker, "ts={ts:013}");
    // Marker publication deliberately keeps the existing sync_all barrier on
    // the sibling temp file; reads, liveness probes and retries do not sync.
    write_atomic(lock_path, marker.as_bytes())?;
    Ok(owner)
}

/// Removes `lock_path` only for the matching owner. The process-wide sentinel
/// passes a zero timestamp; document locks must also match their original generation.
///
/// # Errors
/// Returns any underlying I/O error other than `NotFound`.
pub fn remove_lock_file_if_owned(lock_path: &Path, owner: &LockOwner) -> std::io::Result<()> {
    let content = match fs::read_to_string(lock_path) {
        Ok(c) => c,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let Some(on_disk) = recovery_owner::valid_marker_owner(&content) else {
        return Ok(());
    };
    if on_disk.pid != owner.pid
        || on_disk.start_time != owner.start_time
        || (owner.ts != 0 && on_disk.ts != owner.ts)
    {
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
    let _ = write_atomic_inner(dest, bytes, true, true, false)?;
    Ok(())
}

/// Fast crash-safe atomic write (temp file + atomic rename) without a blocking `FlushFileBuffers`
/// / `fsync` barrier, returning the post-rename file metadata for `DiskStamp` tracking.
/// Intended for interactive user saves (`Ctrl+S`) where rename atomicity protects against app
/// crashes while avoiding the 8-15 ms NTFS `FlushFileBuffers` stall.
///
/// # Errors
/// Returns an [`AutosaveError`] on permission, read-only target, disk-full, or I/O failures.
pub fn write_atomic_fast(dest: &Path, bytes: &[u8]) -> Result<fs::Metadata, AutosaveError> {
    write_atomic_with_durability(dest, bytes, false)
}

/// Crash-safe atomic write returning post-rename [`fs::Metadata`] with configurable `durability_sync`
/// (`FlushFileBuffers` / `sync_all` when `true`).
///
/// # Errors
/// Returns an [`AutosaveError`] on permission, read-only target, disk-full, or I/O failures.
pub fn write_atomic_with_durability(
    dest: &Path,
    bytes: &[u8],
    durability_sync: bool,
) -> Result<fs::Metadata, AutosaveError> {
    match write_atomic_inner(dest, bytes, true, durability_sync, true)? {
        Some(meta) => Ok(meta),
        None => fs::metadata(dest).map_err(|e| classify_io_err(dest.to_path_buf(), e)),
    }
}

#[inline]
fn is_transient_rename_lock(err: &std::io::Error) -> bool {
    if err.kind() == ErrorKind::PermissionDenied {
        return true;
    }
    // Windows: ERROR_ACCESS_DENIED (5), ERROR_SHARING_VIOLATION (32), ERROR_LOCK_VIOLATION (33).
    matches!(err.raw_os_error(), Some(5 | 32 | 33))
}

/// Atomically renames `temp_path` over `dest`, retrying transient Windows locking errors
/// (`ERROR_ACCESS_DENIED`, `ERROR_SHARING_VIOLATION`, `ERROR_LOCK_VIOLATION`) and falling back to
/// `ReplaceFileW` when replacing an existing destination on Windows.
///
/// # Errors
/// Returns the underlying `std::io::Error` if renaming and all fallbacks fail.
#[inline]
pub fn rename_replacing_with_retry(temp_path: &Path, dest: &Path) -> std::io::Result<()> {
    rename_with_retry(temp_path, dest)
}

#[inline]
fn rename_with_retry(temp_path: &Path, dest: &Path) -> std::io::Result<()> {
    match fs::rename(temp_path, dest) {
        Ok(()) => Ok(()),
        Err(first_err) if !is_transient_rename_lock(&first_err) => Err(first_err),
        Err(first_err) => rename_with_retry_slow(temp_path, dest, first_err),
    }
}

#[cold]
#[inline(never)]
fn rename_with_retry_slow(
    temp_path: &Path,
    dest: &Path,
    mut last_err: std::io::Error,
) -> std::io::Result<()> {
    const BACKOFF_MS: [u64; 6] = [5, 10, 20, 40, 80, 160];
    for &delay_ms in &BACKOFF_MS {
        thread::sleep(Duration::from_millis(delay_ms));
        match fs::rename(temp_path, dest) {
            Ok(()) => return Ok(()),
            Err(err) if !is_transient_rename_lock(&err) => return Err(err),
            Err(err) => last_err = err,
        }
    }
    #[cfg(windows)]
    if is_transient_rename_lock(&last_err) && fs::symlink_metadata(dest).is_ok() {
        match ffi::replace_file_fallback(dest, temp_path) {
            Ok(()) => return Ok(()),
            Err(repl_err) => {
                // If MoveFileExW returned generic ERROR_ACCESS_DENIED (5) while an external handle
                // lacks FILE_SHARE_DELETE, ReplaceFileW surfaces the underlying sharing violation.
                if !is_sharing_violation_io_error(&last_err)
                    && is_sharing_violation_io_error(&repl_err)
                {
                    last_err = repl_err;
                }
            }
        }
    }
    Err(last_err)
}

/// Controls whether atomic publication can replace a destination directory entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AtomicPublication {
    /// Use the existing replacement behaviour.
    Replace,
    /// The caller observed an absent destination and must not replace a newer publication.
    #[cfg(windows)]
    NoReplace,
}

impl AtomicPublication {
    /// Retain the existing non-Windows behaviour; on Windows preserve confirmed absence at rename.
    #[must_use]
    pub const fn from_checked_absence(confirmed_absent: bool) -> Self {
        #[cfg(windows)]
        if confirmed_absent {
            return Self::NoReplace;
        }
        let _ = confirmed_absent;
        Self::Replace
    }
}

/// Atomically writes and syncs the sibling temporary file, using the selected publication mode.
///
/// # Errors
/// Returns an I/O error, or `AutosaveError::DestinationAppeared` if no-replace publication lost.
pub fn write_atomic_with_publication(
    dest: &Path,
    bytes: &[u8],
    publication: AtomicPublication,
) -> Result<(), AutosaveError> {
    let _ = write_atomic_inner_with_guard(
        dest,
        bytes,
        matches!(publication, AtomicPublication::Replace),
        true,
        false,
        publication,
        || Ok::<(), AutosaveError>(()),
    )?;
    Ok(())
}

/// Atomically writes with the requested durability and returns the saved file metadata.
///
/// # Errors
/// Returns an I/O error, or `AutosaveError::DestinationAppeared` if no-replace publication lost.
pub fn write_atomic_metadata_with_publication(
    dest: &Path,
    bytes: &[u8],
    durability_sync: bool,
    publication: AtomicPublication,
) -> Result<fs::Metadata, AutosaveError> {
    match write_atomic_inner_with_guard(
        dest,
        bytes,
        matches!(publication, AtomicPublication::Replace),
        durability_sync,
        true,
        publication,
        || Ok::<(), AutosaveError>(()),
    )? {
        Some(meta) => Ok(meta),
        None => fs::metadata(dest).map_err(|err| classify_io_err(dest.to_path_buf(), err)),
    }
}

fn publish_atomic_temp(
    temp: &Path,
    dest: &Path,
    publication: AtomicPublication,
) -> Result<(), AutosaveError> {
    match publication {
        AtomicPublication::Replace => {
            rename_with_retry(temp, dest).map_err(|err| classify_io_err(dest.to_path_buf(), err))
        }
        #[cfg(windows)]
        AtomicPublication::NoReplace => ffi::rename_no_replace(temp, dest).map_err(|err| {
            let path = dest.to_path_buf();
            if ffi::is_destination_already_present(&err) {
                AutosaveError::DestinationAppeared { path, source: err }
            } else {
                classify_io_err(path, err)
            }
        }),
    }
}

fn write_atomic_inner(
    dest: &Path,
    bytes: &[u8],
    check_existing_dest: bool,
    durability_sync: bool,
    want_metadata: bool,
) -> Result<Option<fs::Metadata>, AutosaveError> {
    write_atomic_inner_with_guard(
        dest,
        bytes,
        check_existing_dest,
        durability_sync,
        want_metadata,
        AtomicPublication::Replace,
        || Ok(()),
    )
}

fn check_atomic_destination(dest: &Path) -> Result<(), AutosaveError> {
    // Fail fast if an existing target is a directory or marked read-only, using handle-free
    // `symlink_metadata` (`GetFileAttributesExW` on Windows) for non-symlink paths.
    if let Ok(sym_meta) = fs::symlink_metadata(dest) {
        let resolved = if sym_meta.file_type().is_symlink() {
            fs::metadata(dest).ok()
        } else {
            Some(sym_meta)
        };
        if let Some(meta) = resolved {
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
    Ok(())
}

fn write_atomic_inner_with_guard<G, E>(
    dest: &Path,
    bytes: &[u8],
    check_existing_dest: bool,
    durability_sync: bool,
    want_metadata: bool,
    publication: AtomicPublication,
    reserve_for_publish: impl FnOnce() -> Result<G, E>,
) -> Result<Option<fs::Metadata>, E>
where
    E: From<AutosaveError>,
{
    let parent = match dest.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };

    if check_existing_dest {
        check_atomic_destination(dest)?;
    }

    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let file_name: Cow<'_, str> = dest
        .file_name()
        .map_or(Cow::Borrowed("file"), |n| n.to_string_lossy());
    // Cap temp-file prefix length so valid filenames near the 255-byte FS limit never fail with ENAMETOOLONG.
    let short_name = if file_name.len() > 160 {
        let mut cut = 64.min(file_name.len());
        while cut > 0 && !file_name.is_char_boundary(cut) {
            cut -= 1;
        }
        &file_name[..cut]
    } else {
        file_name.as_ref()
    };
    let mut temp_name = String::with_capacity(short_name.len() + 32);
    temp_name.push('.');
    temp_name.push_str(short_name);
    let _ = write!(temp_name, ".tmp-{pid}-{seq}");
    let temp_path = parent.join(&temp_name);

    let mut owns_temp = false;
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
        owns_temp = true;
        f.write_all(bytes)?;
        if durability_sync {
            #[cfg(unix)]
            f.sync_data()?;
            #[cfg(not(unix))]
            f.sync_all()?;
        }
        drop(f);
        Ok(())
    })();

    if let Err(err) = write_res {
        if owns_temp {
            let _ = fs::remove_file(&temp_path);
        }
        return Err(classify_io_err(temp_path, err).into());
    }

    // Only Export takes a late destination reservation here. Save's caller keeps its existing guard.
    let _publish_guard = match reserve_for_publish() {
        Ok(guard) => guard,
        Err(err) => {
            let _ = fs::remove_file(&temp_path);
            return Err(err);
        }
    };

    if let Err(err) = publish_atomic_temp(&temp_path, dest, publication) {
        // Best-effort cleanup of our temp file before returning the primary rename error.
        let _ = fs::remove_file(&temp_path);
        return Err(err.into());
    }

    // Sync parent directory entry so the atomic rename survives power loss on POSIX filesystems.
    #[cfg(unix)]
    if durability_sync && let Ok(dir) = fs::File::open(parent) {
        let _ = dir.sync_all();
    }

    if want_metadata {
        let meta = fs::metadata(dest).map_err(|e| classify_io_err(dest.to_path_buf(), e))?;
        Ok(Some(meta))
    } else {
        Ok(None)
    }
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
    if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
        return Err(AutosaveError::Cancelled);
    }
    let max_len = if has_instance_suffix(doc_stem) {
        MAX_STEM_BYTES
    } else {
        MAX_BASE_STEM_BYTES
    };
    let safe_stem = sanitize_stem_with_limit(doc_stem, max_len);
    let ts = timestamp_millis()?;
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut file_name = String::with_capacity(safe_stem.len() + 38);
    file_name.push_str(&safe_stem);
    let _ = write!(file_name, ".AUTOSAVE.{ts:013}-{seq:08}.ass");
    let target = autosave_dir.join(&file_name);

    let _ = write_atomic_inner(&target, bytes, false, true, false)?;
    prune_old_autosaves(autosave_dir, &safe_stem, max_keep.max(1), Some(&target))?;
    Ok(target)
}

fn autobackup_extension(saved_file: &Path) -> Cow<'_, str> {
    let Some(ext) = saved_file.extension().and_then(|e| e.to_str()) else {
        return Cow::Borrowed("ass");
    };
    if !ext.is_empty()
        && ext.len() <= 16
        && ext
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        Cow::Borrowed(ext)
    } else {
        Cow::Borrowed("ass")
    }
}

fn read_file_sequential(path: &Path) -> std::io::Result<Vec<u8>> {
    #[cfg(windows)]
    {
        use std::io::Read as _;
        use std::os::windows::fs::OpenOptionsExt as _;
        const FILE_FLAG_SEQUENTIAL_SCAN: u32 = 0x0800_0000;
        let mut f = OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_SEQUENTIAL_SCAN)
            .open(path)?;
        let cap = f
            .metadata()
            .ok()
            .and_then(|m| usize::try_from(m.len()).ok())
            .unwrap_or(0);
        let mut buf = Vec::with_capacity(cap);
        f.read_to_end(&mut buf)?;
        Ok(buf)
    }
    #[cfg(not(windows))]
    {
        fs::read(path)
    }
}

/// Creates an Aegisub-style `<stem>.ORIGINAL.<ext>` autobackup of `saved_file` inside `backup_dir`.
///
/// Copies the existing `saved_file` before an overwrite save so the original version is preserved.
///
/// # Errors
/// Returns an [`AutosaveError`] on I/O, permission, disk-full, or worker failures.
pub fn create_autobackup(saved_file: &Path, backup_dir: &Path) -> Result<PathBuf, AutosaveError> {
    let bytes = read_file_sequential(saved_file)
        .map_err(|e| classify_io_err(saved_file.to_path_buf(), e))?;
    let stem = saved_file
        .file_stem()
        .map_or(Cow::Borrowed("untitled"), std::ffi::OsStr::to_string_lossy);
    let safe_stem = sanitize_stem_with_limit(&stem, MAX_BASE_STEM_BYTES);
    let ext = autobackup_extension(saved_file);
    let dest = backup_dir.join(format!("{safe_stem}.ORIGINAL.{ext}"));
    write_atomic(&dest, &bytes)?;
    Ok(dest)
}

/// Creates a path-namespaced `<stem>.<hash16>.ORIGINAL.<ext>` autobackup of `saved_file` inside
/// `backup_dir` if one does not already exist (never clobbering an existing non-empty original
/// backup or colliding across directories that share a basename).
///
/// # Errors
/// Returns an [`AutosaveError`] on I/O, permission, disk-full, or worker failures.
pub fn create_autobackup_namespaced(
    saved_file: &Path,
    backup_dir: &Path,
) -> Result<PathBuf, AutosaveError> {
    // write_atomic already creates missing parent directories. Most saves only need
    // to check an existing .ORIGINAL, not attempt to recreate its directory.
    let stem = namespaced_doc_stem(Some(saved_file), "untitled");
    let ext = autobackup_extension(saved_file);
    let dest = backup_dir.join(format!("{stem}.ORIGINAL.{ext}"));
    if let Ok(sym_meta) = fs::symlink_metadata(&dest) {
        let meta = if sym_meta.file_type().is_symlink() {
            fs::metadata(&dest).ok()
        } else {
            Some(sym_meta)
        };
        if let Some(meta) = meta
            && meta.is_file()
            && meta.len() > 0
        {
            return Ok(dest);
        }
    }
    let bytes = read_file_sequential(saved_file)
        .map_err(|e| classify_io_err(saved_file.to_path_buf(), e))?;
    write_atomic(&dest, &bytes)?;
    Ok(dest)
}

#[cfg(windows)]
fn windows_save_key(dest: &Path) -> u64 {
    let Some(leaf) = dest.file_name() else {
        return canonical_path_hash(dest);
    };
    // Lock the directory entry, not a replaceable file handle: during atomic replacement
    // canonicalizing the old handle can return a unique NTFS deletion path instead.
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    windows_save_key_in_parent(dest, canonical_destination(parent), leaf)
}

#[cfg(windows)]
fn windows_save_key_in_parent(dest: &Path, mut path: PathBuf, leaf: &std::ffi::OsStr) -> u64 {
    // An existing DOS short name may alias a long filename. Never accept a name relocated
    // to the deletion directory, even when the destination contains a tilde.
    if leaf.as_encoded_bytes().contains(&b'~')
        && let Ok(long) = fs::canonicalize(dest)
        && long.parent() == Some(&path)
    {
        path = long;
    } else {
        path.push(leaf);
    }
    // Windows normalizes trailing dots and spaces and folds non-ASCII case, even before
    // Save As publishes a new file. Keep persisted recovery/backup hashes unchanged.
    let spelling = path.to_string_lossy();
    let spelling = spelling.trim_end_matches(['.', ' ']);
    if spelling.is_ascii() {
        hash_path(spelling)
    } else {
        hash_path(&spelling.to_uppercase())
    }
}

// Match the established Windows save-lock identity without adding it to persisted
// autosave names. Paths that name different replaceable directory entries stay distinct.
#[must_use]
pub fn same_save_destination(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }
    #[cfg(windows)]
    {
        windows_save_key(left) == windows_save_key(right)
    }
    #[cfg(not(windows))]
    {
        canonical_path_hash(left) == canonical_path_hash(right)
    }
}

fn save_lock_path(dir: &Path, dest: &Path) -> PathBuf {
    #[cfg(windows)]
    let key = windows_save_key(dest);
    #[cfg(not(windows))]
    let key = canonical_path_hash(dest);
    dir.join(format!("{key:016x}.save.lock"))
}

/// Exclusive write lock for one normalized destination. The kind of lock determines which
/// directory holds the marker and how the owning handle releases it.
pub struct SaveLockGuard {
    #[cfg_attr(
        windows,
        expect(dead_code, reason = "closing the handle releases the lock")
    )]
    file: fs::File,
    #[cfg(not(windows))]
    path: PathBuf,
}

fn open_save_lock_file(lock_path: &Path) -> std::io::Result<fs::File> {
    let mut opts = fs::File::options();
    opts.read(true).write(true).create(true).truncate(false);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_DELETE_ON_CLOSE, FILE_FLAG_OPEN_REPARSE_POINT,
        };
        // One exclusive Windows handle owns both the claim and its cleanup. A separate
        // close-then-delete races the next saver, including in a different process. Do not
        // follow a reparse point when opening a marker for automatic deletion.
        opts.share_mode(0)
            .custom_flags(FILE_FLAG_DELETE_ON_CLOSE | FILE_FLAG_OPEN_REPARSE_POINT);
    }
    opts.open(lock_path)
}

#[cfg(unix)]
fn same_lock_inode(file: &fs::File, lock_path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    let Ok(f_meta) = file.metadata() else {
        return false;
    };
    let Ok(p_meta) = fs::symlink_metadata(lock_path) else {
        return false;
    };
    f_meta.dev() == p_meta.dev() && f_meta.ino() == p_meta.ino()
}

#[inline]
fn is_windows_lock_contention(err: &std::io::Error) -> bool {
    // Windows: ERROR_SHARING_VIOLATION (32), ERROR_LOCK_VIOLATION (33), ERROR_DELETE_PENDING (303).
    cfg!(windows) && matches!(err.raw_os_error(), Some(32 | 33 | 303))
}

#[cfg(windows)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum SaveLockAccess {
    DeletePending,
    AmbiguousDenial,
    Denied,
}

#[cfg(windows)]
fn save_lock_access(err: &std::io::Error, path: &Path) -> SaveLockAccess {
    use std::os::windows::fs::OpenOptionsExt as _;
    if err.raw_os_error() == Some(303) {
        return SaveLockAccess::DeletePending;
    }
    match fs::symlink_metadata(path) {
        Ok(m) if !m.is_file() || m.permissions().readonly() => SaveLockAccess::Denied,
        // A writable marker whose zero-access/full-sharing open is denied is consistent
        // with pending deletion. Otherwise the old marker may already have gone away.
        Ok(_)
            if OpenOptions::new()
                .access_mode(0)
                .open(path)
                .is_err_and(|e| matches!(e.raw_os_error(), Some(5 | 303))) =>
        {
            SaveLockAccess::DeletePending
        }
        _ => SaveLockAccess::AmbiguousDenial,
    }
}

#[cfg(windows)]
struct SaveLockOpenRetry {
    started: Option<Instant>,
    delay: Duration,
    saw_pending: bool,
}

#[cfg(windows)]
impl SaveLockOpenRetry {
    const fn new() -> Self {
        Self {
            started: None,
            delay: Duration::from_millis(1),
            saw_pending: false,
        }
    }

    fn next_wait(
        &mut self,
        observed_at: Instant,
        access: SaveLockAccess,
        path: &Path,
        source: std::io::Error,
    ) -> Result<Duration, AutosaveError> {
        if access == SaveLockAccess::Denied {
            return Err(classify_io_err(path.to_path_buf(), source));
        }
        self.saw_pending |= access == SaveLockAccess::DeletePending;
        let budget = if self.saw_pending {
            SAVE_LOCK_DELETE_PENDING_BUDGET
        } else {
            SAVE_LOCK_AMBIGUOUS_DENIAL_BUDGET
        };
        // Different opens/probes may see different generations of the marker. One
        // monotonic deadline covers the entire sequence rather than restarting on each denial.
        let elapsed =
            observed_at.saturating_duration_since(*self.started.get_or_insert(observed_at));
        let remaining = budget.saturating_sub(elapsed);
        if remaining.is_zero() {
            return Err(if access == SaveLockAccess::DeletePending {
                AutosaveError::SaveLockBusy {
                    path: path.to_path_buf(),
                    source,
                }
            } else {
                classify_io_err(path.to_path_buf(), source)
            });
        }
        let wait = self.delay.min(remaining);
        self.delay = (self.delay * 2).min(Duration::from_millis(32));
        Ok(wait)
    }
}

impl SaveLockGuard {
    /// Reserve a manual Save/Save As/Export destination beside that file, independent of
    /// the profile's autosave configuration. Only the handle that created the adjacent marker
    /// may delete it; an existing ordinary file or foreign marker is never opened for deletion.
    ///
    /// # Errors
    /// Returns an I/O error if the destination directory cannot be resolved or the marker
    /// cannot be securely created. A slot held by another saver returns Ok(None).
    pub fn try_acquire_destination(dest: &Path) -> Result<Option<Self>, AutosaveError> {
        let Some(leaf) = dest.file_name() else {
            return Err(classify_io_err(
                dest.to_path_buf(),
                std::io::Error::new(ErrorKind::InvalidInput, "save destination has no file name"),
            ));
        };
        let parent = dest
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let canonical_parent = match fs::canonicalize(parent) {
            Err(err) if err.kind() == ErrorKind::NotFound => {
                fs::create_dir_all(parent)
                    .map_err(|err| classify_io_err(parent.to_path_buf(), err))?;
                fs::canonicalize(parent)
            }
            result => result,
        }
        .map_err(|err| classify_io_err(parent.to_path_buf(), err))?;
        #[cfg(windows)]
        let key = windows_save_key_in_parent(dest, canonical_parent.clone(), leaf);
        #[cfg(not(windows))]
        let key = hash_path(&canonical_parent.join(leaf).to_string_lossy());
        let path = canonical_parent.join(format!("{key:016x}.save.lock"));

        let mut options = fs::OpenOptions::new();
        options.read(true).write(true).create_new(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt as _;
            use windows_sys::Win32::Storage::FileSystem::{
                FILE_FLAG_DELETE_ON_CLOSE, FILE_FLAG_OPEN_REPARSE_POINT,
            };
            options
                .share_mode(0)
                .custom_flags(FILE_FLAG_DELETE_ON_CLOSE | FILE_FLAG_OPEN_REPARSE_POINT);
        }
        match options.open(&path) {
            Ok(file) => Ok(Some(Self {
                file,
                #[cfg(not(windows))]
                path,
            })),
            Err(err)
                if err.kind() == ErrorKind::AlreadyExists || is_windows_lock_contention(&err) =>
            {
                Ok(None)
            }
            // Windows sometimes reports ERROR_ACCESS_DENIED against a delete-pending slot.
            // Do not touch that slot. A definite permission failure is still reported as I/O.
            Err(err)
                if cfg!(windows)
                    && err.kind() == ErrorKind::PermissionDenied
                    && fs::symlink_metadata(&path).is_ok() =>
            {
                Ok(None)
            }
            Err(err) => Err(classify_io_err(path, err)),
        }
    }

    /// Attempts to acquire the non-blocking exclusive `.save.lock` file for `dest` inside
    /// `autosave_dir`. Returns `Ok(None)` when another active saver holds the lock.
    ///
    /// A sharing violation returns immediately. A previous lock left delete-pending by an
    /// external handle is retried with bounded backoff for up to one second. Ambiguous Windows
    /// access failures without signs of pending deletion use a shorter retry budget.
    ///
    /// # Errors
    /// Returns [`AutosaveError::SaveLockBusy`] when the old lock file stays delete-pending past the
    /// retry budget, [`AutosaveError::ReadOnlyTarget`] when the lock file is read-only or denied,
    /// or another [`AutosaveError`] on a real I/O error.
    pub fn try_acquire(autosave_dir: &Path, dest: &Path) -> Result<Option<Self>, AutosaveError> {
        if !autosave_dir.is_dir() {
            fs::create_dir_all(autosave_dir)
                .map_err(|e| classify_io_err(autosave_dir.to_path_buf(), e))?;
        }
        let path = save_lock_path(autosave_dir, dest);
        Ok(acquire_save_lock_file(&path)?.map(|file| Self {
            file,
            #[cfg(not(windows))]
            path,
        }))
    }
}

fn acquire_save_lock_file(lock_path: &Path) -> Result<Option<fs::File>, AutosaveError> {
    #[cfg(windows)]
    let mut retry = SaveLockOpenRetry::new();
    #[cfg(unix)]
    let mut stale = 0;
    loop {
        let file = match open_save_lock_file(lock_path) {
            Ok(file) => file,
            #[cfg(windows)]
            Err(e) if ffi::is_access_denied_err(&e) || e.raw_os_error() == Some(303) => {
                let observed_at = Instant::now();
                let access = save_lock_access(&e, lock_path);
                thread::sleep(retry.next_wait(observed_at, access, lock_path, e)?);
                continue;
            }
            Err(e) if is_windows_lock_contention(&e) => return Ok(None),
            Err(e) => return Err(classify_io_err(lock_path.to_path_buf(), e)),
        };
        match file.try_lock() {
            Ok(()) => {
                #[cfg(unix)]
                if !same_lock_inode(&file, lock_path) {
                    stale += 1;
                    if stale >= 8 {
                        return Ok(None);
                    }
                    continue;
                }
                return Ok(Some(file));
            }
            Err(fs::TryLockError::WouldBlock) => return Ok(None),
            Err(fs::TryLockError::Error(e)) if is_windows_lock_contention(&e) => return Ok(None),
            Err(fs::TryLockError::Error(e)) => {
                return Err(classify_io_err(lock_path.to_path_buf(), e));
            }
        }
    }
}

#[cfg(not(windows))]
impl Drop for SaveLockGuard {
    fn drop(&mut self) {
        // Unlink only the inode we own, before releasing its lock. A contender that already
        // opened the unlinked inode rechecks its identity after locking and retries.
        #[cfg(unix)]
        if !same_lock_inode(&self.file, &self.path) {
            return;
        }
        let _ = fs::remove_file(&self.path);
    }
}

/// Active session lock marker (`<stem>.session.lock`) recording PID + process start time to
/// distinguish live instances from crashed/stale locks and isolate multi-instance autosaves.
pub struct SessionLock {
    lock_path: PathBuf,
    owner: Option<LockOwner>,
    secondary: Option<(PathBuf, LockOwner)>,
    other_live_pid: Option<u32>,
    had_stale_lock: bool,
    recovery_warnings: Vec<String>,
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
    /// - If the marker is malformed, preserves it as evidence and isolates the new writer from
    ///   recover-only snapshots. Inaccessible markers are left untouched, never guessed stale.
    ///
    /// # Errors
    /// Returns an [`AutosaveError`] on I/O, permission, disk-full, or clock failures.
    pub fn acquire(autosave_dir: &Path, doc_stem: &str) -> Result<(Self, bool), AutosaveError> {
        if !autosave_dir.is_dir() {
            fs::create_dir_all(autosave_dir)
                .map_err(|e| classify_io_err(autosave_dir.to_path_buf(), e))?;
        }
        let safe_stem = sanitize_stem_with_limit(doc_stem, MAX_BASE_STEM_BYTES);
        let lock_path = autosave_dir.join(format!("{safe_stem}.session.lock"));

        // Serialize check, secondary scan, and marker publish across concurrent processes.
        let _guard = lock_session_guard(&lock_path)?;

        let mut scan = inspect_secondary_markers(autosave_dir, &safe_stem)?;
        // The base guard serializes app publishers. An absent marker observed
        // in this complete scan does not need an extra failing File::open.
        let status = if scan.primary == PrimaryMarker::Possible {
            inspect_before_acquire(&lock_path)
        } else {
            LockStatus::Absent
        };
        let primary_live_pid = match status {
            LockStatus::Live { pid, .. } => Some(pid),
            LockStatus::Stale => {
                scan.had_stale = true;
                None
            }
            LockStatus::Corrupt | LockStatus::Unknown => {
                scan.note_unconfirmed(autosave_dir, &safe_stem, &lock_path, &status);
                None
            }
            LockStatus::Absent => None,
        };
        let live_pid = primary_live_pid.or(scan.live_pid);
        // A confirmed live sibling defers ordinary stale takeover. Actual
        // quarantine is different: its recover-only snapshots can be offered.
        let had_stale_lock = scan.had_corrupt || (live_pid.is_none() && scan.had_stale);
        let (owner, secondary, autosave_stem) = if live_pid.is_some() || scan.isolate {
            // A recovered primary with a quarantine note must never reuse that old stem.
            let cur_pid = std::process::id();
            let stem = loop {
                let seq = INSTANCE_SEQ.fetch_add(1, Ordering::Relaxed);
                let stem = format!("{safe_stem}.p{cur_pid}-{seq}");
                if !scan
                    .reserved
                    .keys()
                    .any(|s| recovery_owner::stems_eq(s, &stem))
                {
                    break stem;
                }
            };
            let path = autosave_dir.join(format!("{stem}.session.lock"));
            let owner = write_lock_file(&path)?;
            (None, Some((path, owner)), stem)
        } else {
            (
                Some(write_lock_file(&lock_path)?),
                None,
                safe_stem.into_owned(),
            )
        };
        Ok((
            Self {
                lock_path,
                owner,
                secondary,
                other_live_pid: live_pid,
                had_stale_lock,
                recovery_warnings: scan.warnings,
                autosave_stem,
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

    /// Notes about malformed or inaccessible markers (no error is hidden by fallback).
    #[must_use]
    pub fn recovery_warnings(&self) -> &[String] {
        &self.recovery_warnings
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
        let _guard = match lock_session_guard(&self.lock_path) {
            Ok(guard) => guard,
            Err(err) => {
                eprintln!("autosave: could not guard session lock cleanup: {err}");
                return;
            }
        };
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

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum PrimaryMarker {
    #[default]
    NotListed,
    Possible,
}

#[derive(Default)]
struct SessionMarkerScan {
    live_pid: Option<u32>,
    primary: PrimaryMarker,
    had_stale: bool,
    had_corrupt: bool,
    isolate: bool,
    // A raw stem can have many versions but only needs one reservation.
    // The flag distinguishes retained modern autosaves from lock-only/panic names.
    reserved: HashMap<String, bool>,
    warnings: Vec<String>,
}

impl SessionMarkerScan {
    fn reserve(&mut self, stem: &str, has_modern_autosave: bool) {
        if let Some(present) = self.reserved.get_mut(stem) {
            *present |= has_modern_autosave;
        } else {
            self.reserved.insert(stem.to_owned(), has_modern_autosave);
        }
    }

    fn note_unconfirmed(&mut self, dir: &Path, stem: &str, path: &Path, status: &LockStatus) {
        self.isolate = true;
        if *status == LockStatus::Corrupt {
            self.had_corrupt = true;
            match recovery_owner::quarantine_corrupt_marker(dir, stem) {
                Ok(evidence) => self.warnings.push(format!(
                    "malformed session marker was preserved as {}",
                    evidence.display()
                )),
                Err(e) => self.warnings.push(format!(
                    "could not quarantine malformed session marker: {e}"
                )),
            }
        } else {
            self.warnings.push(format!(
                "could not confirm owner of {}; its snapshots are protected",
                path.display()
            ));
        }
    }
}

fn inspect_secondary_markers(dir: &Path, stem: &str) -> Result<SessionMarkerScan, AutosaveError> {
    let mut scan = SessionMarkerScan::default();
    let mut stale_markers = Vec::new();
    for entry in fs::read_dir(dir).map_err(|e| classify_io_err(dir.to_path_buf(), e))? {
        let entry = entry.map_err(|e| classify_io_err(dir.to_path_buf(), e))?;
        let fname = entry.file_name();

        if has_session_marker_suffix(&fname) {
            if scan.primary == PrimaryMarker::NotListed && may_name_session_marker(&fname, stem) {
                scan.primary = PrimaryMarker::Possible;
            }
            let Some(raw) = fname
                .to_str()
                .and_then(|name| secondary_marker_stem(name, stem))
            else {
                continue;
            };
            let path = entry.path();
            scan.reserve(raw, false);
            match inspect_before_acquire(&path) {
                LockStatus::Live { pid, .. } => {
                    scan.live_pid.get_or_insert(pid);
                }
                LockStatus::Stale => {
                    scan.had_stale = true;
                    stale_markers.push(path);
                }
                status @ (LockStatus::Corrupt | LockStatus::Unknown) => {
                    scan.note_unconfirmed(dir, raw, &path, &status);
                }
                LockStatus::Absent => {}
            }
            continue;
        }

        let Some(name) = fname.to_str() else {
            continue;
        };
        if let Some(quarantined) = recovery_owner::quarantined_stem(name) {
            if recovery_owner::stems_eq(quarantined, stem) {
                scan.isolate = true;
                scan.had_corrupt = true;
                scan.reserve(quarantined, false);
            } else if quarantined.rsplit_once(".p").is_some_and(|(base, tag)| {
                recovery_owner::stems_eq(base, stem) && is_instance_tag(tag)
            }) {
                scan.had_corrupt = true;
                scan.reserve(quarantined, false);
            }
        } else if name.contains(".p")
            && let Some((raw, base, pid, _)) = parse_autosave_or_recovery_parts(name)
            && pid.is_some()
            && recovery_owner::stems_eq(base, stem)
        {
            // Stale-marker retention has always required the exact modern
            // raw-stem prefix; panic dumps still reserve their name but are
            // not promoted to count-based autosaves.
            let modern = name
                .strip_prefix(raw)
                .and_then(|rest| rest.as_bytes().get(..b".AUTOSAVE.".len()))
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b".AUTOSAVE."));
            scan.reserve(raw, modern);
        }
    }
    // Reuse the same stem reservations instead of retaining each autosave's
    // full filename and running another snapshot lookup for every stale marker.
    for path in stale_markers {
        let has_autosave = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_suffix(".session.lock"))
            .and_then(|raw| scan.reserved.get(raw))
            .copied()
            .unwrap_or(false);
        if !has_autosave {
            // Best-effort orphan cleanup; must not block lock acquisition if already removed.
            let _ = fs::remove_file(path);
        }
    }
    Ok(scan)
}

fn session_marker_name(name: &str) -> Option<&str> {
    const SUFFIX: &str = ".session.lock";
    let (stem, suffix) = name.split_at_checked(name.len().checked_sub(SUFFIX.len())?)?;
    suffix.eq_ignore_ascii_case(SUFFIX).then_some(stem)
}

fn has_session_marker_suffix(name: &std::ffi::OsStr) -> bool {
    const SUFFIX: &[u8] = b".session.lock";
    let raw = name.as_encoded_bytes();
    raw.get(raw.len().saturating_sub(SUFFIX.len())..)
        .is_some_and(|suffix| suffix.eq_ignore_ascii_case(SUFFIX))
}

fn may_name_session_marker(name: &std::ffi::OsStr, stem: &str) -> bool {
    name.to_str()
        .and_then(session_marker_name)
        .is_none_or(|candidate| {
            // For non-ASCII case equivalence defer to Windows' actual lookup.
            recovery_owner::stems_eq(candidate, stem)
                || (cfg!(windows) && (!candidate.is_ascii() || !stem.is_ascii()))
        })
}

fn secondary_marker_stem<'a>(name: &'a str, stem: &str) -> Option<&'a str> {
    let raw = name.strip_suffix(".session.lock")?;
    let (base, tag) = raw.rsplit_once(".p")?;
    (recovery_owner::stems_eq(base, stem) && is_instance_tag(tag)).then_some(raw)
}

fn is_secondary_marker(name: &str, stem: &str) -> bool {
    secondary_marker_stem(name, stem).is_some()
}

fn is_session_sentinel_filename(name: &str) -> bool {
    if name.eq_ignore_ascii_case(".hlouis_session.lock") {
        return true;
    }
    let Some(rest) = name.strip_prefix(".hlouis_session.p") else {
        return false;
    };
    let Some(dot) = rest.rfind('.') else {
        return false;
    };
    let (pid_s, ext) = (&rest[..dot], &rest[dot..]);
    !pid_s.is_empty()
        && pid_s.bytes().all(|b| b.is_ascii_digit())
        && ext.eq_ignore_ascii_case(".lock")
}

/// Candidate autosave file discovered for crash recovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryCandidate {
    pub path: PathBuf,
    pub modified: SystemTime,
}

/// Session-lock lookups for one read-only orphan recovery scan.
///
/// Secondary markers are indexed once, and each requested stem is classified once.
/// This short-lived result is not an ownership check for any later write or discard.
#[derive(Debug)]
pub struct RecoveryLockIndex {
    autosave_dir: PathBuf,
    secondary: HashMap<String, Vec<PathBuf>>,
    classified: HashMap<String, LockStatus>,
    markers: HashMap<String, recovery_owner::Marker>,
    quarantined: Vec<String>,
    sentinel_paths: Vec<PathBuf>,
    dir_missing: bool,
    incomplete: bool,
    has_markers: bool,
    listed_markers: Option<HashSet<String>>,
    process_probes: HashMap<(u32, Option<u64>), Result<bool, ErrorKind>>,
    warnings: Vec<String>,
}

impl RecoveryLockIndex {
    /// Indexes secondary session markers without reading any autosave payloads.
    ///
    /// # Errors
    /// Returns an I/O error when the directory exists but cannot be read.
    pub fn scan(autosave_dir: &Path) -> Result<Self, AutosaveError> {
        Self::scan_entries(autosave_dir, false, |_, _| {})
    }

    /// Collects eligible snapshot script entries and indexes lock markers using the same directory
    /// enumeration. Names from the enumeration are reused instead of allocating them again for
    /// each script, and non-snapshot `.ass` files or dotfiles are pre-filtered before collection.
    /// This optimized index is for a read-only listing; Discard must recheck fresh ownership.
    ///
    /// # Errors
    /// Returns an I/O error when the directory exists but cannot be read.
    pub fn scan_with_script_entries(
        autosave_dir: &Path,
    ) -> Result<(Self, Vec<(fs::DirEntry, std::ffi::OsString)>), AutosaveError> {
        let mut scripts = Vec::new();
        let index = Self::scan_entries(autosave_dir, true, |entry, name| {
            scripts.push((entry, name));
        })?;
        Ok((index, scripts))
    }

    fn scan_entries(
        autosave_dir: &Path,
        include_listing: bool,
        mut visit_script: impl FnMut(fs::DirEntry, std::ffi::OsString),
    ) -> Result<Self, AutosaveError> {
        let mut index = Self {
            autosave_dir: autosave_dir.to_path_buf(),
            secondary: HashMap::new(),
            classified: HashMap::new(),
            markers: HashMap::new(),
            quarantined: Vec::new(),
            sentinel_paths: Vec::new(),
            dir_missing: false,
            incomplete: false,
            has_markers: false,
            listed_markers: include_listing.then(HashSet::new),
            process_probes: HashMap::new(),
            warnings: Vec::new(),
        };
        let entries = match fs::read_dir(autosave_dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                index.dir_missing = true;
                return Ok(index);
            }
            Err(e) => return Err(classify_io_err(autosave_dir.to_path_buf(), e)),
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) => {
                    index.incomplete = true;
                    index.warnings.push(format!(
                        "could not read recovery lock directory entry ({e})"
                    ));
                    continue;
                }
            };
            let file_name = entry.file_name();
            let bytes = file_name.as_encoded_bytes();
            if bytes
                .last_chunk::<4>()
                .is_some_and(|ext| ext.eq_ignore_ascii_case(b".ass"))
            {
                if include_listing
                    && bytes.first() != Some(&b'.')
                    && file_name
                        .to_str()
                        .is_some_and(policy::is_autosave_or_crash_recovery_filename)
                {
                    visit_script(entry, file_name);
                }
                continue;
            }
            let Some(name) = file_name.to_str() else {
                continue;
            };
            if is_session_sentinel_filename(name) {
                index.sentinel_paths.push(entry.path());
                continue;
            }
            if let Some(stem) = recovery_owner::quarantined_stem(name) {
                index.quarantined.push(stem.to_owned());
                continue;
            }
            let Some(stem) = session_marker_name(name) else {
                continue;
            };
            index.has_markers = true;
            if let Some(listed) = &mut index.listed_markers {
                listed.insert(recovery_owner::marker_stem_key(stem).into_owned());
            }
            let Some((stem, tag)) = stem.rsplit_once(".p") else {
                continue;
            };
            if is_instance_tag(tag) {
                index
                    .secondary
                    .entry(stem.to_owned())
                    .or_default()
                    .push(entry.path());
            }
        }
        Ok(index)
    }

    /// Directory path this lock index was scanned from.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.autosave_dir
    }

    /// Returns `true` if the target directory did not exist when scanned.
    #[must_use]
    pub const fn dir_missing(&self) -> bool {
        self.dir_missing
    }

    /// Returns `true` if any `.hlouis_session*.lock` sentinel discovered during this directory
    /// scan belongs to a confirmed-dead process (`LockStatus::Stale`), without re-walking the
    /// directory.
    #[must_use]
    pub fn has_stale_session_sentinel(&self) -> bool {
        self.sentinel_paths
            .iter()
            .any(|path| matches!(inspect_lock_file(path), LockStatus::Stale))
    }

    /// Non-fatal directory entry errors from the index pass.
    #[must_use]
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// Returns the primary/secondary lock status for a stem, with a live owner taking precedence.
    pub fn status_for_stem(&mut self, doc_stem: &str) -> LockStatus {
        self.status_for_stem_with(doc_stem, inspect_lock_file)
    }

    fn status_for_stem_with(
        &mut self,
        doc_stem: &str,
        mut inspect: impl FnMut(&Path) -> LockStatus,
    ) -> LockStatus {
        let stem = sanitize_stem_with_limit(doc_stem, MAX_BASE_STEM_BYTES);
        if let Some(status) = self.classified.get(stem.as_ref()) {
            return status.clone();
        }
        // Preserve the direct primary lookup (including the filesystem's case handling).
        let primary = self.autosave_dir.join(format!("{stem}.session.lock"));
        let secondary = self.secondary.get(stem.as_ref()).into_iter().flatten();
        let mut status = LockStatus::Absent;
        for path in std::iter::once(&primary).chain(secondary) {
            match inspect(path) {
                live @ LockStatus::Live { .. } => {
                    status = live;
                    break;
                }
                LockStatus::Unknown | LockStatus::Corrupt => status = LockStatus::Unknown,
                LockStatus::Stale if status == LockStatus::Absent => status = LockStatus::Stale,
                LockStatus::Stale | LockStatus::Absent => {}
            }
        }
        self.classified.insert(stem.into_owned(), status.clone());
        status
    }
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

pub(crate) fn is_instance_tag(tag: &str) -> bool {
    !tag.is_empty() && tag.bytes().all(|b| b.is_ascii_digit() || b == b'-')
}

fn has_instance_suffix(stem: &str) -> bool {
    stem.rsplit_once('.').is_some_and(|(_, suffix)| {
        suffix.len() < MAX_INSTANCE_SUFFIX_BYTES
            && suffix.strip_prefix('p').is_some_and(is_instance_tag)
    })
}

/// Parses `(epoch_ms, seq)` from a `<stem>.AUTOSAVE.<epoch_ms>-<seq>.ass` filename when present,
/// so ordering remains exact even if `seq` crosses a digit-width boundary.
pub(crate) fn parse_autosave_order_key(name: &str) -> Option<(u64, u64)> {
    let (_, millis, seq) = policy::modern_autosave_parts(name)?;
    Some((millis, seq?))
}

pub(crate) fn cmp_autosave_paths(a: &Path, b: &Path) -> CmpOrdering {
    let a_key = a
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(parse_autosave_order_key);
    let b_key = b
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(parse_autosave_order_key);
    match (a_key, b_key) {
        (Some(ak), Some(bk)) => ak.cmp(&bk).then_with(|| a.cmp(b)),
        _ => a.cmp(b),
    }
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

pub(crate) fn is_regular_entry(entry: &fs::DirEntry, path: &Path) -> bool {
    match entry.file_type() {
        Ok(ft) if ft.is_file() => true,
        Ok(ft) if ft.is_symlink() => path.is_file(),
        Ok(_) => false,
        Err(_) => path.is_file(),
    }
}

fn scan_recovery_entries(
    autosave_dir: &Path,
    namespaced_stem: Option<&str>,
    legacy_stem: &str,
    saved_mtime: Option<SystemTime>,
    report: &mut RecoveryReport,
) -> Result<(), AutosaveError> {
    let mut deferred_older: Vec<(String, PathBuf, SystemTime)> = Vec::new();
    let mut recoverable_older_stems: HashSet<String> = HashSet::new();
    let mut possible_primary_ns = false;
    let mut possible_primary_legacy = false;
    let mut sec_live_pid: Option<u32> = None;
    let entries = match fs::read_dir(autosave_dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(classify_io_err(autosave_dir.to_path_buf(), e)),
    };

    for entry in entries {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                report
                    .warnings
                    .push(format!("could not read autosave directory entry ({e})"));
                continue;
            }
        };
        let fname = entry.file_name();
        if has_session_marker_suffix(&fname) {
            if let Some(ns) = namespaced_stem
                && may_name_session_marker(&fname, ns)
            {
                possible_primary_ns = true;
            }
            if namespaced_stem != Some(legacy_stem) && may_name_session_marker(&fname, legacy_stem)
            {
                possible_primary_legacy = true;
            }
        }
        let Some(name) = fname.to_str() else {
            continue;
        };
        if let Some(raw) = recovery_owner::quarantined_stem(name) {
            recoverable_older_stems.insert(raw.to_owned());
            continue;
        }
        if namespaced_stem.is_some_and(|stem| is_secondary_marker(name, stem))
            || is_secondary_marker(name, legacy_stem)
        {
            record_secondary_lock(
                &entry.path(),
                name,
                &mut sec_live_pid,
                &mut recoverable_older_stems,
                report,
            );
            continue;
        }
        let Some((raw, base, _, _)) = policy::parse_autosave_parts(name) else {
            continue;
        };
        let matches = raw == legacy_stem
            || base == legacy_stem
            || namespaced_stem.is_some_and(|ns| raw == ns || base == ns);
        if !matches {
            continue;
        }
        let path = entry.path();
        if !is_regular_entry(&entry, &path) {
            continue;
        }
        let Some(mtime) = snapshot_mtime(&entry, &path, &mut report.warnings) else {
            continue;
        };
        if saved_mtime.is_none_or(|sm| mtime > sm) {
            report.candidates.push(RecoveryCandidate {
                path,
                modified: mtime,
            });
        } else {
            // Defer stale/uncertain ownership checks until all lock evidence has been read.
            deferred_older.push((raw.to_owned(), path, mtime));
        }
    }

    inspect_present_primary_markers(
        autosave_dir,
        namespaced_stem,
        legacy_stem,
        possible_primary_ns,
        possible_primary_legacy,
        sec_live_pid,
        &mut recoverable_older_stems,
        report,
    );

    if !deferred_older.is_empty() {
        for (snapshot_stem, path, mtime) in deferred_older {
            if recoverable_older_stems
                .iter()
                .any(|stem| recovery_owner::stems_eq(stem, &snapshot_stem))
            {
                report.candidates.push(RecoveryCandidate {
                    path,
                    modified: mtime,
                });
            }
        }
    }
    Ok(())
}

fn record_secondary_lock(
    path: &Path,
    name: &str,
    sec_live_pid: &mut Option<u32>,
    recoverable_older_stems: &mut HashSet<String>,
    report: &mut RecoveryReport,
) {
    match inspect_lock_file(path) {
        LockStatus::Stale => {
            report.unclean_shutdown_detected = true;
            if let Some(sec_stem) = name.strip_suffix(".session.lock") {
                recoverable_older_stems.insert(sec_stem.to_owned());
            }
        }
        LockStatus::Live { pid, .. } => {
            sec_live_pid.get_or_insert(pid);
        }
        LockStatus::Unknown | LockStatus::Corrupt => {
            if let Some(raw) = name.strip_suffix(".session.lock") {
                recoverable_older_stems.insert(raw.to_owned());
            }
            report
                .warnings
                .push(format!("unknown session owner: {}", path.display()));
        }
        LockStatus::Absent => {}
    }
}

#[expect(clippy::too_many_arguments)]
fn inspect_present_primary_markers(
    autosave_dir: &Path,
    namespaced_stem: Option<&str>,
    legacy_stem: &str,
    possible_primary_ns: bool,
    possible_primary_legacy: bool,
    sec_live_pid: Option<u32>,
    recoverable_older_stems: &mut HashSet<String>,
    report: &mut RecoveryReport,
) {
    for (stem, present) in [
        (namespaced_stem, possible_primary_ns),
        (
            (namespaced_stem != Some(legacy_stem)).then_some(legacy_stem),
            possible_primary_legacy,
        ),
    ] {
        let (Some(stem), true) = (stem, present) else {
            continue;
        };
        match inspect_lock_file(&autosave_dir.join(format!("{stem}.session.lock"))) {
            LockStatus::Stale => report.unclean_shutdown_detected = true,
            LockStatus::Corrupt => {
                report.unclean_shutdown_detected = true;
                recoverable_older_stems.insert(stem.to_owned());
            }
            LockStatus::Unknown => {
                recoverable_older_stems.insert(stem.to_owned());
            }
            LockStatus::Live { pid, .. } => {
                report.locked_by_live_pid.get_or_insert(pid);
            }
            LockStatus::Absent => {}
        }
    }
    if report.locked_by_live_pid.is_none()
        && let Some(pid) = sec_live_pid
    {
        report.locked_by_live_pid = Some(pid);
    }
}

/// Scans `autosave_dir` for autosaves matching `doc_stem` (and, when `saved_file` is `Some`, its
/// path-namespaced stem as well as legacy `<stem>.AUTOSAVE.<ts>.ass` and Aegisub
/// `<stem>.<YYYY-MM-DD-HH-MM-SS>.AUTOSAVE.ass` names) that are newer than `saved_file` (or all
/// valid autosaves if `saved_file` is `None` or missing).
///
/// # Errors
/// Returns an [`AutosaveError`] on I/O, permission, disk-full, or worker failures.
pub fn discover_recoveries(
    autosave_dir: &Path,
    doc_stem: &str,
    saved_file: Option<&Path>,
) -> Result<RecoveryReport, AutosaveError> {
    let legacy_stem = sanitize_stem_with_limit(doc_stem, MAX_BASE_STEM_BYTES);
    let namespaced_stem = saved_file.map(|p| namespaced_doc_stem(Some(p), doc_stem));

    let mut report = RecoveryReport::default();

    let saved_mtime = saved_file.and_then(|p| match fs::metadata(p).and_then(|m| m.modified()) {
        Ok(t) => Some(t),
        Err(e) if e.kind() == ErrorKind::NotFound => None,
        Err(e) => {
            report.warnings.push(format!(
                "could not read the modification time of {} ({e}); offering every autosave",
                p.display()
            ));
            None
        }
    });

    scan_recovery_entries(
        autosave_dir,
        namespaced_stem.as_deref(),
        &legacy_stem,
        saved_mtime,
        &mut report,
    )?;

    // Sort newest first (tie-break by numeric autosave sequence / filename descending).
    report.candidates.sort_by(|a, b| {
        b.modified
            .cmp(&a.modified)
            .then_with(|| cmp_autosave_paths(&b.path, &a.path))
    });

    Ok(report)
}

/// Background worker running autosave I/O off the UI thread.
pub struct AutosaveWorker {
    shared: Arc<WorkerShared>,
    rx: mpsc::Receiver<AutosaveJobResult>,
    handle: Option<JoinHandle<()>>,
}

/// Identity and superseding outcome of an enqueued [`AutosaveWorker`] job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EnqueuedAutosaveJob {
    pub job_id: u64,
    pub superseded_job_id: Option<u64>,
}

/// Outcome of a single [`AutosaveWorker`] job, tagged with its unique `job_id`.
#[derive(Debug)]
pub struct AutosaveJobResult {
    pub job_id: u64,
    pub result: Result<PathBuf, AutosaveError>,
}

#[repr(align(64))]
struct CacheAligned<T>(T);

struct WorkerShared {
    /// Kept out of `queue` so enqueueing never touches it: only cancelling and the worker do.
    cancels: Mutex<WorkerCancels>,
    config: Mutex<AutosaveConfig>,
    queue: Mutex<WorkerQueue>,
    cvar: Condvar,
    results_ready: CacheAligned<AtomicBool>,
}

enum PendingPayload {
    Bytes(Vec<u8>),
    Closure(Box<dyn FnOnce() -> Vec<u8> + Send>),
}

struct PendingJob {
    job_id: u64,
    payload: PendingPayload,
}

struct WorkerCancels {
    /// Jobs with a lower id are cancelled, whatever their stem.
    first_valid_job: u64,
    /// Per stem: jobs with a lower id are cancelled.
    stems: HashMap<String, u64>,
}

struct WorkerQueue {
    /// Single-document fast-path slot avoiding `HashMap` hashing and String allocation when
    /// repeated coalesced enqueues target the same `doc_stem`.
    active_stem: String,
    active_job: Option<PendingJob>,
    order: VecDeque<String>,
    pending: HashMap<String, PendingJob>,
    next_job_id: u64,
    waiting: bool,
    shutdown: bool,
    worker_exited: bool,
}

struct WorkerExitGuard<'a>(&'a Mutex<WorkerQueue>);

impl Drop for WorkerExitGuard<'_> {
    fn drop(&mut self) {
        let mut q = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        q.worker_exited = true;
    }
}

fn is_job_cancelled(shared: &WorkerShared, stem: &str, job_id: u64) -> bool {
    let cancels = shared
        .cancels
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    job_id < cancels.first_valid_job
        || cancels
            .stems
            .get(stem)
            .is_some_and(|&first_valid| job_id < first_valid)
}

fn execute_worker_job(
    config: &AutosaveConfig,
    shared: &WorkerShared,
    stem: &str,
    job: PendingJob,
    run_age_prune: bool,
) -> Result<PathBuf, AutosaveError> {
    if is_job_cancelled(shared, stem, job.job_id) {
        return Err(AutosaveError::Cancelled);
    }
    let path = match job.payload {
        PendingPayload::Bytes(bytes) => {
            write_autosave_now(&config.autosave_dir, stem, &bytes, config.max_keep, None)?
        }
        PendingPayload::Closure(produce) => {
            let bytes = produce();
            if is_job_cancelled(shared, stem, job.job_id) {
                return Err(AutosaveError::Cancelled);
            }
            write_autosave_now(&config.autosave_dir, stem, &bytes, config.max_keep, None)?
        }
    };
    if run_age_prune
        && config.max_age_days > 0
        && let Err(err) =
            prune_expired_autosaves(&config.autosave_dir, config.max_age_days, SystemTime::now())
    {
        eprintln!("autosave: periodic age-based prune failed: {err}");
    }
    Ok(path)
}

fn run_worker_thread(shared: &WorkerShared, res_tx: &mpsc::Sender<AutosaveJobResult>) {
    let _exit_guard = WorkerExitGuard(&shared.queue);
    let initial_cfg = shared
        .config
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    if initial_cfg.max_age_days > 0
        && let Err(err) = prune_expired_autosaves(
            &initial_cfg.autosave_dir,
            initial_cfg.max_age_days,
            SystemTime::now(),
        )
    {
        eprintln!("autosave: startup age-based prune failed: {err}");
    }
    let mut last_age_prune = Instant::now();
    let mut stem_buf = String::new();
    loop {
        let next = {
            let mut q = shared
                .queue
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            while q.active_job.is_none() && q.order.is_empty() && !q.shutdown {
                q.waiting = true;
                q = shared
                    .cvar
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
                None
            }
        };
        let Some(job) = next else {
            break;
        };
        let config = shared
            .config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let run_age_prune =
            config.max_age_days > 0 && last_age_prune.elapsed() >= AGE_PRUNE_INTERVAL;
        if run_age_prune {
            last_age_prune = Instant::now();
        }
        let job_id = job.job_id;
        let res = execute_worker_job(&config, shared, &stem_buf, job, run_age_prune);
        if res_tx
            .send(AutosaveJobResult {
                job_id,
                result: res,
            })
            .is_ok()
        {
            shared.results_ready.0.store(true, Ordering::SeqCst);
        }
    }
}

impl AutosaveWorker {
    /// Spawns the background autosave worker thread.
    ///
    /// # Errors
    /// Returns an [`AutosaveError`] on I/O, permission, disk-full, or worker failures.
    pub fn spawn(config: AutosaveConfig) -> Result<Self, AutosaveError> {
        let shared = Arc::new(WorkerShared {
            cancels: Mutex::new(WorkerCancels {
                first_valid_job: 0,
                stems: HashMap::new(),
            }),
            config: Mutex::new(config),
            queue: Mutex::new(WorkerQueue {
                active_stem: String::new(),
                active_job: None,
                order: VecDeque::new(),
                pending: HashMap::new(),
                next_job_id: 1,
                waiting: false,
                shutdown: false,
                worker_exited: false,
            }),
            cvar: Condvar::new(),
            results_ready: CacheAligned(AtomicBool::new(false)),
        });
        let shared_clone = Arc::clone(&shared);
        let (res_tx, rx) = mpsc::channel();

        let handle = thread::Builder::new()
            .name("hlouis-autosave".to_owned())
            .spawn(move || run_worker_thread(&shared_clone, &res_tx))
            .map_err(AutosaveError::WorkerSpawn)?;

        Ok(Self {
            shared,
            rx,
            handle: Some(handle),
        })
    }

    /// Updates the worker's live [`AutosaveConfig`] (`autosave_dir`, `max_keep`, `max_age_days`, etc.)
    /// in place without stopping the thread or spawning a competing worker.
    pub fn update_config(&self, config: AutosaveConfig) {
        let mut guard = self
            .shared
            .config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = config;
    }

    #[inline]
    fn enqueue_job(
        &self,
        doc_stem: &str,
        payload: PendingPayload,
    ) -> Result<EnqueuedAutosaveJob, AutosaveError> {
        let (job_id, superseded) = {
            let mut q = self
                .shared
                .queue
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if q.shutdown || q.worker_exited {
                return Err(AutosaveError::WorkerDisconnected);
            }
            let job_id = q.next_job_id;
            q.next_job_id += 1;
            if q.active_stem == doc_stem
                && let Some(active) = q.active_job.as_mut()
            {
                // Hot path: swap the waiting snapshot in place instead of moving a whole job.
                let old_id = std::mem::replace(&mut active.job_id, job_id);
                let old = std::mem::replace(&mut active.payload, payload);
                (job_id, Some((old_id, old)))
            } else {
                let job = PendingJob { job_id, payload };
                let old = if q.active_job.is_none() && q.order.is_empty() {
                    if q.active_stem != doc_stem {
                        q.active_stem.clear();
                        q.active_stem.push_str(doc_stem);
                    }
                    q.active_job = Some(job);
                    if q.waiting {
                        self.shared.cvar.notify_one();
                    }
                    None
                } else if let Some(slot) = q.pending.get_mut(doc_stem) {
                    Some(std::mem::replace(slot, job))
                } else {
                    let owned = doc_stem.to_owned();
                    q.order.push_back(owned.clone());
                    q.pending.insert(owned, job);
                    if q.waiting {
                        self.shared.cvar.notify_one();
                    }
                    None
                };
                (job_id, old.map(|j| (j.job_id, j.payload)))
            }
        };
        // The replaced snapshot is dropped here, after the queue is unlocked.
        Ok(EnqueuedAutosaveJob {
            job_id,
            superseded_job_id: superseded.map(|(old_id, _snapshot)| old_id),
        })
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
        self.enqueue_job(doc_stem.as_ref(), PendingPayload::Bytes(bytes))?;
        Ok(())
    }

    /// Hands off a serialized byte snapshot and returns its unique job ID (and any superseded ID).
    ///
    /// # Errors
    /// Returns an [`AutosaveError`] on I/O, permission, disk-full, or worker failures.
    pub fn enqueue_bytes_tracked(
        &self,
        doc_stem: impl AsRef<str>,
        bytes: Vec<u8>,
    ) -> Result<EnqueuedAutosaveJob, AutosaveError> {
        self.enqueue_job(doc_stem.as_ref(), PendingPayload::Bytes(bytes))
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
        self.enqueue_job(
            doc_stem.as_ref(),
            PendingPayload::Closure(Box::new(produce)),
        )?;
        Ok(())
    }

    /// Hands off a snapshot-producing closure and returns its unique job ID (and any superseded ID).
    ///
    /// # Errors
    /// Returns an [`AutosaveError`] on I/O, permission, disk-full, or worker failures.
    pub fn enqueue_snapshot_tracked<F>(
        &self,
        doc_stem: impl AsRef<str>,
        produce: F,
    ) -> Result<EnqueuedAutosaveJob, AutosaveError>
    where
        F: FnOnce() -> Vec<u8> + Send + 'static,
    {
        self.enqueue_job(
            doc_stem.as_ref(),
            PendingPayload::Closure(Box::new(produce)),
        )
    }

    /// Signals cancellation of pending/in-flight autosave jobs enqueued prior to this call.
    pub fn cancel(&self) {
        let first_valid = self.next_job_id();
        let mut cancels = self
            .shared
            .cancels
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cancels.first_valid_job = cancels.first_valid_job.max(first_valid);
    }

    fn next_job_id(&self) -> u64 {
        self.shared
            .queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .next_job_id
    }

    /// Signals cancellation only for prior jobs targeting `doc_stem`.
    pub fn cancel_stem(&self, doc_stem: &str) {
        let first_valid = self.next_job_id();
        let mut cancels = self
            .shared
            .cancels
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cancels.stems.insert(doc_stem.to_owned(), first_valid);
    }

    /// Non-blocking drain of completed autosave results.
    #[must_use]
    pub fn drain_results(&self) -> Vec<Result<PathBuf, AutosaveError>> {
        if !self.shared.results_ready.0.load(Ordering::Acquire) {
            return Vec::new();
        }
        self.drain_job_results()
            .into_iter()
            .map(|r| r.result)
            .collect()
    }

    /// Non-blocking drain of completed autosave job results with job IDs.
    #[must_use]
    pub fn drain_job_results(&self) -> Vec<AutosaveJobResult> {
        if !self.shared.results_ready.0.load(Ordering::Acquire) {
            return Vec::new();
        }
        self.shared.results_ready.0.swap(false, Ordering::SeqCst);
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
        self.recv_job_result()?.result
    }

    /// Returns `true` once the worker thread has ended (e.g. a snapshot closure panicked), so no
    /// further result will ever arrive.
    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.handle.as_ref().is_none_or(JoinHandle::is_finished)
    }

    /// Blocks until the next autosave job result arrives, returning its job ID and outcome.
    ///
    /// # Errors
    /// Returns [`AutosaveError::WorkerDisconnected`] if the worker channel closed.
    pub fn recv_job_result(&self) -> Result<AutosaveJobResult, AutosaveError> {
        self.rx
            .recv()
            .map_err(|_| AutosaveError::WorkerDisconnected)
    }
    fn signal_and_join(&mut self) {
        // Signal shutdown without cancelling the coalesced latest pending snapshot per document
        // so the newest state flushes cleanly before the worker thread exits.
        {
            let mut q = self
                .shared
                .queue
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            q.shutdown = true;
            self.shared.cvar.notify_all();
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }

    /// Synchronously signals the autosave worker to flush all pending queued writes, joins its
    /// background thread, and returns all completed results (to be called BEFORE clean-shutdown
    /// sentinel/untitled cleanup so flushed snapshots are never orphaned on exit).
    #[must_use]
    pub fn shutdown_and_flush(&mut self) -> Vec<Result<PathBuf, AutosaveError>> {
        self.shutdown_and_flush_tracked()
            .into_iter()
            .map(|r| r.result)
            .collect()
    }

    /// Synchronously flushes all pending queued writes, joins the worker, and returns tracked results.
    #[must_use]
    pub fn shutdown_and_flush_tracked(&mut self) -> Vec<AutosaveJobResult> {
        self.signal_and_join();
        self.shared.results_ready.0.store(false, Ordering::SeqCst);
        let mut out = Vec::new();
        while let Ok(r) = self.rx.try_recv() {
            out.push(r);
        }
        out
    }
}

impl Drop for AutosaveWorker {
    fn drop(&mut self) {
        self.signal_and_join();
    }
}

struct CountedSnapshot {
    name: std::ffi::OsString,
    order_key: Option<(u64, u64)>,
}

impl CountedSnapshot {
    fn cmp_version(&self, other: &Self) -> CmpOrdering {
        // Keep the existing lexical fallback for sequence-less legacy names.
        match (self.order_key, other.order_key) {
            (Some(a), Some(b)) => a.cmp(&b).then_with(|| self.name.cmp(&other.name)),
            _ => self.name.cmp(&other.name),
        }
    }
}

fn prune_old_autosaves(
    autosave_dir: &Path,
    safe_stem: &str,
    max_keep: usize,
    keep_target: Option<&Path>,
) -> Result<(), AutosaveError> {
    let base = safe_stem
        .rsplit_once(".p")
        .filter(|(_, tag)| is_instance_tag(tag))
        .map_or(safe_stem, |(base, _)| base);
    let lock_path = autosave_dir.join(format!("{base}.session.lock"));
    let _guard = lock_session_guard(&lock_path)?;
    let mut files: Vec<CountedSnapshot> = Vec::new();
    let mut marker_maybe_present = false;
    let valid_raw_stem = policy::split_instance_tag(safe_stem).is_some();

    for entry in
        fs::read_dir(autosave_dir).map_err(|e| classify_io_err(autosave_dir.to_path_buf(), e))?
    {
        let entry = entry.map_err(|e| classify_io_err(autosave_dir.to_path_buf(), e))?;
        let fname = entry.file_name();
        if fname
            .to_str()
            .and_then(recovery_owner::quarantined_stem)
            .is_some_and(|stem| recovery_owner::stems_eq(stem, safe_stem))
        {
            // These old snapshots are not this writer's retention set.
            return Ok(());
        }
        if valid_raw_stem
            && let Some(name) = fname.to_str()
            && name.starts_with(safe_stem)
            && let Some((raw, millis, seq)) = policy::modern_autosave_parts(name)
            && raw == safe_stem
        {
            files.push(CountedSnapshot {
                name: fname,
                order_key: seq.map(|seq| (millis, seq)),
            });
        } else if !marker_maybe_present && has_session_marker_suffix(&fname) {
            marker_maybe_present = may_name_session_marker(&fname, safe_stem);
        }
    }

    if files.len() > max_keep {
        // This complete directory walk was under the exact base guard used
        // for quarantine/publication. Forgo only a known-missing open; if a
        // marker might exist, read and revalidate it immediately before deletion.
        if marker_maybe_present {
            match inspect_lock_file(&autosave_dir.join(format!("{safe_stem}.session.lock"))) {
                LockStatus::Corrupt | LockStatus::Unknown | LockStatus::Stale => return Ok(()),
                LockStatus::Live { pid, .. } if pid != std::process::id() => return Ok(()),
                LockStatus::Absent | LockStatus::Live { .. } => {}
            }
        }
        let to_remove = files.len() - max_keep;
        let keep_name = keep_target.and_then(Path::file_name);
        if to_remove == 1 {
            // Steady-state fast path: find the single oldest file without sorting or allocating paths.
            if let Some(oldest_name) = files
                .iter()
                .filter(|entry| keep_name.is_none_or(|kn| kn != entry.name.as_os_str()))
                .min_by(|a, b| a.cmp_version(b))
            {
                let oldest_path = autosave_dir.join(&oldest_name.name);
                match fs::remove_file(&oldest_path) {
                    Ok(()) => {}
                    Err(e) if e.kind() == ErrorKind::NotFound => {}
                    Err(e) => {
                        return Err(AutosaveError::PruneFailed {
                            path: oldest_path,
                            source: e,
                        });
                    }
                }
            }
            return Ok(());
        }

        // Order oldest first by numeric (epoch_ms, seq) with lexicographical fallback; explicitly
        // skip `keep_target` so a backward clock step can never prune the newly written autosave.
        files.sort_by(CountedSnapshot::cmp_version);
        let mut first_failure: Option<AutosaveError> = None;
        let mut removed = 0usize;
        for old_name in &files {
            if removed >= to_remove {
                break;
            }
            if keep_name.is_some_and(|kn| kn == old_name.name.as_os_str()) {
                continue;
            }
            let old_path = autosave_dir.join(&old_name.name);
            match fs::remove_file(&old_path) {
                Ok(()) => removed += 1,
                Err(e) if e.kind() == ErrorKind::NotFound => removed += 1,
                Err(e) => {
                    if first_failure.is_none() {
                        first_failure = Some(AutosaveError::PruneFailed {
                            path: old_path,
                            source: e,
                        });
                    }
                }
            }
        }
        if let Some(err) = first_failure {
            return Err(err);
        }
    }
    Ok(())
}

fn is_windows_reserved_name(stem: &str) -> bool {
    let base = stem.split('.').next().unwrap_or(stem);
    let bytes = base.as_bytes();
    match bytes.len() {
        3 => {
            base.eq_ignore_ascii_case("CON")
                || base.eq_ignore_ascii_case("PRN")
                || base.eq_ignore_ascii_case("AUX")
                || base.eq_ignore_ascii_case("NUL")
        }
        4 => {
            (bytes[..3].eq_ignore_ascii_case(b"COM") || bytes[..3].eq_ignore_ascii_case(b"LPT"))
                && matches!(bytes[3], b'1'..=b'9')
        }
        _ => false,
    }
}

fn is_illegal_stem_byte(b: u8) -> bool {
    b < 0x20
        || b == 0x7f
        || matches!(
            b,
            b'/' | b'\\' | b':' | b'*' | b'?' | b'"' | b'<' | b'>' | b'|'
        )
}

fn truncate_utf8_prefix(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut cut = max_bytes;
    while cut > 0 && !s.is_char_boundary(cut) {
        cut -= 1;
    }
    &s[..cut]
}

#[cfg(test)]
fn sanitize_stem(stem: &str) -> Cow<'_, str> {
    sanitize_stem_with_limit(stem, MAX_STEM_BYTES)
}

fn sanitize_stem_with_limit(stem: &str, max_bytes: usize) -> Cow<'_, str> {
    if !stem.is_empty()
        && stem.len() <= max_bytes
        && !stem.starts_with('.')
        && !stem.ends_with('.')
        && stem.trim() == stem
        && !stem.bytes().any(is_illegal_stem_byte)
        && !is_windows_reserved_name(stem)
    {
        return Cow::Borrowed(stem);
    }
    let mut cleaned: String = stem
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                '_'
            } else {
                c
            }
        })
        .collect();
    // Strip leading/trailing whitespace and dots so autosaves are never hidden dotfiles skipped
    // by discovery/pruning or invalid trailing-dot names on Windows.
    let trimmed = cleaned
        .trim_start_matches(|c: char| c.is_whitespace() || c == '.')
        .trim_end_matches(|c: char| c.is_whitespace() || c == '.');
    if trimmed.is_empty() {
        return Cow::Borrowed("untitled");
    }
    if trimmed.len() != cleaned.len() {
        cleaned = trimmed.to_owned();
    }
    if is_windows_reserved_name(&cleaned) {
        cleaned.insert(0, '_');
    }
    if cleaned.len() > max_bytes {
        // Preserve trailing `.hash16`, `.second`, and/or `.p<pid>-<seq>` tags when truncating.
        let split_at = preserved_stem_tail_start(&cleaned, max_bytes);
        if split_at < cleaned.len() {
            let (prefix, tail) = cleaned.split_at(split_at);
            let prefix_no_dot = prefix.strip_suffix('.').unwrap_or(prefix);
            let budget = max_bytes.saturating_sub(tail.len());
            let short = truncate_utf8_prefix(prefix_no_dot, budget)
                .trim_end_matches(|c: char| c.is_whitespace() || c == '.');
            cleaned = if short.is_empty() {
                format!("untitled{tail}")
            } else {
                format!("{short}{tail}")
            };
        } else {
            let short = truncate_utf8_prefix(&cleaned, max_bytes)
                .trim_end_matches(|c: char| c.is_whitespace() || c == '.');
            cleaned = if short.is_empty() {
                "untitled".to_owned()
            } else {
                short.to_owned()
            };
        }
    }
    Cow::Owned(cleaned)
}

fn preserved_stem_tail_start(cleaned: &str, max_bytes: usize) -> usize {
    let mut tail_start = cleaned.len();
    for _ in 0..3 {
        let head = &cleaned[..tail_start];
        let Some((before, suffix)) = head.rsplit_once('.') else {
            break;
        };
        let is_preserved = suffix == "second"
            || (suffix.len() == 16 && suffix.bytes().all(|b| b.is_ascii_hexdigit()))
            || (suffix.len() <= 24 && suffix.strip_prefix('p').is_some_and(is_instance_tag));
        if !is_preserved {
            break;
        }
        let next_start = before.len();
        if cleaned.len() - next_start >= max_bytes {
            break;
        }
        tail_start = next_start;
    }
    tail_start
}

fn timestamp_millis() -> Result<u64, AutosaveError> {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| AutosaveError::ClockBeforeEpoch)?;
    Ok(u64::try_from(dur.as_millis()).unwrap_or(u64::MAX))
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
    fn w23_core02_probes_lock_paths_once_per_stem_not_per_snapshot() {
        let dir = temp_test_dir("core02_probes");
        let stem_count = 48;
        let version_count = 25;
        for stem in 0..stem_count {
            fs::write(dir.join(format!("ep{stem}.p10-2.session.lock")), b"fixture")
                .expect("indexable secondary marker");
        }
        let mut index = RecoveryLockIndex::scan(&dir).expect("lock index");
        let mut probes = 0;
        for _ in 0..version_count {
            for stem in 0..stem_count {
                let status = index.status_for_stem_with(&format!("ep{stem}"), |path| {
                    probes += 1;
                    if path.is_file() {
                        LockStatus::Stale
                    } else {
                        LockStatus::Absent
                    }
                });
                assert_eq!(status, LockStatus::Stale);
            }
        }
        assert_eq!(
            probes,
            stem_count * 2,
            "one primary and one secondary per stem"
        );
        fs::remove_dir_all(dir).expect("clean synthetic probe fixture");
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
    fn long_namespaced_stem_stays_consistent_across_lock_write_and_discover() {
        let base = temp_test_dir("long_ns_consistency");
        let autosave_dir = base.join("autosave");
        // 195-byte UTF-8 stem (> MAX_STEM_BYTES) that previously expanded to 177 bytes in
        // namespaced_doc_stem and got truncated on write/lock but not on discover.
        let long_stem = "あ".repeat(65);
        let doc_path = base.join(format!("{long_stem}.ass"));
        write_atomic(&doc_path, b"[Script Info]\nTitle: Long\n").expect("write doc");
        std::thread::sleep(Duration::from_millis(20));

        let ns = namespaced_doc_stem(Some(&doc_path), &long_stem);
        assert!(
            ns.len() <= MAX_BASE_STEM_BYTES,
            "namespaced stem must fit base budget: {} > {}",
            ns.len(),
            MAX_BASE_STEM_BYTES
        );

        let (primary, had_stale) =
            SessionLock::acquire_for_path(&autosave_dir, Some(&doc_path), &long_stem)
                .expect("primary lock");
        assert!(!had_stale);
        assert!(primary.is_primary_owner());
        assert_eq!(primary.autosave_stem(), ns);

        let (secondary, _) =
            SessionLock::acquire_for_path(&autosave_dir, Some(&doc_path), &long_stem)
                .expect("secondary lock");
        assert!(!secondary.is_primary_owner());
        assert!(
            secondary.autosave_stem().len() <= MAX_STEM_BYTES,
            "secondary isolated stem must fit MAX_STEM_BYTES: {} > {}",
            secondary.autosave_stem().len(),
            MAX_STEM_BYTES
        );

        let p_auto = write_autosave_now(
            &autosave_dir,
            primary.autosave_stem(),
            b"primary payload",
            2,
            None,
        )
        .expect("primary autosave");
        let s_auto = write_autosave_now(
            &autosave_dir,
            secondary.autosave_stem(),
            b"secondary payload",
            2,
            None,
        )
        .expect("secondary autosave");

        let report =
            discover_recoveries(&autosave_dir, &long_stem, Some(&doc_path)).expect("discover");
        let found: Vec<&Path> = report.candidates.iter().map(|c| c.path.as_path()).collect();
        assert_eq!(report.locked_by_live_pid, Some(std::process::id()));
        assert!(
            found.contains(&p_auto.as_path()),
            "primary long-stem autosave must be discovered: {found:?}"
        );
        assert!(
            found.contains(&s_auto.as_path()),
            "secondary long-stem autosave must be discovered: {found:?}"
        );

        drop(secondary);
        drop(primary);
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
    fn w23_core12_one_reservation_per_secondary_stem_retains_modern_snapshots() {
        let dir = temp_test_dir("core12_secondary_reservation");
        let with_versions = "episode.p999999999-1";
        let orphan = "episode.p999999999-2";
        for raw in [with_versions, orphan] {
            fs::write(
                dir.join(format!("{raw}.session.lock")),
                b"pid=999999999\nstart_time=1\nts=1\n",
            )
            .expect("seed synthetic stale marker");
        }
        for seq in 0..24 {
            let path = dir.join(format!(
                "{with_versions}.AUTOSAVE.1700000000000-{seq:08}.ass"
            ));
            fs::write(path, b"synthetic version").expect("seed synthetic version");
        }
        let guard = lock_session_guard(&dir.join("episode.session.lock")).expect("scan guard");
        let scan = inspect_secondary_markers(&dir, "episode").expect("scan once");
        assert!(scan.had_stale);
        assert_eq!(
            scan.reserved.len(),
            2,
            "one reservation per stem, not per version"
        );
        assert_eq!(scan.reserved.get(with_versions), Some(&true));
        assert!(dir.join(format!("{with_versions}.session.lock")).is_file());
        assert!(!dir.join(format!("{orphan}.session.lock")).exists());
        drop(guard);
        for entry in fs::read_dir(&dir).expect("isolated fixture") {
            let entry = entry.expect("fixture entry");
            let path = entry.path();
            assert_eq!(path.parent(), Some(dir.as_path()));
            assert!(entry.file_type().expect("fixture type").is_file());
            fs::remove_file(path).expect("remove generated fixture file");
        }
        fs::remove_dir(dir).expect("clean empty synthetic directory");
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

    #[test]
    fn sanitize_stem_handles_whitespace_dot_control_chars_windows_reserved_and_long_stems() {
        assert_eq!(sanitize_stem(" .ep01"), "ep01");
        assert_eq!(sanitize_stem(".. .ep01.. "), "ep01");
        assert_eq!(sanitize_stem("   ...  "), "untitled");
        assert_eq!(sanitize_stem("ep\x0001\x1f"), "ep_01_");
        assert_eq!(sanitize_stem("CON"), "_CON");
        assert_eq!(sanitize_stem("nul.txt"), "_nul.txt");
        assert_eq!(sanitize_stem("COM1"), "_COM1");
        assert_eq!(sanitize_stem("lpt9"), "_lpt9");
        assert_eq!(sanitize_stem("COM0"), "COM0");

        let long_stem = format!("{}.0123456789abcdef", "あ".repeat(80));
        let safe = sanitize_stem(&long_stem);
        assert!(safe.len() <= MAX_STEM_BYTES);
        assert!(safe.ends_with(".0123456789abcdef"));
    }

    #[test]
    fn numeric_seq_ordering_survives_digit_width_rollover() {
        let dir = temp_test_dir("seq_rollover");
        let older = dir.join("ep.AUTOSAVE.1700000000000-9999.ass");
        let newer = dir.join("ep.AUTOSAVE.1700000000000-10000.ass");
        fs::write(&older, b"older").expect("write older");
        fs::write(&newer, b"newer").expect("write newer");

        prune_old_autosaves(&dir, "ep", 1, None).expect("prune");
        assert!(!older.exists(), "seq 9999 must be pruned before seq 10000");
        assert!(newer.exists(), "seq 10000 must be retained");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn discover_recoveries_finds_aegisub_timestamp_format_and_legacy_secondary_locks() {
        let dir = temp_test_dir("aegisub_and_legacy_sec");
        // Aegisub 3.5.1 format: `<stem>.<YYYY-MM-DD-HH-MM-SS>.AUTOSAVE.ass`
        let aegisub_auto = dir.join("ep05.2026-11-30-14-20-00.AUTOSAVE.ass");
        fs::write(&aegisub_auto, b"[Script Info]\nTitle: Aegisub\n").expect("write aegisub");

        // Stale secondary lock on legacy (untitled) stem must be detected.
        let stale_sec = dir.join("ep05.p999999999-7.session.lock");
        write_atomic(&stale_sec, b"pid=999999999\nstart_time=1\nts=1\n").expect("write stale");

        let report = discover_recoveries(&dir, "ep05", None).expect("discover");
        assert!(
            report.unclean_shutdown_detected,
            "stale legacy secondary lock must be detected"
        );
        assert_eq!(report.candidates.len(), 1);
        assert_eq!(report.candidates[0].path, aegisub_auto);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_directories_reject_non_directories_and_recover_when_missing() {
        let base = temp_test_dir("save_dirs");
        let saved = base.join("episode.ass");
        let storage = base.join("storage");
        fs::write(&saved, b"original").expect("source");
        fs::write(&storage, b"not a directory").expect("block storage");
        assert!(SaveLockGuard::try_acquire(&storage, &saved).is_err());
        assert!(create_autobackup_namespaced(&saved, &storage).is_err());
        assert_eq!(
            fs::read(&storage).expect("still a file"),
            b"not a directory"
        );
        fs::remove_file(&storage).expect("remove blocker");

        let backup = create_autobackup_namespaced(&saved, &storage.join("backup")).expect("backup");
        assert_eq!(fs::read(backup).expect("saved original"), b"original");
        let locks = storage.join("locks");
        let guard = SaveLockGuard::try_acquire(&locks, &saved)
            .expect("create lock directory")
            .expect("acquired");
        assert!(
            SaveLockGuard::try_acquire(&locks, &saved)
                .expect("repeat")
                .is_none()
        );
        drop(guard);
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn autobackup_namespaced_isolates_same_basename_and_preserves_original() {
        let base = temp_test_dir("autobackup_ns");
        let backup_dir = base.join("autoback");
        let f1 = base.join("s1").join("ep01.ass");
        let f2 = base.join("s2").join("ep01.ass");
        write_atomic(&f1, b"s1 original").expect("write f1");
        write_atomic(&f2, b"s2 original").expect("write f2");

        let b1 = create_autobackup_namespaced(&f1, &backup_dir).expect("b1");
        let b2 = create_autobackup_namespaced(&f2, &backup_dir).expect("b2");
        assert_ne!(b1, b2, "different directories must not collide in autoback");
        assert_eq!(fs::read(&b1).expect("read b1"), b"s1 original");
        assert_eq!(fs::read(&b2).expect("read b2"), b"s2 original");

        // Subsequent overwrite of f1 must NOT clobber the preserved .ORIGINAL.ass backup.
        write_atomic(&f1, b"s1 edited").expect("edit f1");
        let b1_again = create_autobackup_namespaced(&f1, &backup_dir).expect("b1 again");
        assert_eq!(b1_again, b1);
        assert_eq!(fs::read(&b1).expect("read b1"), b"s1 original");

        // Non-.ass extension is preserved (Aegisub 3.5.1 parity).
        let srt = base.join("s1").join("ep01.srt");
        write_atomic(&srt, b"1\n00:00:01,000 --> 00:00:02,000\nHi\n").expect("write srt");
        let b_srt = create_autobackup(&srt, &backup_dir).expect("b_srt");
        assert!(b_srt.ends_with("ep01.ORIGINAL.srt"));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn canonical_path_hash_matches_before_and_after_nested_subdir_creation() {
        let base = temp_test_dir("canon_nested");
        let nested = base.join("new_season").join("sub").join("ep01.ass");
        let before = canonical_path_hash(&nested);
        write_atomic(&nested, b"hello").expect("create nested");
        let after = canonical_path_hash(&nested);
        assert_eq!(before, after);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn worker_cancel_only_cancels_prior_jobs_not_subsequent_enqueues() {
        let base = temp_test_dir("cancel_gen");
        let cfg = AutosaveConfig::from_base_dir(&base);
        let worker = AutosaveWorker::spawn(cfg).expect("spawn");
        let started = Arc::new(AtomicBool::new(false));
        let started_clone = Arc::clone(&started);
        let gate = Arc::new(AtomicBool::new(false));
        let gate_clone = Arc::clone(&gate);

        // Block the worker on job 1 while we enqueue job 2, cancel, and enqueue job 3.
        worker
            .enqueue_snapshot("doc1", move || {
                started_clone.store(true, Ordering::Release);
                while !gate_clone.load(Ordering::Acquire) {
                    std::thread::sleep(Duration::from_millis(1));
                }
                b"job1".to_vec()
            })
            .expect("enqueue 1");
        while !started.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(1));
        }
        worker
            .enqueue_bytes("doc2", b"job2".to_vec())
            .expect("enqueue 2");
        worker.cancel();
        worker
            .enqueue_bytes("doc3", b"job3".to_vec())
            .expect("enqueue 3");
        gate.store(true, Ordering::Release);

        let r1 = worker.recv_result();
        let r2 = worker.recv_result();
        let r3 = worker.recv_result();
        assert!(matches!(r1, Err(AutosaveError::Cancelled)), "{r1:?}");
        assert!(matches!(r2, Err(AutosaveError::Cancelled)), "{r2:?}");
        let p3 = r3.expect("job3 enqueued after cancel must succeed");
        assert_eq!(fs::read(&p3).expect("read p3"), b"job3");
        drop(worker);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn g12_long_utf8_second_sub_stem_preserves_second_and_hash_suffix() {
        let base = temp_test_dir("g12_second");
        let dir1 = base.join("dir1");
        let dir2 = base.join("dir2");
        fs::create_dir_all(&dir1).unwrap();
        fs::create_dir_all(&dir2).unwrap();

        let long_name = format!("{}.ass", "日本語字幕".repeat(25));
        let p1 = dir1.join(&long_name);
        let p2 = dir2.join(&long_name);
        let stem1 = namespaced_second_sub_stem(Some(&p1), "second_sub");
        let stem2 = namespaced_second_sub_stem(Some(&p2), "second_sub");
        assert_ne!(stem1, stem2);
        assert!(stem1.ends_with(".second"));
        assert!(stem2.ends_with(".second"));
        assert!(stem1.len() <= MAX_BASE_STEM_BYTES);

        let with_instance = format!("{stem1}.p1234-1");
        let truncated_instance = sanitize_stem(&with_instance);
        assert!(truncated_instance.contains(".second."));
        assert!(truncated_instance.ends_with(".p1234-1"));

        let raw_long_second = format!("{}.second", "TiếngViệt".repeat(30));
        assert!(sanitize_stem(&raw_long_second).ends_with(".second"));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn worker_rate_limits_age_prune_and_treats_age_prune_errors_as_non_fatal() {
        let base = temp_test_dir("worker_age_prune_rate_limit");
        let cfg = AutosaveConfig {
            autosave_dir: base.join("autosave"),
            max_keep: 3,
            max_age_days: 1,
            ..AutosaveConfig::from_base_dir(&base)
        };
        let worker = AutosaveWorker::spawn(cfg.clone()).expect("spawn");
        worker
            .enqueue_bytes("ep", b"warmup".to_vec())
            .expect("enqueue warmup");
        let _ = worker.recv_result().expect("warmup save must succeed");

        let expired = cfg
            .autosave_dir
            .join("unrelated.AUTOSAVE.1700000000000-0001.ass");
        fs::write(&expired, b"expired").expect("write expired");
        let stale_time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        fs::File::options()
            .write(true)
            .open(&expired)
            .expect("open expired")
            .set_modified(stale_time)
            .expect("set_modified");

        worker
            .enqueue_bytes("ep", b"second".to_vec())
            .expect("enqueue second");
        let second_path = worker.recv_result().expect("second save must succeed");
        assert!(second_path.exists());
        assert!(
            expired.exists(),
            "per-save worker should not scan/delete expired unrelated files within rate-limit interval"
        );
        let shared = Arc::clone(&worker.shared);
        drop(worker);

        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt as _;

            let locked_handle = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .share_mode(0)
                .open(&expired)
                .expect("lock expired");
            assert!(
                prune_expired_autosaves(&cfg.autosave_dir, cfg.max_age_days, SystemTime::now())
                    .is_err(),
                "locked expired file should make prune_expired_autosaves return Err"
            );

            let saved = execute_worker_job(
                &cfg,
                &shared,
                "ep",
                PendingJob {
                    job_id: 0,
                    payload: PendingPayload::Bytes(b"with-age-prune".to_vec()),
                },
                true,
            )
            .expect("age prune error must be non-fatal after save succeeds");
            assert!(saved.exists());
            drop(locked_handle);
        }

        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(windows)]
    #[test]
    fn w23_core12_guarded_scan_keeps_casefolded_marker_evidence() {
        let dir = temp_test_dir("core12_casefold_marker");
        let first = write_autosave_now(&dir, "episode", b"first", 4, None).expect("first");
        let second = write_autosave_now(&dir, "episode", b"second", 4, None).expect("second");
        let marker = dir.join("EPISODE.SESSION.LOCK");
        fs::write(&marker, b"").expect("malformed uppercase marker");
        let newest = write_autosave_now(&dir, "episode", b"third", 1, None).expect("third");
        assert_eq!(fs::read(&first).expect("first preserved"), b"first");
        assert_eq!(fs::read(&second).expect("second preserved"), b"second");
        assert_eq!(fs::read(&newest).expect("newest preserved"), b"third");

        let (owner, stale) = SessionLock::acquire(&dir, "episode").expect("guarded acquire");
        assert!(stale && owner.autosave_stem() != "episode");
        assert!(!marker.exists());
        let locks = RecoveryLockIndex::scan(&dir).expect("scan");
        assert!(locks.has_quarantined_stem("episode"));
        drop(owner);
        for entry in fs::read_dir(&dir).expect("isolated fixture") {
            let entry = entry.expect("fixture path");
            let path = entry.path();
            assert_eq!(path.parent(), Some(dir.as_path()));
            assert!(entry.file_type().expect("fixture type").is_file());
            fs::remove_file(path).expect("remove generated regular fixture");
        }
        fs::remove_dir(dir).expect("remove empty generated fixture directory");
    }

    #[cfg(windows)]
    #[test]
    fn w23_core12_windows_transient_marker_sharing_keeps_original_marker() {
        use std::os::windows::fs::OpenOptionsExt;

        let dir = temp_test_dir("core12_marker_transient_share");
        let path = dir.join("demo.session.lock");
        let live = write_lock_file(&path).expect("live marker");
        let exclusive = fs::File::options()
            .read(true)
            .share_mode(0)
            .open(&path)
            .expect("exclusive share");
        assert_eq!(inspect_lock_file(&path), LockStatus::Unknown);
        let (begun_tx, begun_rx) = std::sync::mpsc::channel();
        let contender_dir = dir.clone();
        let contender = std::thread::spawn(move || {
            begun_tx.send(()).expect("starting acquire");
            SessionLock::acquire(&contender_dir, "demo")
        });
        begun_rx.recv().expect("contender started");
        let deadline = Instant::now() + Duration::from_secs(2);
        while !dir.join("demo.session.guard").exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(dir.join("demo.session.guard").exists());
        std::thread::sleep(Duration::from_millis(18));
        drop(exclusive);
        let (opened, had_stale) = contender.join().expect("contender").expect("safe open");
        assert!(!had_stale);
        assert_eq!(opened.other_live_pid(), Some(live.pid));
        assert_eq!(
            parse_lock_owner(&fs::read_to_string(&path).expect("unchanged marker")),
            Some(live)
        );
        assert!(fs::read_dir(&dir).expect("scan").all(|e| {
            !e.expect("entry")
                .file_name()
                .to_string_lossy()
                .contains(".corrupt-")
        }));
        drop(opened);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn w23_core12_quarantine_survives_acquisition_count_age_and_clean_exit() {
        let dir = temp_test_dir("core12_quarantine_retention");
        fs::write(dir.join("untitled.session.lock"), b"").expect("corrupt marker");
        let old = dir.join("untitled.AUTOSAVE.1700000000000-0001.ass");
        fs::write(&old, b"old snapshot").expect("old snapshot");
        fs::File::options()
            .write(true)
            .open(&old)
            .expect("open old")
            .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000))
            .expect("old mtime");
        let (lock, had_stale) = SessionLock::acquire(&dir, "untitled").expect("safe open");
        assert!(had_stale);
        assert_ne!(lock.autosave_stem(), "untitled");
        prune_old_autosaves(&dir, "untitled", 0, None).expect("count pruning");
        prune_expired_autosaves(&dir, 1, SystemTime::now()).expect("age pruning");
        cleanup_untitled_for_editor(&dir, std::process::id(), Some(&lock), None)
            .expect("clean exit");
        assert_eq!(
            fs::read(&old).expect("preserved after retention and exit"),
            b"old snapshot"
        );
        drop(lock);
        let (next, _) = SessionLock::acquire(&dir, "untitled").expect("next safe open");
        assert_ne!(next.autosave_stem(), "untitled");
        assert_eq!(
            fs::read(&old).expect("protected after reopen"),
            b"old snapshot"
        );
        drop(next);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn prune_old_autosaves_only_counts_removed_files_when_oldest_is_locked() {
        let dir = temp_test_dir("prune_counts_removed");
        let f0 = dir.join("ep.AUTOSAVE.1700000000000-0001.ass");
        let f1 = dir.join("ep.AUTOSAVE.1700000000000-0002.ass");
        let f2 = dir.join("ep.AUTOSAVE.1700000000000-0003.ass");
        let f3 = dir.join("ep.AUTOSAVE.1700000000000-0004.ass");
        // A directory squatting on the oldest autosave name fails fs::remove_file on all OSes.
        fs::create_dir_all(&f0).expect("mkdir f0");
        for f in [&f1, &f2, &f3] {
            fs::write(f, b"x").expect("write");
        }

        // 4 entries total, max_keep = 2 => must remove 2 removable files even when f0 fails.
        let res = prune_old_autosaves(&dir, "ep", 2, None);
        assert!(matches!(res, Err(AutosaveError::PruneFailed { .. })));
        assert!(f0.exists(), "locked oldest entry remains");
        assert!(!f1.exists(), "f1 must be pruned");
        assert!(
            !f2.exists(),
            "f2 must also be pruned instead of counting failed f0 removal"
        );
        assert!(f3.exists(), "newest f3 kept");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_atomic_fast_returns_post_rename_metadata_and_retries_transient_lock() {
        let dir = temp_test_dir("post_rename_meta_retry");
        let dest = dir.join("sub.ass");

        let meta1 = write_atomic_fast(&dest, b"initial").expect("initial fast write");
        let disk_meta1 = fs::metadata(&dest).expect("disk meta1");
        assert_eq!(meta1.len(), disk_meta1.len());
        assert_eq!(meta1.modified().ok(), disk_meta1.modified().ok());

        let meta_durable =
            write_atomic_with_durability(&dest, b"durable payload", true).expect("durable write");
        let disk_meta_durable = fs::metadata(&dest).expect("disk meta durable");
        assert_eq!(meta_durable.len(), disk_meta_durable.len());
        assert_eq!(
            meta_durable.modified().ok(),
            disk_meta_durable.modified().ok()
        );

        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt as _;

            // Simulate transient AV/OneDrive handle holding `dest` without FILE_SHARE_DELETE for 15ms.
            let held = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .share_mode(3)
                .open(&dest)
                .expect("lock dest");
            let started = Arc::new(AtomicBool::new(false));
            let started_bg = Arc::clone(&started);
            let releaser = std::thread::spawn(move || {
                started_bg.store(true, Ordering::Release);
                std::thread::sleep(Duration::from_millis(15));
                drop(held);
            });
            while !started.load(Ordering::Acquire) {
                std::thread::yield_now();
            }

            let meta2 =
                write_atomic_fast(&dest, b"updated after transient lock").expect("retry succeeds");
            releaser.join().expect("join releaser");
            let disk_meta2 = fs::metadata(&dest).expect("disk meta2");
            assert_eq!(meta2.len(), disk_meta2.len());
            assert_eq!(meta2.modified().ok(), disk_meta2.modified().ok());
            assert_eq!(
                fs::read(&dest).expect("read"),
                b"updated after transient lock"
            );

            // Also verify ReplaceFileW helper directly replaces an existing destination cleanly.
            let repl = dir.join("replacement.tmp");
            fs::write(&repl, b"replaced via ReplaceFileW").expect("write repl");
            ffi::replace_file_fallback(&dest, &repl).expect("ReplaceFileW fallback");
            assert!(!repl.exists());
            assert_eq!(
                fs::read(&dest).expect("read replaced"),
                b"replaced via ReplaceFileW"
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn autobackup_overwrites_zero_byte_target_save_lock_cleans_up_and_worker_updates_config() {
        let dir = temp_test_dir("autobackup_savelock_config");
        let backup_dir = dir.join("backups");
        let as_dir_1 = dir.join("as1");
        let as_dir_2 = dir.join("as2");
        let saved = dir.join("ep01.ass");
        fs::write(&saved, b"[Script Info]\n").expect("write saved");

        // 1. Existing 0-byte `.ORIGINAL` file must not block creating a real backup (#153).
        fs::create_dir_all(&backup_dir).expect("mkdir backups");
        let zero_dest = backup_dir.join(format!(
            "{}.ORIGINAL.ass",
            namespaced_doc_stem(Some(&saved), "untitled")
        ));
        fs::write(&zero_dest, b"").expect("write 0-byte backup");
        let out_bak = create_autobackup_namespaced(&saved, &backup_dir).expect("overwrite 0-byte");
        assert_eq!(out_bak, zero_dest);
        assert_eq!(fs::read(&out_bak).expect("read"), b"[Script Info]\n");

        // 2. SaveLockGuard blocks concurrent acquisition and deletes `.save.lock` on drop (#155).
        let lock_file = save_lock_path(&as_dir_1, &saved);
        {
            let guard = SaveLockGuard::try_acquire(&as_dir_1, &saved)
                .expect("acquire")
                .expect("acquired");
            assert!(lock_file.exists());
            assert!(
                SaveLockGuard::try_acquire(&as_dir_1, &saved)
                    .expect("try_acquire")
                    .is_none()
            );
            drop(guard);
        }
        assert!(!lock_file.exists(), ".save.lock should be removed on drop");

        // 3. AutosaveWorker::update_config redirects live jobs to updated dir/keep_count (#154).
        let mut cfg1 = AutosaveConfig::from_base_dir(&dir);
        cfg1.autosave_dir = as_dir_1;
        cfg1.max_keep = 10;
        let worker = AutosaveWorker::spawn(cfg1).expect("spawn");
        let mut cfg2 = AutosaveConfig::from_base_dir(&dir);
        cfg2.autosave_dir = as_dir_2.clone();
        cfg2.max_keep = 1;
        worker.update_config(cfg2);
        worker
            .enqueue_bytes("doc", b"first".to_vec())
            .expect("enqueue 1");
        let res1 = worker.recv_result().expect("res1");
        assert!(res1.starts_with(&as_dir_2), "{res1:?}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn h02_07_windows_access_denied_pid_is_treated_as_live_and_absent_as_dead() {
        use std::io;
        let denied = io::Error::from_raw_os_error(5); // ERROR_ACCESS_DENIED
        assert!(is_alive_from_windows_probe(&Err(denied), Some(12345)));
        assert!(!is_alive_from_windows_probe(&Ok(None), Some(12345)));
        assert!(is_alive_from_windows_probe(&Ok(Some(12345)), Some(12345)));
        assert!(!is_alive_from_windows_probe(&Ok(Some(99999)), Some(12345)));
        // Live Windows System process (PID 4) refuses non-SYSTEM OpenProcess with ERROR_ACCESS_DENIED.
        assert!(is_process_alive(4, None));
    }

    #[test]
    fn h02_07_save_lock_guard_mutual_exclusion_under_three_thread_contention() {
        use std::sync::atomic::AtomicUsize;
        let dir = temp_test_dir("save_lock_stress");
        let target = dir.join("shared.ass");
        let active_holders = Arc::new(AtomicUsize::new(0));
        let max_concurrent = Arc::new(AtomicUsize::new(0));
        let total_acquires = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(std::sync::Barrier::new(3));

        std::thread::scope(|scope| {
            for _ in 0..3 {
                let d = &dir;
                let t = &target;
                let active = Arc::clone(&active_holders);
                let max_c = Arc::clone(&max_concurrent);
                let total = Arc::clone(&total_acquires);
                let bar = Arc::clone(&barrier);
                scope.spawn(move || {
                    bar.wait();
                    for _ in 0..80 {
                        if let Some(guard) = SaveLockGuard::try_acquire(d, t).expect("try_acquire")
                        {
                            let cur = active.fetch_add(1, Ordering::SeqCst) + 1;
                            let _ = max_c.fetch_max(cur, Ordering::SeqCst);
                            total.fetch_add(1, Ordering::SeqCst);
                            thread::yield_now();
                            active.fetch_sub(1, Ordering::SeqCst);
                            drop(guard);
                        } else {
                            thread::yield_now();
                        }
                    }
                });
            }
        });

        assert_eq!(max_concurrent.load(Ordering::SeqCst), 1);
        assert!(total_acquires.load(Ordering::SeqCst) > 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn w23_save_lock_ambiguous_denial_retries_on_one_bounded_deadline() {
        let path = Path::new("synthetic.save.lock");
        let mut retry = SaveLockOpenRetry::new();
        let start = Instant::now();
        let mut now = start;
        for ms in [1, 2, 4, 8, 16, 32, 32, 1] {
            let wait = retry
                .next_wait(
                    now,
                    SaveLockAccess::AmbiguousDenial,
                    path,
                    std::io::Error::from_raw_os_error(5),
                )
                .expect("a vanished or changed marker should get a short retry");
            assert_eq!(wait, Duration::from_millis(ms));
            now += wait;
        }
        assert_eq!(now.duration_since(start), SAVE_LOCK_AMBIGUOUS_DENIAL_BUDGET);
        assert!(matches!(
            retry.next_wait(
                now,
                SaveLockAccess::AmbiguousDenial,
                path,
                std::io::Error::from_raw_os_error(5),
            ),
            Err(AutosaveError::ReadOnlyTarget { path: denied_path, source })
                if denied_path == path && source.raw_os_error() == Some(5)
        ));
    }

    #[cfg(windows)]
    #[test]
    fn w23_save_lock_pending_budget_does_not_hide_an_actual_refusal() {
        let path = Path::new("synthetic.save.lock");
        let mut retry = SaveLockOpenRetry::new();
        let start = Instant::now();
        assert!(
            retry
                .next_wait(
                    start,
                    SaveLockAccess::DeletePending,
                    path,
                    std::io::Error::from_raw_os_error(303),
                )
                .is_ok()
        );
        let later = start + SAVE_LOCK_AMBIGUOUS_DENIAL_BUDGET;
        assert!(
            retry
                .next_wait(
                    later,
                    SaveLockAccess::AmbiguousDenial,
                    path,
                    std::io::Error::from_raw_os_error(5),
                )
                .is_ok(),
            "losing sight of the pending marker must not cut short its retry budget"
        );
        assert!(matches!(
            retry.next_wait(
                later,
                SaveLockAccess::Denied,
                path,
                std::io::Error::from_raw_os_error(5),
            ),
            Err(AutosaveError::ReadOnlyTarget { source, .. }) if source.raw_os_error() == Some(5)
        ));
        assert!(matches!(
            retry.next_wait(
                start + SAVE_LOCK_DELETE_PENDING_BUDGET,
                SaveLockAccess::DeletePending,
                path,
                std::io::Error::from_raw_os_error(303),
            ),
            Err(AutosaveError::SaveLockBusy { source, .. }) if source.raw_os_error() == Some(303)
        ));
    }

    /// Puts `lock_path` into the Windows `STATUS_DELETE_PENDING` state and returns the handle that
    /// keeps it there: a saver mid-`DeleteFile` (or classic delete semantics on FAT/exFAT/SMB)
    /// while an antivirus scanner / indexer still holds the file open with `FILE_SHARE_DELETE`.
    /// While it is held, every `CreateFileW` on the name fails with `ERROR_ACCESS_DENIED` (5).
    #[cfg(windows)]
    fn make_lock_delete_pending(lock_path: &Path) -> fs::File {
        use std::os::windows::fs::OpenOptionsExt as _;
        const DELETE: u32 = 0x0001_0000;
        const GENERIC_READ: u32 = 0x8000_0000;
        const GENERIC_WRITE: u32 = 0x4000_0000;
        const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;
        const SHARE_ALL: u32 = 0x1 | 0x2 | 0x4;
        let deleter = fs::OpenOptions::new()
            .access_mode(GENERIC_READ | GENERIC_WRITE | DELETE)
            .share_mode(SHARE_ALL)
            .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
            .create(true)
            .open(lock_path)
            .expect("open lock with delete-on-close");
        let scanner = fs::OpenOptions::new()
            .read(true)
            .share_mode(SHARE_ALL)
            .open(lock_path)
            .expect("scanner-style open of the save lock");
        drop(deleter);
        let probe = fs::OpenOptions::new().read(true).open(lock_path);
        assert_eq!(
            probe.as_ref().err().and_then(std::io::Error::raw_os_error),
            Some(5),
            "lock must now be delete-pending (ERROR_ACCESS_DENIED): {probe:?}"
        );
        scanner
    }

    /// W21 regression (W19 QA item 5): while the previous saver's `.save.lock` is delete-pending
    /// (its `DeleteFile` is in flight, or an AV scanner / indexer handle keeps it pending), Windows
    /// fails `CreateFileW` with `ERROR_ACCESS_DENIED` (5). The next save must wait it out with bounded
    /// backoff instead of reporting the folder as read-only.
    #[cfg(windows)]
    #[test]
    fn w21_save_lock_reacquire_waits_out_delete_pending_lock_from_external_handle() {
        let dir = temp_test_dir("save_lock_delete_pending");
        let target = dir.join("shared.ass");
        let lock_path = save_lock_path(&dir, &target);
        let scanner = make_lock_delete_pending(&lock_path);
        let start = Instant::now();
        let release = thread::spawn(move || {
            thread::sleep(Duration::from_millis(200));
            drop(scanner);
        });
        let second = SaveLockGuard::try_acquire(&dir, &target);
        let waited = start.elapsed();
        release.join().expect("scanner thread");
        let second = second
            .expect("a delete-pending save lock must be retried, not reported as read-only")
            .expect("lock acquired once the external handle closes");
        assert!(
            waited >= Duration::from_millis(100),
            "acquired while the old lock was still delete-pending: {waited:?}"
        );
        drop(second);
        fs::remove_dir(dir).expect("no lock or temporary files left");
    }

    /// W21: when an external handle keeps the old lock delete-pending past the retry budget, the
    /// save reports a clear "lock busy" error (not "read-only") and leaves nothing behind.
    #[cfg(windows)]
    #[test]
    fn w21_save_lock_reports_busy_error_when_delete_pending_outlasts_retry_budget() {
        let dir = temp_test_dir("save_lock_delete_pending_forever");
        let target = dir.join("shared.ass");
        let lock_path = save_lock_path(&dir, &target);
        let scanner = make_lock_delete_pending(&lock_path);
        let start = Instant::now();
        let res = SaveLockGuard::try_acquire(&dir, &target);
        let waited = start.elapsed();
        assert!(
            matches!(res, Err(AutosaveError::SaveLockBusy { .. })),
            "{:?}",
            res.as_ref().map(Option::is_some)
        );
        let msg = res.err().expect("timeout").to_string();
        assert!(msg.contains("another program"), "{msg}");
        assert!(waited >= SAVE_LOCK_DELETE_PENDING_BUDGET, "{waited:?}");
        assert!(
            waited < SAVE_LOCK_DELETE_PENDING_BUDGET * 3,
            "retry must stay bounded: {waited:?}"
        );
        drop(scanner);
        let again = SaveLockGuard::try_acquire(&dir, &target)
            .expect("acquire after scanner closed")
            .expect("acquired");
        drop(again);
        fs::remove_dir(dir).expect("no lock or temporary files left");
    }

    /// W21: a real refusal (read-only lock file) is still reported at once as `ReadOnlyTarget`,
    /// without waiting for the delete-pending budget, and can be retried once writable.
    #[cfg(windows)]
    #[test]
    fn w21_save_lock_read_only_lock_file_fails_fast_and_allows_retry() {
        let dir = temp_test_dir("save_lock_read_only");
        let target = dir.join("shared.ass");
        let lock_path = save_lock_path(&dir, &target);
        fs::write(&lock_path, b"").expect("seed lock");
        let mut perms = fs::metadata(&lock_path).expect("meta").permissions();
        perms.set_readonly(true);
        fs::set_permissions(&lock_path, perms.clone()).expect("set read-only");
        let start = Instant::now();
        let res = SaveLockGuard::try_acquire(&dir, &target);
        assert!(
            matches!(res, Err(AutosaveError::ReadOnlyTarget { .. })),
            "{:?}",
            res.as_ref().map(Option::is_some)
        );
        assert!(
            start.elapsed() < SAVE_LOCK_DELETE_PENDING_BUDGET / 2,
            "{:?}",
            start.elapsed()
        );
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(false);
        fs::set_permissions(&lock_path, perms).expect("clear read-only");
        let ok = SaveLockGuard::try_acquire(&dir, &target)
            .expect("acquire after clearing read-only")
            .expect("retry after the failed attempt");
        drop(ok);
        fs::remove_dir(dir).expect("no lock or temporary files left");
    }

    #[cfg(windows)]
    #[test]
    fn w21_save_lock_directory_is_not_delete_pending() {
        let dir = temp_test_dir("lock_dir");
        let dest = dir.join("existing.ass");
        let marker = save_lock_path(&dir, &dest);
        fs::create_dir(&marker).expect("directory instead of lock file");
        let result = SaveLockGuard::try_acquire(&dir, &dest);
        assert!(
            matches!(
                result,
                Err(AutosaveError::Io { .. } | AutosaveError::ReadOnlyTarget { .. })
            ),
            "{:?}",
            result.as_ref().map(Option::is_some)
        );
        assert!(marker.is_dir());
        fs::remove_dir(&marker).expect("remove test marker");
        fs::remove_dir(dir).expect("no leftovers");
    }

    #[cfg(windows)]
    #[test]
    fn w21_save_lock_aliases_contend_before_and_after_publication() {
        let dir = temp_test_dir("alias");
        let dest = dir.join("ĐỀ.ass");
        let alias = dir.join(".").join("đề.ASS");
        let held = SaveLockGuard::try_acquire(&dir, &dest)
            .expect("open")
            .expect("owner");
        assert!(
            SaveLockGuard::try_acquire(&dir, &alias)
                .expect("before publish")
                .is_none()
        );
        write_atomic_fast(&dest, b"published").expect("publish");
        assert!(
            SaveLockGuard::try_acquire(&dir, &alias)
                .expect("after publish")
                .is_none()
        );
        for spelling in ["đề.ass.", "Đề.Ass "] {
            assert!(
                SaveLockGuard::try_acquire(&dir, &dir.join(spelling))
                    .expect("Win32 alias")
                    .is_none()
            );
        }
        drop(held);
        let next = SaveLockGuard::try_acquire(&dir, &alias)
            .expect("reopen")
            .expect("new owner");
        drop(next);
        assert_eq!(fs::read(&dest).expect("read"), b"published");
        fs::remove_file(&dest).expect("remove test document");
        fs::remove_dir(dir).expect("no leftovers");
    }

    #[cfg(windows)]
    #[test]
    fn w21_save_lock_stays_exclusive_during_atomic_replacements() {
        let dir = temp_test_dir("replacing");
        let dest = dir.join("same.ass");
        let owner = SaveLockGuard::try_acquire(&dir, &dest)
            .expect("open")
            .expect("owner");
        let start = std::sync::Barrier::new(2);
        thread::scope(|scope| {
            scope.spawn(|| {
                start.wait();
                for _ in 0..128 {
                    write_atomic_fast(&dest, b"published").expect("publish");
                }
            });
            start.wait();
            for _ in 0..512 {
                assert!(
                    SaveLockGuard::try_acquire(&dir, &dest)
                        .expect("probe")
                        .is_none()
                );
            }
        });
        drop(owner);
        assert_eq!(fs::read(&dest).expect("read"), b"published");
        fs::remove_file(dest).expect("remove test document");
        fs::remove_dir(dir).expect("no leftovers");
    }

    #[test]
    fn w21_save_lock_os_handle_contends_until_release() {
        let dir = temp_test_dir("os_lock");
        let dest = dir.join("shared.ass");
        let marker = save_lock_path(&dir, &dest);
        let external = open_save_lock_file(&marker).expect("independent marker");
        external.try_lock().expect("OS lock");
        assert!(
            SaveLockGuard::try_acquire(&dir, &dest)
                .expect("probe")
                .is_none()
        );
        assert!(
            marker.exists(),
            "contender must not unlink an active marker"
        );
        drop(external);
        let guard = SaveLockGuard::try_acquire(&dir, &dest)
            .expect("retry")
            .expect("next owner");
        drop(guard);
        fs::remove_dir(dir).expect("no leftovers");
    }

    /// W21 stress: many in-process savers (save, Save As, second subtitle, styles catalog) race on
    /// one destination while an external scanner keeps poking the lock file. Mutual exclusion holds,
    /// no attempt errors, and no lock or temp file survives.
    #[test]
    fn w21_save_lock_stress_many_threads_with_external_scanner_never_errors() {
        use std::sync::atomic::AtomicUsize;
        let dir = temp_test_dir("save_lock_stress_w21");
        let target = dir.join("shared.ass");
        let lock_path = save_lock_path(&dir, &target);
        let active = AtomicUsize::new(0);
        let max_concurrent = AtomicUsize::new(0);
        let total = AtomicUsize::new(0);
        let stop = AtomicBool::new(false);
        let threads = 6;
        let barrier = std::sync::Barrier::new(threads + 1);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                barrier.wait();
                while !stop.load(Ordering::Acquire) {
                    #[cfg(windows)]
                    {
                        use std::os::windows::fs::OpenOptionsExt as _;
                        if let Ok(f) = fs::OpenOptions::new()
                            .read(true)
                            .share_mode(0x1 | 0x2 | 0x4)
                            .open(&lock_path)
                        {
                            thread::yield_now();
                            drop(f);
                        }
                    }
                    #[cfg(not(windows))]
                    if let Ok(f) = fs::File::open(&lock_path) {
                        drop(f);
                    }
                    thread::yield_now();
                }
            });
            let workers: Vec<_> = (0..threads)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        for _ in 0..200 {
                            match SaveLockGuard::try_acquire(&dir, &target) {
                                Ok(Some(guard)) => {
                                    let cur = active.fetch_add(1, Ordering::SeqCst) + 1;
                                    max_concurrent.fetch_max(cur, Ordering::SeqCst);
                                    total.fetch_add(1, Ordering::SeqCst);
                                    thread::yield_now();
                                    active.fetch_sub(1, Ordering::SeqCst);
                                    drop(guard);
                                }
                                Ok(None) => thread::yield_now(),
                                Err(e) => panic!("try_acquire failed under contention: {e:?}"),
                            }
                        }
                    })
                })
                .collect();
            let results: Vec<_> = workers
                .into_iter()
                .map(thread::ScopedJoinHandle::join)
                .collect();
            // Stop the scanner before reporting, so a failing worker cannot hang the scope.
            stop.store(true, Ordering::Release);
            for r in results {
                if let Err(panic) = r {
                    std::panic::resume_unwind(panic);
                }
            }
        });
        assert_eq!(max_concurrent.load(Ordering::SeqCst), 1);
        assert!(total.load(Ordering::SeqCst) > 0);
        fs::remove_dir(dir).expect("no lock or temporary files left");
    }

    #[cfg(windows)]
    #[test]
    fn save_lock_guard_treats_windows_sharing_violation_as_contended() {
        use std::os::windows::fs::OpenOptionsExt as _;
        let dir = temp_test_dir("save_lock_sharing_violation");
        let target = dir.join("shared.ass");
        let lock_path = save_lock_path(&dir, &target);
        let exclusive = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(0)
            .open(&lock_path)
            .expect("open exclusive save lock");
        let probe = SaveLockGuard::try_acquire(&dir, &target)
            .expect("ERROR_SHARING_VIOLATION must be treated as Ok(None)");
        assert!(probe.is_none());
        drop(exclusive);
        let acquired = SaveLockGuard::try_acquire(&dir, &target)
            .expect("acquire after exclusive release")
            .expect("acquired");
        drop(acquired);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn h02_03_autosave_worker_shutdown_and_flush_drains_pending_before_return() {
        let dir = temp_test_dir("worker_flush_before_exit");
        let cfg = AutosaveConfig::from_base_dir(&dir);
        let as_dir = cfg.autosave_dir.clone();
        let mut worker = AutosaveWorker::spawn(cfg).expect("spawn");
        worker
            .enqueue_bytes("untitled.p42-1", b"[Script Info]\n".to_vec())
            .expect("enqueue");
        let results = worker.shutdown_and_flush();
        assert_eq!(results.len(), 1);
        let written = results[0].as_ref().expect("flush ok");
        assert!(written.starts_with(&as_dir));
        assert!(written.exists());
        drop(worker);
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn w23_sharing_violation_not_misclassified_as_read_only_target() {
        use std::os::windows::fs::OpenOptionsExt as _;

        let dir = temp_test_dir("sharing_violation");
        let target = dir.join("locked.ass");
        fs::write(&target, b"original").expect("seed target");

        for code in [32, 33] {
            let err = classify_io_err(target.clone(), std::io::Error::from_raw_os_error(code));
            assert!(
                !matches!(
                    err,
                    AutosaveError::ReadOnlyTarget { .. }
                        | AutosaveError::Io { .. }
                        | AutosaveError::DiskFull { .. }
                ),
                "os error {code} should map to dedicated sharing error, got {err:?}"
            );
        }

        // Real ERROR_ACCESS_DENIED (5) and read-only attribute must remain ReadOnlyTarget.
        let denied = classify_io_err(target.clone(), std::io::Error::from_raw_os_error(5));
        assert!(matches!(denied, AutosaveError::ReadOnlyTarget { .. }));

        // Real FileShare::None (`share_mode(0)`) lock on target must NOT be reported as read-only.
        let held = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&target)
            .expect("open FileShare::None");
        let err = write_atomic_fast(&target, b"updated").expect_err("locked file must fail");
        assert!(
            !matches!(
                err,
                AutosaveError::ReadOnlyTarget { .. }
                    | AutosaveError::Io { .. }
                    | AutosaveError::DiskFull { .. }
            ),
            "locked target misclassified as {err:?}"
        );
        let msg = err.to_string().to_ascii_lowercase();
        assert!(
            msg.contains("in use") || msg.contains("locked"),
            "expected in-use/locked message, got: {msg}"
        );

        match ExportDestination::capture(&target) {
            Err(cap_err) => {
                assert!(
                    !matches!(
                        cap_err,
                        AutosaveError::ReadOnlyTarget { .. }
                            | AutosaveError::Io { .. }
                            | AutosaveError::DiskFull { .. }
                    ),
                    "capture misclassified sharing error as {cap_err:?}"
                );
            }
            Ok(dest_cap) => {
                let pub_err = dest_cap
                    .publish(b"exported")
                    .expect_err("locked export target must fail");
                match pub_err {
                    ExportPublishError::Io(io_err) => {
                        assert!(
                            !matches!(
                                io_err,
                                AutosaveError::ReadOnlyTarget { .. }
                                    | AutosaveError::Io { .. }
                                    | AutosaveError::DiskFull { .. }
                            ),
                            "export publish misclassified sharing error as {io_err:?}"
                        );
                    }
                    other => panic!("expected ExportPublishError::Io, got {other:?}"),
                }
            }
        }
        drop(held);
        assert_eq!(fs::read(&target).expect("original preserved"), b"original");

        let ro = dir.join("readonly.ass");
        fs::write(&ro, b"ro").expect("seed readonly");
        let mut perms = fs::metadata(&ro).expect("meta").permissions();
        perms.set_readonly(true);
        fs::set_permissions(&ro, perms).expect("set readonly");
        assert!(matches!(
            write_atomic_fast(&ro, b"overwrite"),
            Err(AutosaveError::ReadOnlyTarget { .. })
        ));
        #[allow(clippy::permissions_set_readonly_false)]
        {
            let mut perms2 = fs::metadata(&ro).expect("meta2").permissions();
            perms2.set_readonly(false);
            let _ = fs::set_permissions(&ro, perms2);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn w23_core02_scan_with_script_entries_prefilters_non_snapshot_ass_files() {
        let dir = temp_test_dir("core02_prefilter");
        let snap1 = dir.join("ep01.AUTOSAVE.1700000000000-00000001.ass");
        let snap2 = dir.join("ep02.p999999999-1-1700000000000-CRASH-RECOVERY.ass");
        fs::write(&snap1, b"s1").expect("write snap1");
        fs::write(&snap2, b"s2").expect("write snap2");

        for decoy in [
            ".hidden.ass",
            "ordinary.ass",
            "remnant.tmp.ass",
            "ep01.AUTOSAVE.notes.ass",
            "dead-CRASH-RECOVERY.ass",
            ".ep01.ass.tmp-999999999-0",
        ] {
            fs::write(dir.join(decoy), b"decoy").expect("write decoy");
        }

        let (_index, scripts) =
            RecoveryLockIndex::scan_with_script_entries(&dir).expect("scan_with_script_entries");
        let mut names: Vec<String> = scripts
            .into_iter()
            .map(|(_, n)| n.to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(
            names,
            vec![
                "ep01.AUTOSAVE.1700000000000-00000001.ass".to_owned(),
                "ep02.p999999999-1-1700000000000-CRASH-RECOVERY.ass".to_owned(),
            ]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn w23_target_in_use_helpers_and_readonly_distinction() {
        let in_use = AutosaveError::TargetInUse {
            path: PathBuf::from("locked.ass"),
            source: std::io::Error::other("locked"),
        };
        assert!(in_use.is_sharing_violation());
        assert!(!in_use.is_read_only_or_denied());

        let readonly = AutosaveError::ReadOnlyTarget {
            path: PathBuf::from("ro.ass"),
            source: std::io::Error::new(ErrorKind::PermissionDenied, "ro"),
        };
        assert!(!readonly.is_sharing_violation());
        assert!(readonly.is_read_only_or_denied());

        assert_eq!(
            is_sharing_violation_io_error(&std::io::Error::from_raw_os_error(32)),
            cfg!(windows)
        );
        assert_eq!(
            is_sharing_violation_io_error(&std::io::Error::from_raw_os_error(33)),
            cfg!(windows)
        );
        assert!(!is_sharing_violation_io_error(
            &std::io::Error::from_raw_os_error(5)
        ));

        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt as _;

            let pub_err = ExportPublishError::Io(AutosaveError::TargetInUse {
                path: PathBuf::from("locked.ass"),
                source: std::io::Error::from_raw_os_error(32),
            });
            assert!(pub_err.is_sharing_violation());
            assert!(!ExportPublishError::Busy.is_sharing_violation());

            let dir = temp_test_dir("target_in_use_win");
            let target = dir.join("held.ass");
            fs::write(&target, b"original").expect("seed held target");
            let held = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .share_mode(0)
                .open(&target)
                .expect("open exclusive share_mode(0)");
            let err = write_atomic_fast(&target, b"overwrite").expect_err("must fail locked");
            assert!(
                err.is_sharing_violation(),
                "expected TargetInUse, got {err:?}"
            );
            assert!(!err.is_read_only_or_denied());
            drop(held);
            let _ = fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn w23_item_d_temp_cleanup_multi_dir_patterns_and_error_reporting() {
        let root = temp_test_dir("item_d_multi");
        let dir1 = root.join("dir1");
        let dir2 = root.join("dir2");
        let broken = root.join("broken_not_a_dir");
        fs::create_dir_all(&dir1).expect("mkdir dir1");
        fs::create_dir_all(&dir2).expect("mkdir dir2");
        fs::write(&broken, b"blocking file").expect("write blocking file");

        let self_pid = std::process::id();
        let dead_pid = 999_999_999u32;

        let clip_dead = dir1.join(format!(".clip.tmp.{dead_pid}.7"));
        let clip_live = dir1.join(format!(".clip.tmp.{self_pid}.7"));
        let staging_dead_name = format!("untitled.p{dead_pid}-1-1700000000000-CRASH-RECOVERY.new");
        let staging_live_name = format!("untitled.p{self_pid}-1-1700000000000-CRASH-RECOVERY.new");
        let staging_dead = dir2.join(staging_dead_name);
        let staging_live = dir2.join(staging_live_name);
        fs::write(&clip_dead, b"dead").expect("write clip_dead");
        fs::write(&clip_live, b"live").expect("write clip_live");
        fs::create_dir_all(&staging_dead).expect("mkdir staging_dead");
        fs::write(staging_dead.join("draft.ass"), b"draft").expect("write draft_dead");
        fs::create_dir_all(&staging_live).expect("mkdir staging_live");
        fs::write(staging_live.join("draft.ass"), b"draft").expect("write draft_live");

        // Passing `broken` first must not stop `dir2` from being swept; error is still surfaced.
        let err = cleanup_stale_temp_files_in_dirs([&broken, &dir2, &dir1, &dir1])
            .expect_err("broken dir must report error instead of silent ignore");
        assert_ne!(err.to_string(), "");
        assert!(!clip_dead.exists(), "dead WAV clip temp should be removed");
        assert!(clip_live.exists(), "live WAV clip temp must be kept");
        assert!(
            !staging_dead.exists(),
            "dead crash staging dir should be removed"
        );
        assert!(staging_live.exists(), "live crash staging dir must be kept");

        let clip_dead2 = dir1.join(format!(".clip.tmp.{dead_pid}.8"));
        fs::write(&clip_dead2, b"dead2").expect("write clip_dead2");
        let report = cleanup_stale_temp_files_in_dirs_report([&broken, &dir1, &dir2]);
        assert_eq!(report.removed, 1);
        assert_eq!(report.warnings.len(), 1);
        assert!(!clip_dead2.exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn w23_item_i_lock_index_sentinels_groups_in_dirs_and_allowed_discard() {
        let root = temp_test_dir("item_i_helpers");
        let missing = root.join("does_not_exist");
        let missing_idx = RecoveryLockIndex::scan(&missing).expect("missing dir ok");
        assert!(missing_idx.dir_missing());
        assert_eq!(missing_idx.dir(), missing);
        assert!(!missing_idx.has_stale_session_sentinel());

        let primary = root.join("primary");
        let fallback = root.join("fallback");
        let outside = root.join("outside_temp");
        fs::create_dir_all(&primary).expect("mkdir primary");
        fs::create_dir_all(&fallback).expect("mkdir fallback");
        fs::create_dir_all(&outside).expect("mkdir outside");

        let sentinel = primary.join(".hlouis_session.p999999999.lock");
        fs::write(&sentinel, b"pid=999999999\nstart_time=1\nts=1\n").expect("write sentinel");
        let primary_idx = RecoveryLockIndex::scan(&primary).expect("scan primary");
        assert!(!primary_idx.dir_missing());
        assert!(primary_idx.has_stale_session_sentinel());

        let p_snap = write_autosave_now(&primary, "ep01", b"primary v1", 5, None).expect("p_snap");
        let f_snap =
            write_autosave_now(&fallback, "ep02", b"fallback v1", 5, None).expect("f_snap");
        let out_snap = write_autosave_now(&outside, "ep03", b"outside v1", 5, None).expect("out");

        let report = list_autosave_groups_in_dirs([&primary, &primary, &fallback])
            .expect("list_autosave_groups_in_dirs");
        assert_eq!(report.warnings, Vec::<String>::new());
        assert_eq!(report.groups.len(), 2);

        // Unreadable primary tolerated when fallback is readable; error captured in warnings.
        let broken_primary = root.join("broken_primary");
        fs::write(&broken_primary, b"not a dir").expect("write broken primary");
        let degraded = list_autosave_groups_in_dirs([&broken_primary, &fallback])
            .expect("fallback rescues unreadable primary");
        assert_eq!(degraded.warnings.len(), 1);
        assert_eq!(degraded.groups.len(), 1);
        assert_eq!(degraded.groups[0].versions[0].path, f_snap);

        assert!(
            list_autosave_groups_in_dirs([&broken_primary, &missing]).is_err(),
            "all dirs failing/missing must still return error"
        );

        let allowed = [primary.as_path(), fallback.as_path()];
        let out_cand = RecoveryCandidate {
            modified: fs::metadata(&out_snap)
                .expect("out meta")
                .modified()
                .expect("out mtime"),
            path: out_snap.clone(),
        };
        assert_eq!(
            discard_snapshot_in_allowed_dirs(&out_cand, None, &allowed).expect("outside check"),
            DiscardOutcome::Protected
        );
        assert!(
            out_snap.exists(),
            "file outside allowed dirs must NOT be deleted"
        );

        let fb_cand = RecoveryCandidate {
            modified: fs::metadata(&f_snap)
                .expect("fb meta")
                .modified()
                .expect("fb mtime"),
            path: f_snap.clone(),
        };
        assert_eq!(
            discard_snapshot_in_allowed_dirs(&fb_cand, None, &allowed).expect("fallback discard"),
            DiscardOutcome::Removed
        );
        assert!(!f_snap.exists());
        assert!(p_snap.exists());

        let _ = fs::remove_dir_all(&root);
    }
}
