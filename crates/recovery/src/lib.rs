//! Crash-recovery workflow on top of [`autosave`]: unclean shutdown detection, recoverable
//! script listing with timestamps and line counts, diff preview vs. disk, restore/discard,
//! atomic write + `fsync` + rename with fault-injection tests, and egui Crash Recovery dialog.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use autosave::{
    AutosaveError, LockOwner, LockStatus, cleanup_untitled_autosaves, inspect_lock_file,
    is_autosave_or_crash_recovery_filename, is_crash_recovery_filename, remove_lock_file_if_owned,
    rename_replacing_with_retry, write_lock_file,
};
pub use autosave::{
    StaleTempCleanupReport, cleanup_stale_temp_files_in_dirs_report, is_process_confirmed_dead,
    parse_stale_temp_pid,
};
use egui::{Color32, RichText, ScrollArea, Ui};
use i18n_catalog::Catalog;
use std::cell::Cell;
use std::collections::HashSet;
use std::ffi::OsString;
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::UNIX_EPOCH;
use theme::{Rgba8, ThemeSpec};
use thiserror::Error;

/// Errors returned by crash-recovery operations.
#[derive(Debug, Error)]
pub enum RecoveryError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("simulated crash injected at stage: {0}")]
    InjectedCrash(&'static str),
}

/// Fault-injection hook for testing crash durability of atomic saves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FaultMode {
    None,
    CrashMidWrite,
    CrashBeforeRename,
}

static RECOVERY_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[inline]
fn rgba8_to_color32(c: Rgba8) -> Color32 {
    Color32::from_rgba_unmultiplied(c.r, c.g, c.b, c.a)
}

/// Caps temp-file base name length so valid filenames near the 255-byte filesystem limit
/// never fail with `ENAMETOOLONG` when `.tmp-<pid>-<seq>` is appended.
fn short_tmp_base(base: &str) -> &str {
    if base.len() > 160 {
        let mut cut = 64.min(base.len());
        while cut > 0 && !base.is_char_boundary(cut) {
            cut -= 1;
        }
        &base[..cut]
    } else {
        base
    }
}

/// Atomic file write (`tmp` -> `flush` -> `sync_all` -> `rename`) that never corrupts `target`
/// if the process crashes mid-save.
///
/// Fails fast if `target` is empty, an existing directory, or marked read-only.
///
/// # Errors
/// Returns [`RecoveryError::Io`] or [`RecoveryError::InjectedCrash`].
pub fn atomic_save_with_fsync(
    target: &Path,
    bytes: &[u8],
    fault: FaultMode,
) -> Result<(), RecoveryError> {
    if target.as_os_str().is_empty() {
        return Err(RecoveryError::Io(std::io::Error::new(
            ErrorKind::InvalidInput,
            "target path must not be empty",
        )));
    }
    if let Ok(sym_meta) = fs::symlink_metadata(target) {
        let resolved = if sym_meta.file_type().is_symlink() {
            fs::metadata(target).ok()
        } else {
            Some(sym_meta)
        };
        if let Some(meta) = resolved {
            if meta.is_dir() {
                return Err(RecoveryError::Io(std::io::Error::new(
                    ErrorKind::IsADirectory,
                    "target path is a directory",
                )));
            }
            if meta.permissions().readonly() {
                return Err(RecoveryError::Io(std::io::Error::new(
                    ErrorKind::PermissionDenied,
                    "target file is read-only",
                )));
            }
        }
    }

    let parent = match target.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let seq = RECOVERY_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let base = target.file_name().map_or(
        std::borrow::Cow::Borrowed("file"),
        std::ffi::OsStr::to_string_lossy,
    );
    let short_base = short_tmp_base(&base);
    let tmp_path = parent.join(format!(".{short_base}.tmp-{pid}-{seq}"));

    let write_res = (|| -> Result<(), RecoveryError> {
        let mut f = match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
        {
            Ok(file) => file,
            Err(e) if e.kind() == ErrorKind::NotFound && parent != Path::new(".") => {
                fs::create_dir_all(parent)?;
                fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&tmp_path)?
            }
            Err(e) => return Err(RecoveryError::Io(e)),
        };
        if fault == FaultMode::CrashMidWrite {
            let half = bytes.len() / 2;
            f.write_all(&bytes[..half])?;
            return Err(RecoveryError::InjectedCrash("mid-write"));
        }
        f.write_all(bytes)?;
        f.flush()?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        if !matches!(err, RecoveryError::InjectedCrash(_)) {
            let _ = fs::remove_file(&tmp_path);
        }
        return Err(err);
    }
    if fault == FaultMode::CrashBeforeRename {
        return Err(RecoveryError::InjectedCrash("before-rename"));
    }
    if let Err(err) = rename_replacing_with_retry(&tmp_path, target) {
        let _ = fs::remove_file(&tmp_path);
        return Err(RecoveryError::Io(err));
    }
    #[cfg(unix)]
    if let Ok(dir) = fs::File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}

/// Subdirectory name under `std::env::temp_dir()` used when the primary recovery directory is
/// unavailable or unwritable.
pub const FALLBACK_RECOVERY_DIR_NAME: &str = "hlouis-sub-edit-recovery";

/// Returns the isolated fallback recovery directory (`<temp_dir>/hlouis-sub-edit-recovery`).
///
/// Using an owned subdirectory instead of bare `%TEMP%` keeps crash recovery isolated from
/// unrelated system temporary files.
#[must_use]
pub fn fallback_recovery_dir() -> PathBuf {
    std::env::temp_dir().join(FALLBACK_RECOVERY_DIR_NAME)
}

/// Result of [`write_recovery_with_fallback_report`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FallbackWriteOutcome {
    /// Exact path where the recovery file was atomically written.
    pub path: PathBuf,
    /// `true` if `primary_target` failed and `fallback_dir` was used instead.
    pub used_fallback: bool,
    /// Error encountered writing `primary_target` when `used_fallback` is `true`.
    pub primary_error: Option<String>,
}

/// Atomically writes `bytes` to `primary_target`, falling back to `fallback_dir/<file_name>`
/// if writing the primary target fails, and reports whether fallback storage was required.
///
/// # Errors
/// Returns [`RecoveryError`] if `primary_target` has no filename or both the primary and fallback
/// writes fail (never silently dropping either error).
pub fn write_recovery_with_fallback_report(
    primary_target: &Path,
    fallback_dir: &Path,
    bytes: &[u8],
) -> Result<FallbackWriteOutcome, RecoveryError> {
    let Some(file_name) = primary_target.file_name() else {
        return Err(RecoveryError::Io(std::io::Error::new(
            ErrorKind::InvalidInput,
            "recovery target path must include a filename",
        )));
    };
    match atomic_save_with_fsync(primary_target, bytes, FaultMode::None) {
        Ok(()) => Ok(FallbackWriteOutcome {
            path: primary_target.to_path_buf(),
            used_fallback: false,
            primary_error: None,
        }),
        Err(primary_err) => {
            if fallback_dir.as_os_str().is_empty() {
                return Err(primary_err);
            }
            let fallback_target = fallback_dir.join(file_name);
            if recovery_dedup_key(&fallback_target) == recovery_dedup_key(primary_target) {
                return Err(primary_err);
            }
            match atomic_save_with_fsync(&fallback_target, bytes, FaultMode::None) {
                Ok(()) => Ok(FallbackWriteOutcome {
                    path: fallback_target,
                    used_fallback: true,
                    primary_error: Some(primary_err.to_string()),
                }),
                Err(fallback_err) => Err(RecoveryError::Io(std::io::Error::other(format!(
                    "primary recovery write to {} failed ({primary_err}); fallback write to {} failed ({fallback_err})",
                    primary_target.display(),
                    fallback_target.display()
                )))),
            }
        }
    }
}

/// Atomically writes `bytes` to `primary_target`, falling back to `fallback_dir/<file_name>`
/// on error, and returns the exact path written.
///
/// # Errors
/// Returns [`RecoveryError`] if `primary_target` has no filename or both writes fail.
pub fn write_recovery_with_fallback(
    primary_target: &Path,
    fallback_dir: &Path,
    bytes: &[u8],
) -> Result<PathBuf, RecoveryError> {
    Ok(write_recovery_with_fallback_report(primary_target, fallback_dir, bytes)?.path)
}

/// Converts an [`autosave::AutosaveError`] into a [`RecoveryError`].
fn map_autosave_err(err: autosave::AutosaveError) -> RecoveryError {
    match err {
        autosave::AutosaveError::Io { source, .. }
        | autosave::AutosaveError::ReadOnlyTarget { source, .. }
        | autosave::AutosaveError::TargetInUse { source, .. }
        | autosave::AutosaveError::DiskFull { source, .. }
        | autosave::AutosaveError::PruneFailed { source, .. }
        | autosave::AutosaveError::WorkerSpawn(source) => RecoveryError::Io(source),
        other => RecoveryError::Io(std::io::Error::other(other.to_string())),
    }
}

/// Builds the unified PID + start-time + millisecond timestamp lock file payload matching
/// [`autosave::write_lock_file`].
fn format_current_lock_payload() -> String {
    use std::fmt::Write as _;
    let pid = std::process::id();
    let ts_ms = std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
    let mut payload = format!("pid={pid}\n");
    if let Some(st) = autosave::current_process_start_time() {
        let _ = writeln!(payload, "start_time={st}");
    }
    let _ = writeln!(payload, "ts={ts_ms:013}");
    payload
}

/// Tracks unclean shutdown via the unified PID + start-time session lock scheme from [`autosave`].
#[derive(Debug, Clone)]
pub struct SessionSentinel {
    marker_path: PathBuf,
    pid_marker_path: PathBuf,
    previous_unclean: Cell<Option<bool>>,
}

impl SessionSentinel {
    /// Creates a sentinel handle pointing to `<autosave_dir>/.hlouis_session.lock` (plus a
    /// per-process fallback sentinel `.hlouis_session.p<pid>.lock` when multiple windows run).
    #[must_use]
    pub fn new(autosave_dir: &Path) -> Self {
        let pid = std::process::id();
        Self {
            marker_path: autosave_dir.join(".hlouis_session.lock"),
            pid_marker_path: autosave_dir.join(format!(".hlouis_session.p{pid}.lock")),
            previous_unclean: Cell::new(None),
        }
    }

    fn autosave_dir(&self) -> &Path {
        self.marker_path.parent().unwrap_or_else(|| Path::new("."))
    }

    fn scan_instance_sentinels(&self) -> Vec<PathBuf> {
        let Ok(entries) = fs::read_dir(self.autosave_dir()) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for entry in entries.flatten() {
            let fname = entry.file_name();
            if let Some(name) = fname.to_str()
                && name.starts_with(".hlouis_session.p")
                && std::path::Path::new(name)
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("lock"))
            {
                out.push(entry.path());
            }
        }
        out
    }

    /// Returns `true` if a previous session exited uncleanly (either the primary sentinel or any
    /// per-instance `.hlouis_session.p<pid>.lock` sentinel has a dead PID / mismatched start time).
    /// Live secondary instances do **not** report an unclean shutdown.
    #[must_use]
    pub fn was_unclean_shutdown(&self) -> bool {
        // The process-wide sentinel has no document owner. A malformed global marker
        // is left untouched and uses a per-PID fallback on start, not a permanent
        // crash alarm on clean restarts. Document markers are handled by SessionLock.
        if matches!(inspect_lock_file(&self.marker_path), LockStatus::Stale) {
            return true;
        }
        self.scan_instance_sentinels()
            .iter()
            .any(|p| matches!(inspect_lock_file(p), LockStatus::Stale))
    }

    /// Returns the pre-start unclean shutdown snapshot captured by [`Self::begin_session`] or
    /// [`Self::mark_session_started`], avoiding the pitfall of re-checking disk after the current
    /// session writes its own live lock.
    #[must_use]
    pub fn previous_unclean_shutdown(&self) -> Option<bool> {
        self.previous_unclean.get()
    }

    /// Returns the PID of another live instance holding a session sentinel, if any.
    #[must_use]
    pub fn live_other_pid(&self) -> Option<u32> {
        let me = std::process::id();
        if let LockStatus::Live { pid, .. } = inspect_lock_file(&self.marker_path)
            && pid != me
        {
            return Some(pid);
        }
        for p in self.scan_instance_sentinels() {
            if let LockStatus::Live { pid, .. } = inspect_lock_file(&p)
                && pid != me
            {
                return Some(pid);
            }
        }
        None
    }

    /// Returns `true` if either the primary sentinel or this process's per-PID sentinel is held by
    /// the current process.
    #[must_use]
    pub fn is_owned_by_current_process(&self) -> bool {
        let me = std::process::id();
        let my_start = autosave::current_process_start_time();
        let matches_me = |p: &Path| match inspect_lock_file(p) {
            LockStatus::Live { pid, start_time } => pid == me && start_time == my_start,
            LockStatus::Absent | LockStatus::Stale | LockStatus::Unknown | LockStatus::Corrupt => {
                false
            }
        };
        matches_me(&self.marker_path) || matches_me(&self.pid_marker_path)
    }

    /// Returns the current [`LockStatus`] of the primary session sentinel.
    #[must_use]
    pub fn status(&self) -> LockStatus {
        inspect_lock_file(&self.marker_path)
    }

    /// Atomically snapshots whether a prior session crashed (`was_unclean_shutdown()`) BEFORE
    /// claiming a live sentinel for the current session, returning that pre-start `unclean` flag.
    ///
    /// # Errors
    /// Returns I/O error if the sentinel cannot be written.
    pub fn begin_session(&self) -> Result<bool, RecoveryError> {
        let unclean = self.was_unclean_shutdown();
        self.mark_session_started()?;
        self.previous_unclean.set(Some(unclean));
        Ok(unclean)
    }

    /// Marks the start of a new session using the unified PID + start-time lock format.
    ///
    /// - Preserves any pre-start `was_unclean_shutdown()` status in [`Self::previous_unclean_shutdown`].
    /// - If another live process already holds `.hlouis_session.lock`, leaves that primary lock intact
    ///   and writes this process's independent `.hlouis_session.p<pid>.lock` marker so multi-window
    ///   shutdowns never drop crash protection for remaining windows.
    /// - Clears stale `.hlouis_session.p*.lock` markers from already-crashed instances once the new
    ///   session claims startup, so subsequent `was_unclean_shutdown()` queries reflect live state.
    ///
    /// # Errors
    /// Returns I/O error if the sentinel cannot be written.
    pub fn mark_session_started(&self) -> Result<(), RecoveryError> {
        if self.previous_unclean.get().is_none() {
            self.previous_unclean.set(Some(self.was_unclean_shutdown()));
        }
        // Clear any stale per-PID sentinels from dead sessions after snapshotting `previous_unclean`
        // (leaving live sibling per-PID sentinels untouched!).
        for p in self.scan_instance_sentinels() {
            if matches!(inspect_lock_file(&p), LockStatus::Stale) {
                let _ = fs::remove_file(&p);
            }
        }
        match inspect_lock_file(&self.marker_path) {
            LockStatus::Live { pid, .. } if pid != std::process::id() => {
                if let Some(parent) = self.pid_marker_path.parent()
                    && !parent.as_os_str().is_empty()
                {
                    fs::create_dir_all(parent)?;
                }
                write_lock_file(&self.pid_marker_path).map_err(map_autosave_err)?;
                return Ok(());
            }
            LockStatus::Absent => {
                if let Some(parent) = self.marker_path.parent()
                    && !parent.as_os_str().is_empty()
                {
                    fs::create_dir_all(parent)?;
                }
                if self.try_claim_absent_lock()? {
                    return Ok(());
                }
                // Another process created the lock concurrently; re-check before replacing.
                let after_race = inspect_lock_file(&self.marker_path);
                if matches!(after_race, LockStatus::Unknown | LockStatus::Corrupt)
                    || matches!(after_race, LockStatus::Live { pid, .. } if pid != std::process::id())
                {
                    write_lock_file(&self.pid_marker_path).map_err(map_autosave_err)?;
                    return Ok(());
                }
            }
            LockStatus::Unknown | LockStatus::Corrupt => {
                write_lock_file(&self.pid_marker_path).map_err(map_autosave_err)?;
                return Ok(());
            }
            LockStatus::Stale | LockStatus::Live { .. } => {}
        }
        write_lock_file(&self.marker_path).map_err(map_autosave_err)?;
        Ok(())
    }

    /// Attempts to atomically claim an absent lock file without overwriting an existing one.
    /// Returns `Ok(true)` if claimed, `Ok(false)` if another file already exists at `marker_path`.
    /// The parent directory must already exist. Unlike startup, this never replaces a stale
    /// marker or removes other session evidence.
    ///
    /// # Errors
    /// Returns an I/O error if the marker could not be written.
    pub fn try_claim_absent_lock(&self) -> Result<bool, RecoveryError> {
        let parent = self.marker_path.parent().unwrap_or_else(|| Path::new("."));
        let seq = RECOVERY_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let tmp_path = parent.join(format!(".hlouis_session.lock.tmp-{pid}-{seq}"));
        let payload = format_current_lock_payload();

        let write_res = (|| -> Result<(), std::io::Error> {
            let mut f = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp_path)?;
            f.write_all(payload.as_bytes())?;
            f.flush()?;
            f.sync_all()?;
            Ok(())
        })();
        if let Err(err) = write_res {
            let _ = fs::remove_file(&tmp_path);
            return Err(RecoveryError::Io(err));
        }

        let link_res = fs::hard_link(&tmp_path, &self.marker_path);
        let _ = fs::remove_file(&tmp_path);
        match link_res {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => Ok(false),
            Err(_) => {
                // Fallback for filesystems without hard-link support (e.g. FAT32/exFAT).
                match fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&self.marker_path)
                {
                    Ok(mut f) => {
                        f.write_all(payload.as_bytes())?;
                        f.flush()?;
                        f.sync_all()?;
                        Ok(true)
                    }
                    Err(e) if e.kind() == ErrorKind::AlreadyExists => Ok(false),
                    Err(e) => Err(RecoveryError::Io(e)),
                }
            }
        }
    }

    /// Removes any sentinel owned by this process on clean shutdown without disturbing other
    /// live or crashed sibling windows' sentinels.
    ///
    /// # Errors
    /// Returns I/O error if removal fails (ignores `NotFound`).
    pub fn mark_clean_shutdown(&self) -> Result<(), RecoveryError> {
        let me = LockOwner {
            pid: std::process::id(),
            start_time: autosave::current_process_start_time(),
            ts: 0,
        };
        remove_lock_file_if_owned(&self.marker_path, &me)?;
        remove_lock_file_if_owned(&self.pid_marker_path, &me)?;
        Ok(())
    }
}

/// Returns `true` if `file_name` is either a standard `.AUTOSAVE.` file or an emergency panic
/// dump matching `*-CRASH-RECOVERY.ass`.
#[must_use]
pub fn is_recoverable_autosave_or_crash_filename(file_name: &str) -> bool {
    is_autosave_or_crash_recovery_filename(file_name)
}

/// Returns `true` if `file_name` is an emergency panic dump matching `*-CRASH-RECOVERY.ass`.
#[must_use]
pub fn is_crash_recovery_dump_filename(file_name: &str) -> bool {
    is_crash_recovery_filename(file_name)
}

/// One recoverable autosave entry discovered in the autosave directory.
#[derive(Debug, Clone)]
pub struct RecoverableEntry {
    pub autosave_path: PathBuf,
    pub original_path: Option<PathBuf>,
    pub modified_unix_secs: u64,
    /// Retain filesystem precision when comparing the file at discard time.
    pub modified: std::time::SystemTime,
    pub event_line_count: usize,
    pub display_name: String,
}

/// Result of scanning an autosave directory, including non-fatal warnings for skipped or
/// unreadable entries so errors are never silently swallowed.
#[derive(Debug, Clone, Default)]
pub struct RecoverableScanReport {
    /// Valid recoverable `.ass` autosaves sorted newest-first.
    pub entries: Vec<RecoverableEntry>,
    /// Human-readable warnings for unreadable, empty, or corrupt files encountered during scan.
    pub warnings: Vec<String>,
}

fn is_known_section_header(trimmed: &[u8]) -> bool {
    trimmed.eq_ignore_ascii_case(b"[Script Info]")
        || trimmed.eq_ignore_ascii_case(b"[Aegisub Project Garbage]")
        || trimmed.eq_ignore_ascii_case(b"[V4+ Styles]")
        || trimmed.eq_ignore_ascii_case(b"[V4 Styles]")
        || trimmed.eq_ignore_ascii_case(b"[Events]")
        || trimmed.eq_ignore_ascii_case(b"[Fonts]")
        || trimmed.eq_ignore_ascii_case(b"[Graphics]")
        || trimmed.eq_ignore_ascii_case(b"[Aegisub Extradata]")
}

#[inline]
fn step_ass_event_count_line(
    line: &[u8],
    in_events: &mut bool,
    in_uuencoded: &mut bool,
    count: &mut usize,
) {
    let Some(&first) = line.first() else {
        return;
    };
    if first == b'[' || first.is_ascii_whitespace() {
        let trimmed = line.trim_ascii();
        if trimmed.len() >= 2 && trimmed[0] == b'[' && trimmed[trimmed.len() - 1] == b']' {
            let valid_header = !*in_uuencoded
                || is_known_section_header(trimmed)
                || trimmed.iter().any(|b| b.is_ascii_lowercase() || *b == b' ');
            if valid_header {
                *in_events = trimmed.eq_ignore_ascii_case(b"[Events]");
                *in_uuencoded = trimmed.eq_ignore_ascii_case(b"[Fonts]")
                    || trimmed.eq_ignore_ascii_case(b"[Graphics]");
                return;
            }
        }
    }
    if *in_events && is_event_line(line) {
        *count += 1;
    }
}

/// Counts `Dialogue:` / `Comment:` lines inside `[Events]` sections without allocating an AST,
/// matching `ass_core::parse_ass` section and prefix rules.
fn count_ass_events_str(text: &str) -> usize {
    let body = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    let mut in_events = false;
    let mut in_uuencoded = false;
    let mut count = 0usize;

    for raw in body.as_bytes().split(|&b| b == b'\n') {
        let line = raw.strip_suffix(b"\r").unwrap_or(raw);
        step_ass_event_count_line(line, &mut in_events, &mut in_uuencoded, &mut count);
    }
    count
}

#[inline]
fn is_event_line(line: &[u8]) -> bool {
    if line.starts_with(b"Dialogue:") || line.starts_with(b"Comment:") {
        return true;
    }
    (line.len() >= 9 && line[..9].eq_ignore_ascii_case(b"Dialogue:"))
        || (line.len() >= 8 && line[..8].eq_ignore_ascii_case(b"Comment:"))
}

/// Validates encoding and counts ASS event lines without full AST construction.
/// Uses zero-allocation SIMD UTF-8 validation on the common UTF-8 path and falls back to
/// [`ass_core::decode_bytes`] for UTF-16 / legacy encodings and corruption detection.
enum StreamCountError {
    Io(std::io::Error),
    Corrupt(&'static str),
}

/// Count whole ASS lines without allocating an AST or copying the chunk.
/// Use specialized byte searches for NUL (encoding/fallback detection) and
/// newline delimiters instead of checking every individual 8-byte word.
/// Validation still applies to all bytes, including lines outside [Events].
#[inline]
fn scan_chunk_and_count_events(
    chunk: &[u8],
    in_events: &mut bool,
    in_uuencoded: &mut bool,
    count: &mut usize,
) -> bool {
    if memchr::memchr(0, chunk).is_some() || std::str::from_utf8(chunk).is_err() {
        return false;
    }

    let mut line_start = 0;
    for newline in memchr::memchr_iter(b'\n', chunk) {
        let raw = &chunk[line_start..newline];
        let line = raw.strip_suffix(b"\r").unwrap_or(raw);
        step_ass_event_count_line(line, in_events, in_uuencoded, count);
        line_start = newline + 1;
    }
    if line_start < chunk.len() {
        let raw = &chunk[line_start..];
        let line = raw.strip_suffix(b"\r").unwrap_or(raw);
        step_ass_event_count_line(line, in_events, in_uuencoded, count);
    }
    true
}

#[cold]
#[inline(never)]
fn fallback_validate_from_start(file: &mut fs::File) -> Result<usize, StreamCountError> {
    use std::io::{Read as _, Seek as _, SeekFrom};

    file.seek(SeekFrom::Start(0))
        .map_err(StreamCountError::Io)?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(StreamCountError::Io)?;
    validate_and_count_ass_events(&bytes).map_err(StreamCountError::Corrupt)
}

fn stream_validate_and_count_ass_events(
    path: &Path,
    expected_len: u64,
    buf: &mut Vec<u8>,
) -> Result<usize, StreamCountError> {
    use std::io::Read as _;

    const CHUNK_CAP: usize = 64 * 1024;
    if buf.len() < CHUNK_CAP {
        *buf = vec![0u8; CHUNK_CAP];
    }

    let mut file = fs::File::open(path).map_err(StreamCountError::Io)?;
    let mut carry = 0usize;
    let mut total_read = 0u64;
    let mut in_events = false;
    let mut in_uuencoded = false;
    let mut count = 0usize;
    let mut first_chunk = true;

    loop {
        let read_cap = CHUNK_CAP - carry;
        let n = file
            .read(&mut buf[carry..CHUNK_CAP])
            .map_err(StreamCountError::Io)?;
        total_read = total_read.saturating_add(n as u64);
        let filled = carry + n;
        // On local files smaller than CHUNK_CAP, a single ReadFile returns the whole file
        // (`n < read_cap && total_read == expected_len`), avoiding a redundant EOF syscall.
        let at_eof = n == 0 || (n < read_cap && total_read == expected_len);
        if at_eof {
            if filled > 0 {
                let mut tail = &buf[..filled];
                if first_chunk {
                    if tail.starts_with(&[0xFF, 0xFE]) || tail.starts_with(&[0xFE, 0xFF]) {
                        return fallback_validate_from_start(&mut file);
                    }
                    if let Some(stripped) = tail.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
                        tail = stripped;
                    }
                }
                if !scan_chunk_and_count_events(tail, &mut in_events, &mut in_uuencoded, &mut count)
                {
                    return fallback_validate_from_start(&mut file);
                }
            }
            break;
        }

        let mut start = 0usize;
        if first_chunk {
            if filled < 3 {
                carry = filled;
                continue;
            }
            first_chunk = false;
            if buf[..filled].starts_with(&[0xFF, 0xFE]) || buf[..filled].starts_with(&[0xFE, 0xFF])
            {
                return fallback_validate_from_start(&mut file);
            }
            if buf[..filled].starts_with(&[0xEF, 0xBB, 0xBF]) {
                start = 3;
            }
        }

        let Some(rel_last_nl) = buf[start..filled].iter().rposition(|&b| b == b'\n') else {
            if filled == CHUNK_CAP {
                return fallback_validate_from_start(&mut file);
            }
            if start > 0 {
                buf.copy_within(start..filled, 0);
            }
            carry = filled - start;
            continue;
        };

        let end_nl = start + rel_last_nl;
        let complete = &buf[start..end_nl];
        if !scan_chunk_and_count_events(complete, &mut in_events, &mut in_uuencoded, &mut count) {
            return fallback_validate_from_start(&mut file);
        }

        let next_start = end_nl + 1;
        carry = filled - next_start;
        if carry > 0 {
            buf.copy_within(next_start..filled, 0);
        }
    }
    Ok(count)
}

#[inline]
fn is_candidate_ass_name_bytes(bytes: &[u8]) -> bool {
    if bytes.first() == Some(&b'.') {
        return false;
    }
    let Some(ext) = bytes.last_chunk::<4>() else {
        return false;
    };
    if !ext.eq_ignore_ascii_case(b".ass") {
        return false;
    }
    if bytes.len() >= 8 && bytes[bytes.len() - 8..bytes.len() - 4].eq_ignore_ascii_case(b".tmp") {
        return false;
    }
    !bytes.windows(5).any(|w| w.eq_ignore_ascii_case(b".tmp-"))
}

/// Inspects an eligible script, appending non-fatal warnings for unreadable, empty,
/// or corrupt files. Reject names before converting strings, getting metadata, or opening a payload.
fn inspect_recoverable_entry(
    dir_entry: &fs::DirEntry,
    file_name: OsString,
    read_buf: &mut Vec<u8>,
    warnings: &mut Vec<String>,
    include_name: &mut impl FnMut(&str) -> bool,
) -> Option<RecoverableEntry> {
    if !is_candidate_ass_name_bytes(file_name.as_encoded_bytes()) {
        return None;
    }
    let file_name = file_name
        .into_string()
        .unwrap_or_else(|name| name.to_string_lossy().into_owned());
    if !include_name(&file_name) {
        return None;
    }
    let path = dir_entry.path();
    let meta = match dir_entry.metadata() {
        Ok(m) => m,
        Err(e) => {
            warnings.push(format!(
                "could not inspect metadata for {}: {e}",
                path.display()
            ));
            return None;
        }
    };
    if !meta.is_file() {
        return None;
    }
    if meta.len() == 0 {
        warnings.push(format!("skipped empty autosave {}", path.display()));
        return None;
    }
    let modified = match meta.modified() {
        Ok(t) => t,
        Err(e) => {
            warnings.push(format!(
                "could not read modification time for {}: {e}",
                path.display()
            ));
            return None;
        }
    };
    let modified_unix_secs = match modified.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_secs(),
        Err(e) => {
            warnings.push(format!(
                "autosave {} has pre-epoch modification time ({e})",
                path.display()
            ));
            0
        }
    };
    let event_line_count = match stream_validate_and_count_ass_events(&path, meta.len(), read_buf) {
        Ok(c) => c,
        Err(StreamCountError::Io(e)) => {
            warnings.push(format!("could not read autosave {}: {e}", path.display()));
            return None;
        }
        Err(StreamCountError::Corrupt(reason)) => {
            warnings.push(format!(
                "skipped corrupt autosave {} ({reason})",
                path.display()
            ));
            return None;
        }
    };
    Some(RecoverableEntry {
        autosave_path: path,
        original_path: None,
        modified_unix_secs,
        modified,
        event_line_count,
        display_name: file_name,
    })
}

/// Scans `autosave_dir` for `.ass` autosave files (ignoring dotfiles and `.tmp` crash remnants),
/// returning entries sorted newest-first along with non-fatal warnings for any unreadable, empty,
/// or corrupt `.ass` files encountered.
///
/// # Errors
/// Returns I/O error if the directory itself cannot be read (a missing directory returns an empty
/// report).
pub fn scan_recoverable_scripts(
    autosave_dir: &Path,
) -> Result<RecoverableScanReport, RecoveryError> {
    let (mut locks, scripts) = autosave::RecoveryLockIndex::scan_with_script_entries(autosave_dir)
        .map_err(map_autosave_err)?;
    let mut report = RecoverableScanReport::default();
    let mut read_buf = Vec::new();
    for (entry, name) in scripts {
        if let Some(entry) = inspect_recoverable_entry(
            &entry,
            name,
            &mut read_buf,
            &mut report.warnings,
            &mut |name| locks.may_offer_name(name, None),
        ) {
            report.entries.push(entry);
        }
    }
    report.warnings.extend_from_slice(locks.warnings());
    sort_recovery_entries(&mut report.entries);
    Ok(report)
}

/// Like the full recovery scan, but lets the caller narrow the recognized snapshot set.
/// Neither name check reads the payload, and a caller cannot make an ordinary ASS a snapshot.
///
/// # Errors
/// Returns I/O error if the directory cannot be read (missing directories are empty).
pub fn scan_recoverable_scripts_filtered(
    autosave_dir: &Path,
    mut include_name: impl FnMut(&str) -> bool,
) -> Result<RecoverableScanReport, RecoveryError> {
    let read_dir = match fs::read_dir(autosave_dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(RecoverableScanReport::default()),
        Err(e) => return Err(RecoveryError::Io(e)),
    };

    let mut report = RecoverableScanReport::default();
    let mut read_buf = Vec::new();
    for dir_entry in read_dir {
        let dir_entry = match dir_entry {
            Ok(e) => e,
            Err(e) => {
                report.warnings.push(format!(
                    "could not read directory entry in {}: {e}",
                    autosave_dir.display()
                ));
                continue;
            }
        };
        if let Some(entry) = inspect_recoverable_entry(
            &dir_entry,
            dir_entry.file_name(),
            &mut read_buf,
            &mut report.warnings,
            &mut |name| is_recoverable_autosave_or_crash_filename(name) && include_name(name),
        ) {
            report.entries.push(entry);
        }
    }
    sort_recovery_entries(&mut report.entries);
    Ok(report)
}

fn sort_recovery_entries(entries: &mut [RecoverableEntry]) {
    entries.sort_by(|a, b| {
        b.modified_unix_secs
            .cmp(&a.modified_unix_secs)
            .then_with(|| b.display_name.cmp(&a.display_name))
    });
}

fn recovery_dedup_key(path: &Path) -> PathBuf {
    let resolved = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    #[cfg(windows)]
    {
        PathBuf::from(resolved.to_string_lossy().to_uppercase())
    }
    #[cfg(not(windows))]
    {
        resolved
    }
}

/// Combined startup recovery scan across primary and fallback directories from a single
/// `read_dir` enumeration per directory.
#[derive(Debug, Clone, Default)]
pub struct MultiDirRecoveryScan {
    /// Deduplicated valid recoverable `.ass` snapshots sorted newest-first.
    pub entries: Vec<RecoverableEntry>,
    /// `true` if any scanned directory contained a stale `.hlouis_session*.lock` sentinel.
    pub unclean_session_detected: bool,
    /// Non-fatal warnings for unreadable directories/entries or skipped corrupt snapshots.
    pub warnings: Vec<String>,
}

fn scan_one_recovery_dir(
    dir: &Path,
    read_buf: &mut Vec<u8>,
    seen_files: &mut HashSet<PathBuf>,
    report: &mut MultiDirRecoveryScan,
    own_main: Option<&autosave::SessionLock>,
    own_second: Option<&autosave::SessionLock>,
) -> Result<bool, RecoveryError> {
    let (mut locks, scripts) =
        autosave::RecoveryLockIndex::scan_with_script_entries(dir).map_err(map_autosave_err)?;
    let dir_present = !locks.dir_missing();
    if locks.has_stale_session_sentinel() {
        report.unclean_session_detected = true;
    }
    for (entry, name) in scripts {
        if let Some(recovered) = inspect_recoverable_entry(
            &entry,
            name,
            read_buf,
            &mut report.warnings,
            &mut |file_name| {
                let own = if autosave::is_second_sub_autosave_filename(file_name) {
                    own_second
                } else {
                    own_main
                };
                locks.may_offer_name(file_name, own)
                    && seen_files.insert(recovery_dedup_key(&entry.path()))
            },
        ) {
            report.entries.push(recovered);
        }
    }
    report.warnings.extend_from_slice(locks.warnings());
    Ok(dir_present)
}

/// Scans every unique non-empty directory in `dirs` in a single `read_dir` pass per directory,
/// collecting lock markers, stale `.hlouis_session*.lock` sentinels, and deduplicated snapshots.
///
/// Missing directories are skipped cleanly. If one directory is unreadable while another succeeds,
/// the error is recorded in [`MultiDirRecoveryScan::warnings`] and recovery continues with the
/// readable directory.
///
/// # Errors
/// Returns [`RecoveryError`] only if no directory could be read and at least one directory failed.
pub fn scan_recovery_dirs_single_pass<I, P>(dirs: I) -> Result<MultiDirRecoveryScan, RecoveryError>
where
    I: IntoIterator<Item = P>,
    P: AsRef<Path>,
{
    scan_recovery_dirs_single_pass_for_sessions(dirs, None, None)
}

/// Variant of [`scan_recovery_dirs_single_pass`] that also treats snapshots belonging to the
/// caller's active `own_main` / `own_second` session locks as inspectable (matching legacy
/// single-directory recovery discovery warnings for corrupt snapshots).
///
/// # Errors
/// Returns [`RecoveryError`] only if no directory could be read and at least one directory failed.
pub fn scan_recovery_dirs_single_pass_for_sessions<I, P>(
    dirs: I,
    own_main: Option<&autosave::SessionLock>,
    own_second: Option<&autosave::SessionLock>,
) -> Result<MultiDirRecoveryScan, RecoveryError>
where
    I: IntoIterator<Item = P>,
    P: AsRef<Path>,
{
    let mut scan = MultiDirRecoveryScan::default();
    let mut seen_dirs = HashSet::new();
    let mut seen_files = HashSet::new();
    let mut read_buf = Vec::new();
    let mut any_readable = false;
    let mut first_err: Option<RecoveryError> = None;

    for dir_ref in dirs {
        let dir = dir_ref.as_ref();
        if dir.as_os_str().is_empty() || !seen_dirs.insert(recovery_dedup_key(dir)) {
            continue;
        }
        match scan_one_recovery_dir(
            dir,
            &mut read_buf,
            &mut seen_files,
            &mut scan,
            own_main,
            own_second,
        ) {
            Ok(dir_present) => {
                if dir_present {
                    any_readable = true;
                }
            }
            Err(err) => {
                scan.warnings.push(format!(
                    "could not scan recovery directory {}: {err}",
                    dir.display()
                ));
                if first_err.is_none() {
                    first_err = Some(err);
                }
            }
        }
    }

    if !any_readable && let Some(err) = first_err {
        return Err(err);
    }

    sort_recovery_entries(&mut scan.entries);
    Ok(scan)
}

/// Scans multiple directories (e.g. primary `autosave_dir` and [`fallback_recovery_dir()`]) and
/// returns deduplicated recoverable `.ass` entries sorted newest-first plus accumulated warnings.
///
/// # Errors
/// Returns [`RecoveryError`] if no directory could be read and at least one failed.
pub fn scan_recoverable_scripts_in_dirs<I, P>(
    dirs: I,
) -> Result<RecoverableScanReport, RecoveryError>
where
    I: IntoIterator<Item = P>,
    P: AsRef<Path>,
{
    let scan = scan_recovery_dirs_single_pass(dirs)?;
    Ok(RecoverableScanReport {
        entries: scan.entries,
        warnings: scan.warnings,
    })
}

/// Convenience wrapper over [`scan_recoverable_scripts_in_dirs`] returning only the deduplicated
/// recoverable entries.
///
/// # Errors
/// Returns [`RecoveryError`] if no directory could be read and at least one failed.
pub fn list_recoverable_scripts_in_dirs<I, P>(
    dirs: I,
) -> Result<Vec<RecoverableEntry>, RecoveryError>
where
    I: IntoIterator<Item = P>,
    P: AsRef<Path>,
{
    Ok(scan_recoverable_scripts_in_dirs(dirs)?.entries)
}

/// Scans `autosave_dir` for `.ass` autosave files (ignoring `.tmp` crash remnants), returning
/// entries sorted newest-first with event counts and timestamps.
///
/// For non-fatal warnings about skipped unreadable, empty, or corrupt files, call
/// [`scan_recoverable_scripts`].
///
/// # Errors
/// Returns I/O error if the directory cannot be read.
pub fn list_recoverable_scripts(
    autosave_dir: &Path,
) -> Result<Vec<RecoverableEntry>, RecoveryError> {
    Ok(scan_recoverable_scripts(autosave_dir)?.entries)
}

/// Purges transient unsaved `Untitled` autosave entries created by the cleanly exiting process
/// without disturbing named or path-namespaced subtitle autosave history.
///
/// Intended to run alongside [`SessionSentinel::mark_clean_shutdown`] on clean exit so reopening
/// after closing an untitled session does not trigger false-positive crash recovery prompts.
///
/// # Errors
/// Returns [`RecoveryError::Io`] if `autosave_dir` cannot be inspected or an untitled autosave
/// file cannot be removed.
pub fn purge_clean_untitled_markers(autosave_dir: &Path) -> Result<usize, RecoveryError> {
    cleanup_untitled_autosaves(autosave_dir).map_err(|err| match err {
        AutosaveError::ReadOnlyTarget { source, .. }
        | AutosaveError::TargetInUse { source, .. }
        | AutosaveError::DiskFull { source, .. }
        | AutosaveError::Io { source, .. }
        | AutosaveError::PruneFailed { source, .. }
        | AutosaveError::WorkerSpawn(source) => RecoveryError::Io(source),
        other => RecoveryError::Io(std::io::Error::other(other.to_string())),
    })
}

/// Removes confirmed-dead temporary `.tmp-*`, `.tmp.*`, and font-staging files in
/// `autosave_dir`, preserving live processes' temporary files and unrelated files.
///
/// # Errors
/// Returns [`RecoveryError::Io`] if the directory cannot be read or removal fails.
pub fn cleanup_stale_temp_files(autosave_dir: &Path) -> Result<usize, RecoveryError> {
    autosave::cleanup_stale_temp_files(autosave_dir).map_err(map_autosave_err)
}

/// Removes confirmed-dead temporary files across all unique directories in `dirs` (for example
/// primary `autosave_dir`, `backup_dir`, and [`fallback_recovery_dir()`]).
///
/// # Errors
/// Returns the first [`RecoveryError`] encountered while scanning or removing confirmed-dead
/// temporary files after sweeping all readable directories.
pub fn cleanup_stale_temp_files_in_dirs<I, P>(dirs: I) -> Result<usize, RecoveryError>
where
    I: IntoIterator<Item = P>,
    P: AsRef<Path>,
{
    autosave::cleanup_stale_temp_files_in_dirs(dirs).map_err(map_autosave_err)
}

/// One line in a unified diff preview between the on-disk file and the recovered autosave.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffLine {
    Same(String),
    Removed(String),
    Added(String),
}

/// Zero-allocation byte-level line iterator matching `str::lines()` semantics (`\n` and `\r\n`).
#[derive(Clone)]
struct ByteLines<'a>(&'a [u8]);

fn validate_and_count_ass_events(bytes: &[u8]) -> Result<usize, &'static str> {
    let (decoded, enc) = ass_core::decode_bytes_cow(bytes);
    if enc.had_errors {
        return Err("encoding contained invalid byte sequences");
    }
    Ok(count_ass_events_str(&decoded))
}

impl<'a> Iterator for ByteLines<'a> {
    type Item = &'a [u8];

    #[inline]
    fn next(&mut self) -> Option<&'a [u8]> {
        if self.0.is_empty() {
            return None;
        }
        let (line, rest) = match self.0.iter().position(|&b| b == b'\n') {
            Some(pos) => {
                let line = &self.0[..pos];
                let line = line.strip_suffix(b"\r").unwrap_or(line);
                (line, &self.0[pos + 1..])
            }
            None => (self.0, &b""[..]),
        };
        self.0 = rest;
        Some(line)
    }
}

/// Counts lines in `bytes` matching `str::lines().count()` without allocating.
#[inline]
fn count_byte_lines(bytes: &[u8]) -> usize {
    if bytes.is_empty() {
        return 0;
    }
    memchr::memchr_iter(b'\n', bytes).count() + usize::from(bytes.last() != Some(&b'\n'))
}

#[inline]
fn next_logical_line(bytes: &[u8], pos: usize) -> (&[u8], usize) {
    match memchr::memchr(b'\n', &bytes[pos..]) {
        Some(rel) => {
            let end = pos + rel;
            let line_end = if end > pos && bytes[end - 1] == b'\r' {
                end - 1
            } else {
                end
            };
            (&bytes[pos..line_end], end + 1)
        }
        None => (&bytes[pos..], bytes.len()),
    }
}

/// Finds the byte offsets `(pa, pb)` immediately after all identical leading logical lines of
/// `a` and `b` (matching `str::lines()` across mixed `\r\n` and `\n`), using 32-byte chunked
/// word comparisons on the byte-identical prefix before falling back to logical line comparison.
#[inline]
fn common_line_prefix_offsets(a: &[u8], b: &[u8]) -> (usize, usize) {
    let min_len = a.len().min(b.len());
    let mut i = 0usize;
    let (chunks_a, _) = a[..min_len].as_chunks::<32>();
    let (chunks_b, _) = b[..min_len].as_chunks::<32>();
    for (ca, cb) in chunks_a.iter().zip(chunks_b.iter()) {
        if ca != cb {
            break;
        }
        i += 32;
    }
    while i < min_len && a[i] == b[i] {
        i += 1;
    }
    let base = match memchr::memrchr(b'\n', &a[..i]) {
        Some(nl) => nl + 1,
        None => 0,
    };
    let mut pa = base;
    let mut pb = base;
    while pa < a.len() && pb < b.len() {
        let (la, next_a) = next_logical_line(a, pa);
        let (lb, next_b) = next_logical_line(b, pb);
        if la != lb {
            break;
        }
        pa = next_a;
        pb = next_b;
    }
    (pa, pb)
}

/// Computes the byte length of the longest common trailing whole-line suffix between `a` and `b`.
#[inline]
fn common_line_suffix_len(a: &[u8], b: &[u8]) -> usize {
    let a_len = a.len();
    let b_len = b.len();
    let min_len = a_len.min(b_len);
    let mut s = 0usize;
    while s + 32 <= min_len && a[a_len - s - 32..a_len - s] == b[b_len - s - 32..b_len - s] {
        s += 32;
    }
    while s < min_len && a[a_len - 1 - s] == b[b_len - 1 - s] {
        s += 1;
    }
    if s == 0 {
        return 0;
    }
    let cut_a = a_len - s;
    let cut_b = b_len - s;
    let aligned_a = cut_a == 0 || a[cut_a - 1] == b'\n';
    let aligned_b = cut_b == 0 || b[cut_b - 1] == b'\n';
    if aligned_a && aligned_b {
        return s;
    }
    // Advance past the partial differing line to the next whole line boundary shared by both slices.
    memchr::memchr(b'\n', &a[cut_a..]).map_or(0, |nl| s - (nl + 1))
}

/// Computes a concise line-by-line diff preview between `disk_text` and `autosave_text`.
///
/// Streams common leading lines in a single pass with no intermediate allocations, trims common
/// trailing lines, and uses bounded lookahead resynchronization so single-line insertions or
/// deletions do not cascade into false diffs across the rest of the script.
#[must_use]
pub fn compute_line_diff(disk_text: &str, autosave_text: &str) -> Vec<DiffLine> {
    let a_bytes = disk_text.as_bytes();
    let b_bytes = autosave_text.as_bytes();
    let (pre_a, pre_b) = common_line_prefix_offsets(a_bytes, b_bytes);
    let disk_tail = &disk_text[pre_a..];
    let auto_tail = &autosave_text[pre_b..];
    let suf = common_line_suffix_len(disk_tail.as_bytes(), auto_tail.as_bytes());

    let prefix_str = &disk_text[..pre_a];
    let disk_mid = &disk_tail[..disk_tail.len() - suf];
    let auto_mid = &auto_tail[..auto_tail.len() - suf];
    let suffix_str = &disk_tail[disk_tail.len() - suf..];

    let cap = count_byte_lines(prefix_str.as_bytes())
        + count_byte_lines(disk_mid.as_bytes()).max(count_byte_lines(auto_mid.as_bytes()))
        + count_byte_lines(suffix_str.as_bytes());
    let mut out = Vec::with_capacity(cap);

    out.extend(prefix_str.lines().map(|l| DiffLine::Same(l.to_owned())));
    match (disk_mid.is_empty(), auto_mid.is_empty()) {
        (true, true) => {}
        (true, false) => out.extend(auto_mid.lines().map(|l| DiffLine::Added(l.to_owned()))),
        (false, true) => out.extend(disk_mid.lines().map(|l| DiffLine::Removed(l.to_owned()))),
        (false, false) => push_diverging_mid_diff(disk_mid, auto_mid, &mut out),
    }
    out.extend(suffix_str.lines().map(|l| DiffLine::Same(l.to_owned())));
    out
}

fn push_diverging_mid_diff(disk_mid: &str, auto_mid: &str, out: &mut Vec<DiffLine>) {
    const LOOKAHEAD: usize = 32;

    let mut a_iter = disk_mid.lines();
    let mut b_iter = auto_mid.lines();
    let (first_a, first_b) = loop {
        match (a_iter.next(), b_iter.next()) {
            (Some(la), Some(lb)) if la == lb => out.push(DiffLine::Same(la.to_owned())),
            (Some(la), None) => {
                out.push(DiffLine::Removed(la.to_owned()));
                out.extend(a_iter.map(|l| DiffLine::Removed(l.to_owned())));
                return;
            }
            (None, Some(lb)) => {
                out.push(DiffLine::Added(lb.to_owned()));
                out.extend(b_iter.map(|l| DiffLine::Added(l.to_owned())));
                return;
            }
            (None, None) => return,
            (Some(la), Some(lb)) => break (la, lb),
        }
    };

    let a_rem: Vec<&str> = std::iter::once(first_a).chain(a_iter).collect();
    let b_rem: Vec<&str> = std::iter::once(first_b).chain(b_iter).collect();

    // Trim common suffix lines without copying the tail `Vec<&str>`.
    let mut suffix_len = 0usize;
    while suffix_len < a_rem.len()
        && suffix_len < b_rem.len()
        && a_rem[a_rem.len() - 1 - suffix_len] == b_rem[b_rem.len() - 1 - suffix_len]
    {
        suffix_len += 1;
    }
    let a_mid_end = a_rem.len() - suffix_len;
    let b_mid_end = b_rem.len() - suffix_len;
    let a_slice = &a_rem[..a_mid_end];
    let b_slice = &b_rem[..b_mid_end];
    let mid_suffix = &a_rem[a_mid_end..];

    // Bounded lookahead resynchronization across the differing middle region.
    let mut ai = 0usize;
    let mut bi = 0usize;
    while ai < a_slice.len() && bi < b_slice.len() {
        if a_slice[ai] == b_slice[bi] {
            out.push(DiffLine::Same(a_slice[ai].to_owned()));
            ai += 1;
            bi += 1;
            continue;
        }
        let max_a = (ai + LOOKAHEAD).min(a_slice.len());
        let max_b = (bi + LOOKAHEAD).min(b_slice.len());
        let found_in_b = b_slice[bi + 1..max_b]
            .iter()
            .position(|&l| l == a_slice[ai]);
        let found_in_a = a_slice[ai + 1..max_a]
            .iter()
            .position(|&l| l == b_slice[bi]);

        match (found_in_a, found_in_b) {
            (Some(da), Some(db)) if da <= db => {
                out.extend(
                    a_slice[ai..=ai + da]
                        .iter()
                        .map(|&l| DiffLine::Removed(l.to_owned())),
                );
                ai += da + 1;
            }
            (_, Some(db)) => {
                out.extend(
                    b_slice[bi..=bi + db]
                        .iter()
                        .map(|&l| DiffLine::Added(l.to_owned())),
                );
                bi += db + 1;
            }
            (Some(da), None) => {
                out.extend(
                    a_slice[ai..=ai + da]
                        .iter()
                        .map(|&l| DiffLine::Removed(l.to_owned())),
                );
                ai += da + 1;
            }
            (None, None) => {
                out.push(DiffLine::Removed(a_slice[ai].to_owned()));
                out.push(DiffLine::Added(b_slice[bi].to_owned()));
                ai += 1;
                bi += 1;
            }
        }
    }
    out.extend(
        a_slice[ai..]
            .iter()
            .map(|&l| DiffLine::Removed(l.to_owned())),
    );
    out.extend(b_slice[bi..].iter().map(|&l| DiffLine::Added(l.to_owned())));
    out.extend(mid_suffix.iter().map(|&l| DiffLine::Same(l.to_owned())));
}

/// Counts changed lines without allocating (hot-path summary helper).
///
/// Trims common leading/trailing lines in SIMD-sized chunks and uses bounded lookahead
/// resynchronization on the changed middle span so single-line insertions or deletions do not
/// cascade across trailing lines.
#[must_use]
pub fn count_diff_lines(disk_text: &str, autosave_text: &str) -> usize {
    if disk_text == autosave_text {
        return 0;
    }
    let a_bytes = disk_text.as_bytes();
    let b_bytes = autosave_text.as_bytes();
    let (start_a, start_b) = common_line_prefix_offsets(a_bytes, b_bytes);
    let a_tail = &a_bytes[start_a..];
    let b_tail = &b_bytes[start_b..];
    if a_tail.is_empty() {
        return count_byte_lines(b_tail);
    }
    if b_tail.is_empty() {
        return count_byte_lines(a_tail);
    }
    count_diff_lines_mid(a_tail, b_tail)
}

#[cold]
#[inline(never)]
fn count_diff_lines_mid(a_tail: &[u8], b_tail: &[u8]) -> usize {
    const LOOKAHEAD: usize = 32;

    let suf = common_line_suffix_len(a_tail, b_tail);
    let a_mid = &a_tail[..a_tail.len() - suf];
    let b_mid = &b_tail[..b_tail.len() - suf];
    if a_mid.is_empty() {
        return count_byte_lines(b_mid);
    }
    if b_mid.is_empty() {
        return count_byte_lines(a_mid);
    }

    let mut a = ByteLines(a_mid);
    let mut b = ByteLines(b_mid);
    let mut changed = 0usize;
    loop {
        let a_snap = a.clone();
        let b_snap = b.clone();
        match (a.next(), b.next()) {
            (Some(la), Some(lb)) => {
                if la == lb {
                    continue;
                }
                let mut found_in_b = None;
                let mut peek_b = b.clone();
                for db in 0..LOOKAHEAD {
                    let Some(lb_ahead) = peek_b.next() else {
                        break;
                    };
                    if lb_ahead == la {
                        found_in_b = Some(db);
                        break;
                    }
                }
                let mut found_in_a = None;
                let mut peek_a = a.clone();
                for da in 0..LOOKAHEAD {
                    let Some(la_ahead) = peek_a.next() else {
                        break;
                    };
                    if la_ahead == lb {
                        found_in_a = Some(da);
                        break;
                    }
                }
                match (found_in_a, found_in_b) {
                    (Some(da), Some(db)) if da <= db => {
                        for _ in 0..da {
                            let _ = a.next();
                        }
                        b = b_snap;
                        changed += da + 1;
                    }
                    (_, Some(db)) => {
                        for _ in 0..db {
                            let _ = b.next();
                        }
                        a = a_snap;
                        changed += db + 1;
                    }
                    (Some(da), None) => {
                        for _ in 0..da {
                            let _ = a.next();
                        }
                        b = b_snap;
                        changed += da + 1;
                    }
                    (None, None) => {
                        changed += 1;
                    }
                }
            }
            (Some(_), None) => {
                changed += 1 + count_byte_lines(a.0);
                break;
            }
            (None, Some(_)) => {
                changed += 1 + count_byte_lines(b.0);
                break;
            }
            (None, None) => break,
        }
    }
    changed
}

/// Restores `entry.autosave_path` to `destination` atomically using [`atomic_save_with_fsync`].
///
/// # Errors
/// Returns [`RecoveryError`] on read or write failure.
pub fn restore_entry(entry: &RecoverableEntry, destination: &Path) -> Result<(), RecoveryError> {
    if !entry
        .autosave_path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(is_recoverable_autosave_or_crash_filename)
    {
        return Err(RecoveryError::Io(std::io::Error::new(
            ErrorKind::InvalidInput,
            "not a recognized autosave or crash-recovery snapshot",
        )));
    }
    let bytes = fs::read(&entry.autosave_path)?;
    atomic_save_with_fsync(destination, &bytes, FaultMode::None)?;
    Ok(())
}

/// Discards `entry.autosave_path` from disk.
///
/// # Errors
/// Returns [`RecoveryError`] if deletion fails.
pub fn discard_entry(entry: &RecoverableEntry) -> Result<(), RecoveryError> {
    let candidate = autosave::RecoveryCandidate {
        path: entry.autosave_path.clone(),
        modified: entry.modified,
    };
    match autosave::discard_snapshot(&candidate, None).map_err(map_autosave_err)? {
        autosave::DiscardOutcome::Removed | autosave::DiscardOutcome::Missing => Ok(()),
        autosave::DiscardOutcome::Protected => Err(RecoveryError::Io(std::io::Error::new(
            ErrorKind::PermissionDenied,
            "recovery snapshot ownership or modification time changed",
        ))),
    }
}

/// Discards `entry.autosave_path` from disk only if its parent directory matches one of
/// `allowed_dirs` (e.g., primary `autosave_dir` or [`fallback_recovery_dir()`]), refusing to delete
/// files in arbitrary directories such as bare `%TEMP%`.
///
/// # Errors
/// Returns [`RecoveryError`] if the path is outside `allowed_dirs`, ownership changed, or
/// deletion fails.
pub fn discard_entry_in_allowed_dirs(
    entry: &RecoverableEntry,
    allowed_dirs: &[&Path],
) -> Result<(), RecoveryError> {
    let candidate = autosave::RecoveryCandidate {
        path: entry.autosave_path.clone(),
        modified: entry.modified,
    };
    match autosave::discard_snapshot_in_allowed_dirs(&candidate, None, allowed_dirs)
        .map_err(map_autosave_err)?
    {
        autosave::DiscardOutcome::Removed | autosave::DiscardOutcome::Missing => Ok(()),
        autosave::DiscardOutcome::Protected => Err(RecoveryError::Io(std::io::Error::new(
            ErrorKind::PermissionDenied,
            "recovery snapshot ownership changed or sits outside allowed recovery directories",
        ))),
    }
}

/// Discards every entry in `entries` whose parent belongs to `allowed_dirs`, collecting per-file
/// failures instead of stopping early or unlinking outside owned recovery directories.
#[must_use]
pub fn discard_all_entries_in_allowed_dirs(
    entries: &[RecoverableEntry],
    allowed_dirs: &[&Path],
) -> Vec<(PathBuf, RecoveryError)> {
    let mut errors = Vec::new();
    for entry in entries {
        if let Err(err) = discard_entry_in_allowed_dirs(entry, allowed_dirs) {
            errors.push((entry.autosave_path.clone(), err));
        }
    }
    errors
}

/// Discards every entry in `entries`, returning any per-file failures instead of stopping early
/// or silently ignoring errors.
#[must_use]
pub fn discard_all_entries(entries: &[RecoverableEntry]) -> Vec<(PathBuf, RecoveryError)> {
    let mut errors = Vec::new();
    for entry in entries {
        if let Err(err) = discard_entry(entry) {
            errors.push((entry.autosave_path.clone(), err));
        }
    }
    errors
}

/// Formats a Unix timestamp (seconds since 1970-01-01 UTC) as `YYYY-MM-DD HH:MM:SS UTC`.
/// Returns `"unknown time"` when `unix_secs == 0`.
#[must_use]
pub fn format_unix_timestamp(unix_secs: u64) -> String {
    if unix_secs == 0 {
        return "unknown time".to_owned();
    }
    let days = (unix_secs / 86_400).cast_signed();
    let secs_of_day = unix_secs % 86_400;
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;

    // Howard Hinnant's civil-from-days algorithm (exact proleptic Gregorian calendar).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097).cast_unsigned();
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe.cast_signed() + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(month <= 2);

    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02} UTC")
}

/// Action returned by [`show_recovery_dialog`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryDialogAction {
    None,
    Restore(usize),
    Discard(usize),
    Close,
}

/// State for the egui Crash Recovery dialog.
#[derive(Debug, Clone, Default)]
pub struct RecoveryDialogState {
    pub entries: Vec<RecoverableEntry>,
    pub selected: usize,
    pub diff_preview: Vec<DiffLine>,
}

/// Renders the right-hand diff preview pane with summary counts and theme-tokenized colors.
fn render_diff_preview_pane(
    ui: &mut Ui,
    diff_preview: &[DiffLine],
    catalog: &Catalog,
    removed_color: Color32,
    added_color: Color32,
) {
    ui.vertical(|ui| {
        ui.set_min_width(320.0);
        let added = diff_preview
            .iter()
            .filter(|d| matches!(d, DiffLine::Added(_)))
            .count();
        let removed = diff_preview
            .iter()
            .filter(|d| matches!(d, DiffLine::Removed(_)))
            .count();
        let diff_heading = catalog
            .get("recovery-diff-preview")
            .unwrap_or("Diff vs. Disk");
        if added > 0 || removed > 0 {
            ui.label(format!("{diff_heading} (+{added} / -{removed})"));
        } else {
            ui.label(diff_heading);
        }
        ScrollArea::vertical()
            .id_salt("recovery_diff_preview")
            .max_height(200.0)
            .show(ui, |ui| {
                if diff_preview.is_empty() {
                    let no_diff = catalog
                        .get("recovery-no-diff")
                        .unwrap_or("(No differences from disk)");
                    ui.label(RichText::new(no_diff).weak());
                } else {
                    for line in diff_preview {
                        match line {
                            DiffLine::Same(s) => {
                                ui.monospace(format!("  {s}"));
                            }
                            DiffLine::Removed(s) => {
                                ui.label(
                                    RichText::new(format!("- {s}"))
                                        .monospace()
                                        .color(removed_color),
                                );
                            }
                            DiffLine::Added(s) => {
                                ui.label(
                                    RichText::new(format!("+ {s}"))
                                        .monospace()
                                        .color(added_color),
                                );
                            }
                        }
                    }
                }
            });
    });
}

/// Renders the egui Crash Recovery dialog with list, diff preview, Restore, and Discard controls.
pub fn show_recovery_dialog(
    ui: &mut Ui,
    state: &mut RecoveryDialogState,
    catalog: &Catalog,
) -> RecoveryDialogAction {
    show_recovery_dialog_with_warnings(ui, state, &[], catalog)
}

/// Renders the egui Crash Recovery dialog, optionally displaying non-fatal scan warnings from
/// [`scan_recoverable_scripts`], using active theme visuals and [`theme::Palette`] tokens.
pub fn show_recovery_dialog_with_warnings(
    ui: &mut Ui,
    state: &mut RecoveryDialogState,
    warnings: &[String],
    catalog: &Catalog,
) -> RecoveryDialogAction {
    let mut action = RecoveryDialogAction::None;
    if state.entries.is_empty() {
        state.selected = 0;
    } else {
        state.selected = state.selected.min(state.entries.len() - 1);
    }

    let visuals = ui.visuals();
    let spec = if visuals.dark_mode {
        ThemeSpec::Dark
    } else {
        ThemeSpec::Light
    };
    let pal = theme::palette(spec);
    let warn_color = visuals.warn_fg_color;
    let removed_color = visuals.error_fg_color;
    let added_color = rgba8_to_color32(pal.syntax_tag_value);

    ui.heading(catalog.get("recovery-title").unwrap_or("Crash Recovery"));
    ui.separator();

    if !warnings.is_empty() {
        let warn_prefix = catalog.get("recovery-warning-prefix").unwrap_or("Warning");
        ui.vertical(|ui| {
            for warning in warnings {
                ui.label(
                    RichText::new(format!("{warn_prefix}: {warning}"))
                        .small()
                        .color(warn_color),
                );
            }
        });
        ui.separator();
    }

    ui.horizontal(|ui| {
        ui.vertical(|ui| {
            ui.set_min_width(260.0);
            if state.entries.is_empty() {
                ui.label(
                    catalog
                        .get("recovery-empty")
                        .unwrap_or("No recoverable autosaves found."),
                );
            } else {
                let lines_label = catalog.get("recovery-lines-label").unwrap_or("lines");
                let unknown_time = catalog
                    .get("recovery-unknown-time")
                    .unwrap_or("unknown time");
                ScrollArea::vertical()
                    .id_salt("recovery_entries_list")
                    .max_height(220.0)
                    .show(ui, |ui| {
                        for (idx, entry) in state.entries.iter().enumerate() {
                            let timestamp = if entry.modified_unix_secs == 0 {
                                unknown_time.to_owned()
                            } else {
                                format_unix_timestamp(entry.modified_unix_secs)
                            };
                            let label = format!(
                                "{} ({} {}, {})",
                                entry.display_name, entry.event_line_count, lines_label, timestamp
                            );
                            if ui.selectable_label(state.selected == idx, label).clicked() {
                                state.selected = idx;
                            }
                        }
                    });
            }
        });
        ui.separator();
        render_diff_preview_pane(ui, &state.diff_preview, catalog, removed_color, added_color);
    });

    if state.entries.is_empty() {
        let close_lbl = catalog.get("btn-close").unwrap_or("Close");
        if ui_theme::dialog_footer_buttons(ui, [(close_lbl, true, true)])[0] {
            action = RecoveryDialogAction::Close;
        }
    } else {
        let restore_lbl = catalog
            .get("recovery-restore")
            .unwrap_or("Restore Selected");
        let discard_lbl = catalog.get("recovery-discard").unwrap_or("Discard");
        let close_lbl = catalog.get("btn-close").unwrap_or("Close");
        let [res_c, disc_c, close_c] = ui_theme::dialog_footer_buttons(
            ui,
            [
                (restore_lbl, true, true),
                (discard_lbl, true, false),
                (close_lbl, true, false),
            ],
        );
        if res_c {
            action = RecoveryDialogAction::Restore(state.selected);
        } else if disc_c {
            action = RecoveryDialogAction::Discard(state.selected);
        } else if close_c {
            action = RecoveryDialogAction::Close;
        }
    }

    action
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui_kittest::Harness;
    use i18n_catalog::Locale;

    #[test]
    fn fault_injection_never_corrupts_existing_file_and_recovers_cleanly() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sentinel = SessionSentinel::new(dir.path());
        assert!(!sentinel.was_unclean_shutdown());

        // Stale sentinel left by a dead process must be detected as an unclean shutdown.
        fs::write(
            dir.path().join(".hlouis_session.lock"),
            "pid=999999999\nstart_time=1\nts=1\n",
        )
        .expect("write stale sentinel");
        assert!(sentinel.was_unclean_shutdown());

        sentinel.mark_session_started().expect("start");
        // Live current-process sentinel is active, not a stale crash.
        assert!(!sentinel.was_unclean_shutdown());
        assert!(sentinel.is_owned_by_current_process());
        assert_eq!(sentinel.live_other_pid(), None);
        assert!(matches!(sentinel.status(), LockStatus::Live { .. }));

        // Original good file on disk
        let target = dir.path().join("ep01.ass");
        let original_ass = "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,Original\n";
        atomic_save_with_fsync(&target, original_ass.as_bytes(), FaultMode::None).expect("initial");

        // Crash mid-write and before rename — original file MUST remain intact!
        let new_ass = "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,Edited\n";
        assert!(
            atomic_save_with_fsync(&target, new_ass.as_bytes(), FaultMode::CrashMidWrite).is_err()
        );
        assert_eq!(fs::read_to_string(&target).expect("read"), original_ass);

        assert!(
            atomic_save_with_fsync(&target, new_ass.as_bytes(), FaultMode::CrashBeforeRename)
                .is_err()
        );
        assert_eq!(fs::read_to_string(&target).expect("read"), original_ass);

        // Autosave file present -> list, diff, restore, discard, clean shutdown
        let auto_dir = dir.path().join("autosave");
        fs::create_dir_all(&auto_dir).expect("mkdir");
        let auto_file = auto_dir.join("ep01.AUTOSAVE.1700000000000-0001.ass");
        atomic_save_with_fsync(&auto_file, new_ass.as_bytes(), FaultMode::None).expect("autosave");

        let list = list_recoverable_scripts(&auto_dir).expect("list");
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].event_line_count, 1);

        let diff = compute_line_diff(original_ass, new_ass);
        assert!(diff.iter().any(|d| matches!(d, DiffLine::Added(_))));

        restore_entry(&list[0], &target).expect("restore");
        assert_eq!(fs::read_to_string(&target).expect("read restored"), new_ass);

        // Render egui Crash Recovery dialog (EN in kittest; verify VI catalog keys directly).
        let mut state = RecoveryDialogState {
            entries: list.clone(),
            selected: 0,
            diff_preview: diff,
        };
        let cat = Catalog::for_locale(Locale::En);
        let builder = Harness::builder().with_accessibility_check(false);
        let mut harness = builder.build_ui(|ui| {
            let _ = show_recovery_dialog(ui, &mut state, &cat);
        });
        harness.run();

        let vi_cat = Catalog::for_locale(Locale::Vi);
        for key in [
            "recovery-no-diff",
            "recovery-warning-prefix",
            "recovery-empty",
            "recovery-lines-label",
            "recovery-unknown-time",
        ] {
            assert!(
                vi_cat.get(key).is_some(),
                "missing VI translation for `{key}`"
            );
        }

        discard_entry(&list[0]).expect("discard");
        assert!(!auto_file.exists());
        sentinel.mark_clean_shutdown().expect("clean");
        assert!(!sentinel.was_unclean_shutdown());
        assert_eq!(sentinel.status(), LockStatus::Absent);
    }

    #[test]
    fn w23_core12_streaming_count_matches_full_scan_across_utf8_and_read_boundaries() {
        let dir = tempfile::tempdir().expect("isolated UTF-8 fixtures");
        let path = dir.path().join("sectioned.ass");
        let dialogue = "Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Tiếng Việt\u{000b}\r\n";
        let comments = "COMMENT: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,ghi chú\n";
        let tail = "Comment: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,không xuống dòng";
        let mut scratch = Vec::new();
        // Exercise varied newline alignments and successive 64 KiB reads with
        // non-ASCII around the carry area, CRLF, UUE sections, and no final LF.
        for padding in [0, 7, 8, 31, 32, 63, 64, 65] {
            let text = [
                "\u{FEFF}[Script Info]\r\nTitle: ",
                &"x".repeat(padding),
                "\r\n[Events]\n",
                &dialogue.repeat(1_200),
                "[Graphics]\r\n[#####]\r\n",
                dialogue,
                "   [Events]\r\n",
                &comments.repeat(120),
                tail,
            ]
            .concat();
            let want = count_ass_events_str(&text);
            assert_eq!(want, 1_321);
            fs::write(&path, text.as_bytes()).expect("write UTF-8 fixture");
            let got = stream_validate_and_count_ass_events(
                &path,
                u64::try_from(text.len()).expect("fixture length"),
                &mut scratch,
            )
            .unwrap_or_else(|_| panic!("valid UTF-8 fixture padding={padding}"));
            assert_eq!(got, want, "padding={padding}");
        }
    }

    #[test]
    fn w23_core12_chunk_uses_full_decoder_for_nul_or_invalid_utf8() {
        for chunk in [
            b"[Script Info]\n[Events]\nDialogue:\x00".as_slice(),
            b"[Graphics]\nattachment:\xff".as_slice(),
        ] {
            assert!(!scan_chunk_and_count_events(
                chunk, &mut false, &mut false, &mut 0
            ));
        }
    }

    #[test]
    fn w23_core12_corrupt_global_sentinel_does_not_flag_repeated_clean_restarts() {
        let dir = tempfile::tempdir().expect("tempdir");
        let marker = dir.path().join(".hlouis_session.lock");
        fs::write(&marker, b"").expect("write malformed global sentinel");

        for _ in 0..2 {
            let sentinel = SessionSentinel::new(dir.path());
            assert_eq!(sentinel.status(), LockStatus::Corrupt);
            assert!(!sentinel.begin_session().expect("start"));
            assert!(sentinel.is_owned_by_current_process());
            assert!(!sentinel.was_unclean_shutdown());
            sentinel.mark_clean_shutdown().expect("clean shutdown");
            assert!(!sentinel.is_owned_by_current_process());
            assert_eq!(
                fs::read(&marker).expect("original global marker preserved"),
                b""
            );
        }
    }

    #[test]
    fn lock_payload_records_millisecond_timestamp_matching_autosave() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sentinel = SessionSentinel::new(dir.path());
        sentinel.mark_session_started().expect("claim absent lock");
        let content =
            fs::read_to_string(dir.path().join(".hlouis_session.lock")).expect("read lock");
        let ts_line = content
            .lines()
            .find_map(|l| l.strip_prefix("ts="))
            .expect("ts= line present");
        assert!(
            ts_line.len() >= 13,
            "expected >= 13-digit millisecond timestamp matching autosave, got ts={ts_line}"
        );
        let ts_val: u64 = ts_line.parse().expect("numeric ts");
        assert!(
            ts_val >= 1_600_000_000_000,
            "expected Unix epoch milliseconds (>= 2020-09-13), got {ts_val}"
        );
        sentinel.mark_clean_shutdown().expect("clean");
    }

    #[test]
    fn g18_count_diff_lines_insertion_in_large_script_counts_one_change() {
        let mut disk = String::from(
            "[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
        );
        let mut auto = disk.clone();
        auto.push_str("Dialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,Inserted\n");
        for i in 0..1000 {
            let line = format!("Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Line {i}\n");
            disk.push_str(&line);
            auto.push_str(&line);
        }
        assert_eq!(count_diff_lines(&disk, &auto), 1);
        assert_eq!(count_diff_lines(&auto, &disk), 1);
    }

    #[test]
    fn g21_stream_scan_handles_large_fonts_section_without_buffering_font_bytes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ass_path = dir
            .path()
            .join("huge_fonts.AUTOSAVE.1700000000000-0001.ass");
        let mut content =
            String::from("[Script Info]\nScriptType: v4.00+\n\n[Fonts]\nfontname: test.ttf\n");
        for _ in 0..2000 {
            content.push_str("MDEyMzQ1Njc4OWFiY2RlZmdoaWprbG1ub3BxcnN0dXZ3eHl6\n");
        }
        content.push_str("\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Hello\nDialogue: 0,0:00:02.00,0:00:03.00,Default,,0,0,0,,World\n");
        fs::write(&ass_path, content).expect("write");

        let report = scan_recoverable_scripts(dir.path()).expect("scan");
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
        assert_eq!(report.entries.len(), 1);
        assert_eq!(report.entries[0].event_line_count, 2);
    }

    #[test]
    fn w23_core02_filtered_scan_does_not_inspect_rejected_ass_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let keep = dir.path().join("keep.AUTOSAVE.1700000000000-00000001.ass");
        let empty = dir.path().join("empty.AUTOSAVE.1700000000000-00000001.ass");
        let unrelated = dir.path().join("ordinary.ass");
        let unrelated_empty = dir.path().join("ordinary-empty.ass");
        fs::write(
            &keep,
            b"[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Keep\n",
        )
        .expect("write eligible snapshot");
        fs::write(&empty, b"").expect("write empty eligible snapshot");
        fs::write(&unrelated, b"ordinary non-subtitle text").expect("write unrelated file");
        fs::write(&unrelated_empty, b"").expect("write empty unrelated file");

        let filtered = scan_recoverable_scripts_filtered(
            dir.path(),
            is_recoverable_autosave_or_crash_filename,
        )
        .expect("scan eligible names");
        assert_eq!(filtered.entries.len(), 1);
        assert_eq!(filtered.entries[0].autosave_path, keep);
        assert_eq!(filtered.entries[0].event_line_count, 1);
        assert_eq!(filtered.warnings.len(), 1);
        assert!(filtered.warnings[0].contains("empty.AUTOSAVE."));
        let unfiltered = scan_recoverable_scripts(dir.path()).expect("unfiltered control");
        // A recovery-list caller cannot interpret ordinary ASS as a snapshot.
        assert_eq!(unfiltered.entries.len(), 1);
        assert_eq!(unfiltered.entries[0].autosave_path, keep);
        assert_eq!(unfiltered.warnings.len(), 1);
        assert!(unfiltered.warnings[0].contains("empty.AUTOSAVE."));
        assert_eq!(
            fs::read(&unrelated).expect("unrelated unchanged"),
            b"ordinary non-subtitle text"
        );
    }

    #[test]
    fn scan_recoverable_scripts_counts_bomless_pure_ascii_utf16le_and_utf16be() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ass = "[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Line1\nDialogue: 0,0:00:03.00,0:00:04.00,Default,,0,0,0,,Line2\n";
        let little_endian_bytes: Vec<u8> = ass.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let big_endian_bytes: Vec<u8> = ass.encode_utf16().flat_map(u16::to_be_bytes).collect();
        fs::write(
            dir.path().join("le.AUTOSAVE.1700000000000-0001.ass"),
            &little_endian_bytes,
        )
        .expect("write le");
        fs::write(
            dir.path().join("be.AUTOSAVE.1700000000000-0001.ass"),
            &big_endian_bytes,
        )
        .expect("write be");

        let report = scan_recoverable_scripts(dir.path()).expect("scan");
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
        assert_eq!(report.entries.len(), 2);
        assert_eq!(report.entries[0].event_line_count, 2);
        assert_eq!(report.entries[1].event_line_count, 2);
    }

    #[test]
    fn swar_scan_handles_lf_vt_borrow_edge_crlf_multibyte_and_no_trailing_nl() {
        let dir = tempfile::tempdir().expect("tempdir");
        // Include 0x0A followed immediately by 0x0B (SWAR borrow false-positive case),
        // CRLF endings, UTF-8 Vietnamese text, and a final Dialogue line without trailing '\n'.
        let ass = "[Script Info]\r\nTitle: Tiếng Việt\r\n\n\x0B\n[Events]\r\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\r\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Line 1\n\x0BDialogue: not-counted\nDialogue: 0,0:00:02.00,0:00:03.00,Default,,0,0,0,,Đẹp quá\r\nComment: 0,0:00:03.00,0:00:04.00,Default,,0,0,0,,No trailing nl";
        fs::write(
            dir.path().join("edge.AUTOSAVE.1700000000000-0001.ass"),
            ass.as_bytes(),
        )
        .expect("write edge");

        let report = scan_recoverable_scripts(dir.path()).expect("scan");
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
        assert_eq!(report.entries.len(), 1);
        assert_eq!(report.entries[0].event_line_count, 3);
    }

    #[test]
    fn clean_exit_purge_clears_untitled_prompts_and_leaves_unclean_false() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sentinel = SessionSentinel::new(dir.path());
        sentinel.mark_session_started().expect("start session");

        let ass = "[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Line1\n";
        let u1 = dir.path().join("untitled.AUTOSAVE.1700000001000-0001.ass");
        let u2 = dir
            .path()
            .join("untitled.second.AUTOSAVE.1700000002000-0001.ass");
        let named = dir
            .path()
            .join("episode_01.0123456789abcdef.AUTOSAVE.1700000003000-0001.ass");
        fs::write(&u1, ass).expect("write u1");
        fs::write(&u2, ass).expect("write u2");
        fs::write(&named, ass).expect("write named");

        // Clean shutdown: purge transient Untitled autosaves and release sentinel.
        let purged = purge_clean_untitled_markers(dir.path()).expect("purge untitled");
        assert_eq!(purged, 2);
        sentinel.mark_clean_shutdown().expect("clean shutdown");

        assert!(!sentinel.was_unclean_shutdown());
        let report = scan_recoverable_scripts(dir.path()).expect("scan after clean exit");
        assert_eq!(report.entries.len(), 1);
        assert_eq!(report.entries[0].autosave_path, named);
    }

    #[test]
    fn h02_01_h02_03_multi_instance_sentinel_and_crash_recovery_discovery() {
        let dir = tempfile::tempdir().expect("tempdir");
        // 1. Stale primary sentinel -> begin_session() snapshots unclean = true even after claiming
        //    live sentinel, and stale per-PID sentinel from a crashed second window is preserved
        //    across clean shutdown of another window!
        fs::write(
            dir.path().join(".hlouis_session.lock"),
            "pid=999999991\nts=0000000000001\n",
        )
        .expect("write stale primary");
        let sentinel = SessionSentinel::new(dir.path());
        assert!(sentinel.begin_session().expect("begin"));
        assert_eq!(sentinel.previous_unclean_shutdown(), Some(true));
        // Live state on disk is now owned by current process (matching W16 #17 test contract).
        assert!(!SessionSentinel::new(dir.path()).was_unclean_shutdown());

        // Simulate a crashed secondary window leaving `.hlouis_session.p<dead>.lock` after
        // primary cleanly closes.
        sentinel.mark_clean_shutdown().expect("clean shutdown");
        let dead_sec = dir.path().join(".hlouis_session.p999999992.lock");
        fs::write(&dead_sec, "pid=999999992\nts=0000000000002\n").expect("write sec stale");
        assert!(
            SessionSentinel::new(dir.path()).was_unclean_shutdown(),
            "stale per-PID sentinel must report unclean shutdown after primary exited cleanly"
        );

        // Emergency panic dump `*-CRASH-RECOVERY.ass` is discoverable alongside `.AUTOSAVE.`.
        let ass = "[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Panic Line\n";
        let crash_dump = dir.path().join("ep01-1700000000000-CRASH-RECOVERY.ass");
        fs::write(&crash_dump, ass).expect("write crash dump");
        assert!(is_crash_recovery_dump_filename(
            "ep01-1700000000000-CRASH-RECOVERY.ass"
        ));
        assert!(is_recoverable_autosave_or_crash_filename(
            "ep01-1700000000000-CRASH-RECOVERY.ass"
        ));
        let scanned = scan_recoverable_scripts(dir.path()).expect("scan");
        assert_eq!(scanned.entries.len(), 1);
        assert_eq!(scanned.entries[0].autosave_path, crash_dump);
    }

    #[cfg(windows)]
    #[test]
    fn h02_08_atomic_save_with_fsync_retries_transient_windows_sharing_lock() {
        use std::os::windows::fs::OpenOptionsExt as _;
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("restore_target.ass");
        fs::write(&target, b"old").expect("seed target");

        let held = fs::OpenOptions::new()
            .read(true)
            .share_mode(0x1 | 0x2 | 0x4)
            .open(&target)
            .expect("open shared handle");
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(18));
            drop(held);
        });

        let payload = b"[Script Info]\nTitle: Restored\n";
        atomic_save_with_fsync(&target, payload, FaultMode::None).expect("retry should succeed");
        releaser.join().expect("join");
        assert_eq!(fs::read(&target).expect("read"), payload);
    }

    fn reference_compute_line_diff(disk_text: &str, autosave_text: &str) -> Vec<DiffLine> {
        const LOOKAHEAD: usize = 32;
        let a_rem: Vec<&str> = disk_text.lines().collect();
        let b_rem: Vec<&str> = autosave_text.lines().collect();
        let mut prefix_len = 0usize;
        while prefix_len < a_rem.len()
            && prefix_len < b_rem.len()
            && a_rem[prefix_len] == b_rem[prefix_len]
        {
            prefix_len += 1;
        }
        let mut suffix_len = 0usize;
        while prefix_len + suffix_len < a_rem.len()
            && prefix_len + suffix_len < b_rem.len()
            && a_rem[a_rem.len() - 1 - suffix_len] == b_rem[b_rem.len() - 1 - suffix_len]
        {
            suffix_len += 1;
        }
        let mut out = Vec::new();
        for &l in &a_rem[..prefix_len] {
            out.push(DiffLine::Same(l.to_owned()));
        }
        let a_mid = &a_rem[prefix_len..a_rem.len() - suffix_len];
        let b_mid = &b_rem[prefix_len..b_rem.len() - suffix_len];
        let mut ai = 0usize;
        let mut bi = 0usize;
        while ai < a_mid.len() && bi < b_mid.len() {
            if a_mid[ai] == b_mid[bi] {
                out.push(DiffLine::Same(a_mid[ai].to_owned()));
                ai += 1;
                bi += 1;
                continue;
            }
            let max_a = (ai + LOOKAHEAD).min(a_mid.len());
            let max_b = (bi + LOOKAHEAD).min(b_mid.len());
            let found_in_b = b_mid[bi + 1..max_b].iter().position(|&l| l == a_mid[ai]);
            let found_in_a = a_mid[ai + 1..max_a].iter().position(|&l| l == b_mid[bi]);
            match (found_in_a, found_in_b) {
                (Some(da), Some(db)) if da <= db => {
                    out.extend(
                        a_mid[ai..=ai + da]
                            .iter()
                            .map(|&l| DiffLine::Removed(l.to_owned())),
                    );
                    ai += da + 1;
                }
                (_, Some(db)) => {
                    out.extend(
                        b_mid[bi..=bi + db]
                            .iter()
                            .map(|&l| DiffLine::Added(l.to_owned())),
                    );
                    bi += db + 1;
                }
                (Some(da), None) => {
                    out.extend(
                        a_mid[ai..=ai + da]
                            .iter()
                            .map(|&l| DiffLine::Removed(l.to_owned())),
                    );
                    ai += da + 1;
                }
                (None, None) => {
                    out.push(DiffLine::Removed(a_mid[ai].to_owned()));
                    out.push(DiffLine::Added(b_mid[bi].to_owned()));
                    ai += 1;
                    bi += 1;
                }
            }
        }
        out.extend(a_mid[ai..].iter().map(|&l| DiffLine::Removed(l.to_owned())));
        out.extend(b_mid[bi..].iter().map(|&l| DiffLine::Added(l.to_owned())));
        for &l in &a_rem[a_rem.len() - suffix_len..] {
            out.push(DiffLine::Same(l.to_owned()));
        }
        out
    }

    #[test]
    fn compute_line_diff_matches_reference_across_edge_cases() {
        let lines_1000 = "Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Line A\n".repeat(1_000);
        let insert_start_b =
            format!("Dialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,Inserted\n{lines_1000}");
        let append_b =
            format!("{lines_1000}Dialogue: 0,0:00:02.00,0:00:03.00,Default,,0,0,0,,Line B\n");
        let mid_a = "P0\nP1\nOld1\nOld2\nS0\nS1\n";
        let mid_b = "P0\nP1\nNew1\nNew2\nNew3\nS0\nS1\n";
        let cases: &[(&str, &str)] = &[
            ("", ""),
            ("", "A\n"),
            ("A\n", ""),
            ("", "\n"),
            ("\n", ""),
            ("Single\nLine", "Single\nLine"),
            (lines_1000.as_str(), insert_start_b.as_str()),
            (insert_start_b.as_str(), lines_1000.as_str()),
            (lines_1000.as_str(), append_b.as_str()),
            (append_b.as_str(), lines_1000.as_str()),
            (mid_a, mid_b),
            (mid_b, mid_a),
            ("A", "Y\nA"),
            ("Z\n", "Z"),
            ("Z", "Z\n"),
            ("A", "A\nB"),
            ("X\nA", "Y\nA\n"),
            ("\nS", "S"),
            ("S", "\nS"),
            ("\n\n", "\n"),
            ("X\n\n", "\n\n"),
            (
                "Tiếng Việt dòng 1\nTiếng Việt dòng 2\n",
                "Tiếng Việt dòng 1\nĐã sửa\nTiếng Việt dòng 2\n",
            ),
            (
                "Dòng 1\r\nGiữ nguyên\nDòng 3\r\n",
                "Dòng 1\nGiữ nguyên\r\nThay thế\nDòng 3\n",
            ),
            (
                "Header\r\nSame\r\nTail\r\n",
                "Header\nSame\nChanged\nTail\n",
            ),
            ("A\r\nB\r\nC", "A\nX\nC"),
            ("é", "ĩ"),
            ("P\né\nS", "P\nĩ\nS"),
        ];
        for &(disk, auto) in cases {
            assert_eq!(
                compute_line_diff(disk, auto),
                reference_compute_line_diff(disk, auto),
                "diff mismatch for disk={disk:?} vs auto={auto:?}"
            );
        }
    }
    #[test]
    fn w24_closeout_compute_line_diff_mixed_crlf_lf_exhaustive() {
        // Exact repro of BUG 6: mixed CRLF/LF vs pure LF blank-line inversion.
        let mixed = compute_line_diff("\n", "\r\n\r\n\r\n\r\nA\n\n");
        let pure = compute_line_diff("\n", "\n\n\n\nA\n\n");
        assert_eq!(mixed, pure, "BUG 6: mixed CRLF/LF inverted blank-line diff");
        assert_eq!(
            mixed,
            reference_compute_line_diff("\n", "\r\n\r\n\r\n\r\nA\n\n")
        );

        // Exhaustive check across mixed CRLF/LF/no-trailing-newline combinations.
        let atoms = ["", "\n", "\r\n", "A\n", "A\r\n", "B\n", "B\r\n", "A", "S"];
        let mut corpus = Vec::new();
        for a in &atoms {
            corpus.push((*a).to_owned());
            for b in &atoms {
                corpus.push(format!("{a}{b}"));
                for c in ["\n", "\r\n", "A\n", "S\r\n", "S"] {
                    corpus.push(format!("{a}{b}{c}"));
                }
            }
        }
        corpus.sort();
        corpus.dedup();
        for disk in &corpus {
            for auto in &corpus {
                assert_eq!(
                    compute_line_diff(disk, auto),
                    reference_compute_line_diff(disk, auto),
                    "BUG 6 mismatch for disk={disk:?} vs auto={auto:?}"
                );
            }
        }
    }
}

mod open_autosave_dialog;
pub use open_autosave_dialog::{
    OpenAutosaveAction, OpenAutosaveDialogState, show_open_autosave_dialog,
};
