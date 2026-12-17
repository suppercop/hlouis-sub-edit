//! Dead-PID-verified stale temporary file cleanup for `autosave`, `recovery`, and `fonts`.
//!
//! Recognizes only strict temporary file patterns produced by this workspace:
//! - `.<name>.tmp-<pid>-<seq>` (`autosave`, `recovery`)
//! - `.<tag>.<pid>.<seq>.tmp` where `<tag>` is `fonts_zip`, `font_copy`, or `font_sym` (`fonts`)
//! - `.<name>.tmp.<pid>.<seq>` (`app-core` WAV clip export)
//! - `<stem>.p<pid>-<seq>-<unix_ms>-CRASH-RECOVERY.new` crash staging directories (`app`)

use crate::{AutosaveError, canonical_destination, classify_io_err, policy};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

/// Summary of a multi-directory stale temporary file sweep.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StaleTempCleanupReport {
    /// Total number of confirmed-dead temporary files and crash staging directories removed.
    pub removed: usize,
    /// Non-fatal warnings for directories or entries that could not be inspected or removed.
    pub warnings: Vec<String>,
}

#[inline]
fn parse_positive_u32(digits: &str) -> Option<u32> {
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse::<u32>().ok().filter(|&pid| pid > 0)
}

#[inline]
fn parse_u64(digits: &str) -> Option<u64> {
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse::<u64>().ok()
}

/// Parses `(pid, allow_symlink)` for a known workspace temporary filename.
///
/// Only `.font_sym.<pid>.<seq>.tmp` may legitimately be a symlink on disk; all other temporary
/// files must be regular non-symlink files.
fn parse_stale_temp_file(file_name: &str) -> Option<(u32, bool)> {
    if !file_name.starts_with('.') {
        return None;
    }
    // Pattern 1: `.<name>.tmp-<pid>-<seq>` (split from right so `<name>` may contain `.tmp-`).
    if let Some((prefix, suffix)) = file_name.rsplit_once(".tmp-") {
        if prefix.len() < 2 {
            return None;
        }
        let (pid_s, seq_s) = suffix.split_once('-')?;
        let pid = parse_positive_u32(pid_s)?;
        let _seq = parse_u64(seq_s)?;
        return Some((pid, false));
    }
    // Pattern 2: `.<tag>.<pid>.<seq>.tmp` for known font collector tags.
    if let Some(body) = file_name
        .strip_prefix('.')
        .and_then(|rest| rest.strip_suffix(".tmp"))
        && let Some((rest, seq_s)) = body.rsplit_once('.')
        && let Some((tag, pid_s)) = rest.rsplit_once('.')
        && matches!(tag, "fonts_zip" | "font_copy" | "font_sym")
    {
        let pid = parse_positive_u32(pid_s)?;
        let _seq = parse_u64(seq_s)?;
        return Some((pid, tag == "font_sym"));
    }
    // Pattern 3: `.<name>.tmp.<pid>.<seq>` (WAV clip atomic staging).
    if let Some((prefix, suffix)) = file_name.rsplit_once(".tmp.") {
        if prefix.len() < 2 {
            return None;
        }
        let (pid_s, seq_s) = suffix.split_once('.')?;
        let pid = parse_positive_u32(pid_s)?;
        let _seq = parse_u64(seq_s)?;
        return Some((pid, false));
    }
    None
}

/// Parses the owner PID from a crash-recovery staging directory (`*-CRASH-RECOVERY.new`).
fn parse_stale_crash_staging_dir_pid(dir_name: &str) -> Option<u32> {
    let before = dir_name.strip_suffix("-CRASH-RECOVERY.new")?;
    if before.is_empty() || before.starts_with('.') {
        return None;
    }
    let (raw_stem, digits) = before.rsplit_once('-')?;
    if raw_stem.is_empty() {
        return None;
    }
    if digits != "0" && (digits.starts_with('0') || parse_u64(digits).is_none()) {
        return None;
    }
    let (_, pid) = policy::split_instance_tag(raw_stem)?;
    pid.filter(|&p| p > 0)
}

/// Parses the owning process ID from a recognized workspace temporary filename.
///
/// Recognizes `.<name>.tmp-<pid>-<seq>`, `.{fonts_zip,font_copy,font_sym}.<pid>.<seq>.tmp`,
/// and `.<name>.tmp.<pid>.<seq>`, returning `None` for any unrelated or malformed filename.
#[must_use]
pub fn parse_stale_temp_pid(file_name: &str) -> Option<u32> {
    parse_stale_temp_file(file_name).map(|(pid, _)| pid)
}

/// Returns `true` only when `pid` is confirmed dead on the host OS.
///
/// Safety invariants:
/// - `pid == 0` or `pid == std::process::id()` always returns `false` (alive).
/// - On Windows, uses `OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, FALSE, pid)` +
///   `GetExitCodeProcess`: `ERROR_ACCESS_DENIED` (5) and ambiguous errors are treated as alive,
///   and `CloseHandle` is always executed via `OwnedHandle`. Only `ERROR_INVALID_PARAMETER` (87)
///   or an exit code `!= STILL_ACTIVE` (259) returns `true`.
#[must_use]
pub fn is_process_confirmed_dead(pid: u32) -> bool {
    if pid == 0 || pid == std::process::id() {
        return false;
    }
    #[cfg(windows)]
    {
        crate::ffi::is_pid_confirmed_dead(pid)
    }
    #[cfg(target_os = "linux")]
    {
        match fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => {
                let Some(rparen) = stat.rfind(')') else {
                    return false;
                };
                let Some(state) = stat
                    .get(rparen + 1..)
                    .and_then(|rest| rest.split_ascii_whitespace().next())
                else {
                    return false;
                };
                matches!(state, "Z" | "X" | "x")
            }
            Err(err) if err.kind() == ErrorKind::NotFound => matches!(
                fs::symlink_metadata(format!("/proc/{pid}")),
                Err(meta_err) if meta_err.kind() == ErrorKind::NotFound
            ),
            Err(_) => false,
        }
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        match std::process::Command::new("ps")
            .args(["-p", &pid.to_string(), "-o", "stat="])
            .output()
        {
            Ok(out) => {
                if out.status.success() {
                    let stat = String::from_utf8_lossy(&out.stdout);
                    let trimmed = stat.trim();
                    trimmed.is_empty() || trimmed.starts_with('Z') || trimmed.starts_with('X')
                } else {
                    out.status.code() == Some(1) && out.stderr.is_empty()
                }
            }
            Err(_) => false,
        }
    }
    #[cfg(not(any(windows, unix)))]
    {
        false
    }
}

fn cleanup_crash_staging_dir(staging_dir: &Path, pid_dead_cache: &mut HashMap<u32, bool>) -> bool {
    let draft = staging_dir.join("draft.ass");
    if let Ok(meta) = fs::symlink_metadata(&draft)
        && meta.is_file()
        && !meta.file_type().is_symlink()
    {
        // Best-effort staging draft removal; `remove_dir` below only succeeds if empty.
        let _ = fs::remove_file(&draft);
    }
    let _ = cleanup_stale_temp_files_with_cache(staging_dir, pid_dead_cache);
    fs::remove_dir(staging_dir).is_ok()
}

fn is_pid_dead_cached(pid: u32, cache: &mut HashMap<u32, bool>) -> bool {
    *cache
        .entry(pid)
        .or_insert_with(|| is_process_confirmed_dead(pid))
}

fn cleanup_stale_temp_files_with_cache(
    dir: &Path,
    pid_dead_cache: &mut HashMap<u32, bool>,
) -> Result<usize, AutosaveError> {
    let entries = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(classify_io_err(dir.to_path_buf(), e)),
    };

    let mut removed = 0usize;
    let mut first_err: Option<AutosaveError> = None;

    for entry in entries {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                if first_err.is_none() {
                    first_err = Some(classify_io_err(dir.to_path_buf(), e));
                }
                continue;
            }
        };
        let fname = entry.file_name();
        let Some(name) = fname.to_str() else {
            continue;
        };

        if let Some((pid, allow_symlink)) = parse_stale_temp_file(name) {
            if !is_pid_dead_cached(pid, pid_dead_cache) {
                continue;
            }
            let path = entry.path();
            let meta = match fs::symlink_metadata(&path) {
                Ok(m) => m,
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                Err(e) => {
                    if first_err.is_none() {
                        first_err = Some(classify_io_err(path, e));
                    }
                    continue;
                }
            };
            let is_expected_kind =
                meta.is_file() || (allow_symlink && meta.file_type().is_symlink());
            if !is_expected_kind || meta.is_dir() {
                continue;
            }
            match fs::remove_file(&path) {
                Ok(()) => removed += 1,
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => {
                    if first_err.is_none() {
                        first_err = Some(classify_io_err(path, e));
                    }
                }
            }
        } else if let Some(pid) = parse_stale_crash_staging_dir_pid(name) {
            if !is_pid_dead_cached(pid, pid_dead_cache) {
                continue;
            }
            let path = entry.path();
            if let Ok(meta) = fs::symlink_metadata(&path)
                && meta.is_dir()
                && !meta.file_type().is_symlink()
                && cleanup_crash_staging_dir(&path, pid_dead_cache)
            {
                removed += 1;
            }
        }
    }

    if let Some(err) = first_err {
        return Err(err);
    }
    Ok(removed)
}

/// Removes confirmed-dead stale temporary files in `dir`, preserving all files owned by live
/// or protected processes as well as all unrelated files.
///
/// Missing directories return `Ok(0)`.
///
/// # Errors
/// Returns [`AutosaveError`] if `dir` exists but cannot be read or a stale temp file fails to
/// unlink.
pub fn cleanup_stale_temp_files(dir: &Path) -> Result<usize, AutosaveError> {
    let mut cache = HashMap::new();
    cleanup_stale_temp_files_with_cache(dir, &mut cache)
}

fn normalize_dir_dedup_key(dir: &Path) -> PathBuf {
    let canon = canonical_destination(dir);
    #[cfg(windows)]
    {
        PathBuf::from(canon.to_string_lossy().to_uppercase())
    }
    #[cfg(not(windows))]
    {
        canon
    }
}

/// Removes confirmed-dead stale temporary files across all unique directories in `dirs`,
/// sharing a single per-PID liveness probe cache.
///
/// Attempts every directory even if an earlier directory returns an error, then returns the first
/// encountered [`AutosaveError`] (never silently dropping failures).
pub fn cleanup_stale_temp_files_in_dirs<I, P>(dirs: I) -> Result<usize, AutosaveError>
where
    I: IntoIterator<Item = P>,
    P: AsRef<Path>,
{
    let mut seen_dirs: HashSet<PathBuf> = HashSet::new();
    let mut pid_cache: HashMap<u32, bool> = HashMap::new();
    let mut total_removed = 0usize;
    let mut first_err: Option<AutosaveError> = None;

    for dir_ref in dirs {
        let dir = dir_ref.as_ref();
        if dir.as_os_str().is_empty() {
            continue;
        }
        let key = normalize_dir_dedup_key(dir);
        if !seen_dirs.insert(key) {
            continue;
        }
        match cleanup_stale_temp_files_with_cache(dir, &mut pid_cache) {
            Ok(n) => total_removed += n,
            Err(err) => {
                if first_err.is_none() {
                    first_err = Some(err);
                }
            }
        }
    }

    if let Some(err) = first_err {
        return Err(err);
    }
    Ok(total_removed)
}

/// Non-aborting multi-directory variant of [`cleanup_stale_temp_files_in_dirs`] that returns
/// both the total count of removed temporary files and per-directory warning messages.
#[must_use]
pub fn cleanup_stale_temp_files_in_dirs_report<I, P>(dirs: I) -> StaleTempCleanupReport
where
    I: IntoIterator<Item = P>,
    P: AsRef<Path>,
{
    let mut seen_dirs: HashSet<PathBuf> = HashSet::new();
    let mut pid_cache: HashMap<u32, bool> = HashMap::new();
    let mut report = StaleTempCleanupReport::default();

    for dir_ref in dirs {
        let dir = dir_ref.as_ref();
        if dir.as_os_str().is_empty() {
            continue;
        }
        let key = normalize_dir_dedup_key(dir);
        if !seen_dirs.insert(key) {
            continue;
        }
        match cleanup_stale_temp_files_with_cache(dir, &mut pid_cache) {
            Ok(n) => report.removed += n,
            Err(err) => report.warnings.push(format!(
                "could not clean temporary files in {}: {err}",
                dir.display()
            )),
        }
    }
    report
}
