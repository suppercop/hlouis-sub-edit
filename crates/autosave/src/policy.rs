//! Owner autosave policy (2026-12-02): age-based retention cleanup, fake-clock cadence
//! scheduler, and document-grouped autosave listing for Aegisub's "Open autosave file" dialog.

use std::collections::HashMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::{AutosaveConfig, AutosaveError, classify_io_err, cmp_autosave_paths, is_regular_entry};

const SECS_PER_DAY: u64 = 86_400;

/// Returns whether the whole name matches an emitted or supported legacy autosave identity.
#[must_use]
pub fn is_autosave_filename(file_name: &str) -> bool {
    parse_autosave_parts(file_name).is_some()
}

/// Returns whether the whole name matches an emitted panic-dump identity.
#[must_use]
pub fn is_crash_recovery_filename(file_name: &str) -> bool {
    parse_crash_recovery_parts(file_name).is_some()
}

/// Returns whether the whole name is a genuine autosave or panic-dump identity.
#[must_use]
pub fn is_autosave_or_crash_recovery_filename(file_name: &str) -> bool {
    parse_autosave_or_recovery_parts(file_name).is_some()
}

/// Deletes `.AUTOSAVE.*.ass` (and Aegisub `.<ts>.AUTOSAVE.ass`) files in `autosave_dir` whose
/// modification time is older than `max_age_days` relative to `now`.
///
/// - When `max_age_days == 0`, age-based pruning is disabled and `Ok(0)` is returned.
/// - Never touches live session locks (`.session.lock`, `.guard`), temporary files, or unrelated
///   files.
/// - Returns the number of expired autosave files removed.
///
/// # Errors
/// Returns [`AutosaveError::Io`] if `autosave_dir` cannot be read, or
/// [`AutosaveError::PruneFailed`] if an expired autosave file cannot be removed.
pub fn prune_expired_autosaves(
    autosave_dir: &Path,
    max_age_days: u32,
    now: SystemTime,
) -> Result<usize, AutosaveError> {
    if max_age_days == 0 || !autosave_dir.exists() {
        return Ok(0);
    }
    let max_age = Duration::from_secs(u64::from(max_age_days).saturating_mul(SECS_PER_DAY));
    let Some(cutoff) = now.checked_sub(max_age) else {
        return Ok(0);
    };

    let entries =
        fs::read_dir(autosave_dir).map_err(|e| classify_io_err(autosave_dir.to_path_buf(), e))?;
    let mut removed = 0usize;
    let mut first_failure: Option<AutosaveError> = None;

    for entry in entries {
        let entry = entry.map_err(|e| classify_io_err(autosave_dir.to_path_buf(), e))?;
        let fname = entry.file_name();
        let Some(name) = fname.to_str() else {
            continue;
        };
        if !is_autosave_or_crash_recovery_filename(name) {
            continue;
        }
        let path = entry.path();
        if !is_regular_entry(&entry, &path) {
            continue;
        }
        let mtime = match entry.metadata().and_then(|m| m.modified()) {
            Ok(t) => t,
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => {
                if first_failure.is_none() {
                    first_failure = Some(classify_io_err(path, e));
                }
                continue;
            }
        };
        if mtime < cutoff {
            let candidate = crate::RecoveryCandidate {
                path,
                modified: mtime,
            };
            match crate::discard_snapshot(&candidate, None) {
                Ok(crate::DiscardOutcome::Removed) => removed += 1,
                Ok(crate::DiscardOutcome::Missing | crate::DiscardOutcome::Protected) => {}
                Err(e) => {
                    first_failure.get_or_insert(e);
                }
            }
        }
    }

    if let Some(err) = first_failure {
        return Err(err);
    }
    Ok(removed)
}

/// Fake-clock testable cadence controller implementing the owner autosave policy (2026-12-02):
///
/// - When `enabled` is `true`, triggers an immediate autosave right after a document is opened.
/// - Thereafter triggers an autosave every `interval` (default 30s) **only** while the document
///   has unsaved changes (`dirty == true`), performing no write when clean.
#[derive(Debug, Clone)]
pub struct AutosaveScheduler {
    interval: Duration,
    enabled: bool,
    pending_initial_save: bool,
    last_save_at: Option<SystemTime>,
}

impl Default for AutosaveScheduler {
    fn default() -> Self {
        Self::new(Duration::from_secs(30), true)
    }
}

impl AutosaveScheduler {
    /// Creates a new scheduler with the given `interval` and `enabled` flag.
    #[must_use]
    pub const fn new(interval: Duration, enabled: bool) -> Self {
        Self {
            interval,
            enabled,
            pending_initial_save: false,
            last_save_at: None,
        }
    }

    /// Creates a scheduler using `config.interval`.
    #[must_use]
    pub const fn from_config(config: &AutosaveConfig, enabled: bool) -> Self {
        Self::new(config.interval, enabled)
    }

    /// Configured interval between dirty autosaves.
    #[must_use]
    pub const fn interval(&self) -> Duration {
        self.interval
    }

    /// Updates the interval between dirty autosaves.
    pub const fn set_interval(&mut self, interval: Duration) {
        self.interval = interval;
    }

    /// Returns whether autosave scheduling is enabled.
    #[must_use]
    pub const fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Enables or disables autosave scheduling.
    pub const fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    /// Marks that a document has just been opened, arming an immediate initial autosave
    /// (when `enabled` is `true`) and resetting the interval timer.
    pub const fn on_document_opened(&mut self) {
        self.pending_initial_save = true;
        self.last_save_at = None;
    }

    /// Returns `true` if an autosave is due at `now` given whether the document is `dirty`.
    #[must_use]
    pub fn should_autosave(&self, now: SystemTime, dirty: bool) -> bool {
        if !self.enabled {
            return false;
        }
        if self.pending_initial_save {
            return true;
        }
        if !dirty {
            return false;
        }
        match self.last_save_at {
            None => true,
            Some(last) => now
                .duration_since(last)
                .is_ok_and(|elapsed| elapsed >= self.interval),
        }
    }

    /// Records that an autosave was triggered at `now`, clearing any pending initial save and
    /// advancing the interval baseline.
    pub const fn record_autosave(&mut self, now: SystemTime) {
        self.pending_initial_save = false;
        self.last_save_at = Some(now);
    }

    /// Checks whether an autosave is due at `now` and, if so, records it and returns `true`.
    pub fn poll(&mut self, now: SystemTime, dirty: bool) -> bool {
        if self.should_autosave(now, dirty) {
            self.record_autosave(now);
            true
        } else {
            false
        }
    }
}

/// One autosave snapshot version belonging to a document group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutosaveVersionEntry {
    pub path: PathBuf,
    pub timestamp_unix_secs: u64,
    pub display_time: String,
    pub size_bytes: u64,
}

/// All autosave versions grouped under a single document for the "Open autosave file" dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutosaveFileGroup {
    pub display_name: String,
    pub stem_key: String,
    pub latest_unix_secs: u64,
    pub versions: Vec<AutosaveVersionEntry>,
}

/// Formats a Unix timestamp (seconds since 1970-01-01 UTC) as `YYYY-MM-DD HH:MM:SS` in UTC
/// shifted by `offset_secs`.
#[must_use]
pub fn format_autosave_timestamp_with_offset(unix_secs: u64, offset_secs: i64) -> String {
    if unix_secs == 0 {
        return "unknown time".to_owned();
    }
    let shifted = (unix_secs.cast_signed()).saturating_add(offset_secs);
    let days = shifted.div_euclid(SECS_PER_DAY.cast_signed());
    let secs_of_day = shifted
        .rem_euclid(SECS_PER_DAY.cast_signed())
        .cast_unsigned();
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

    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}")
}

/// Formats a Unix timestamp (seconds since 1970-01-01 UTC) as local `YYYY-MM-DD HH:MM:SS`
/// on Windows (falling back to UTC if timezone conversion fails or on non-Windows hosts).
#[must_use]
pub fn format_autosave_timestamp(unix_secs: u64) -> String {
    if unix_secs == 0 {
        return "unknown time".to_owned();
    }
    #[cfg(windows)]
    if let Some((year, month, day, hour, minute, second)) =
        crate::ffi::unix_secs_to_local_parts(unix_secs)
    {
        return format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}");
    }
    format_autosave_timestamp_with_offset(unix_secs, 0)
}

/// Validate the full Aegisub autosave timestamp; the writer emits YYYY-MM-DD-HH-MM-SS.
fn parse_aegisub_timestamp_secs(tag: &str) -> Option<i64> {
    if tag.len() != 19 || !tag.is_ascii() {
        return None;
    }
    let digits = tag.as_bytes();
    if ![4, 7, 10, 13, 16].into_iter().all(|i| digits[i] == b'-') {
        return None;
    }
    let (month, day, hour, minute, second) = (
        &tag[5..7],
        &tag[8..10],
        &tag[11..13],
        &tag[14..16],
        &tag[17..],
    );
    let year = decimal::<u32>(&tag[..4])?;
    let month = decimal::<u32>(month)?;
    let day = decimal::<u32>(day)?;
    let hour = decimal::<i64>(hour)?;
    let minute = decimal::<i64>(minute)?;
    let second = decimal::<i64>(second)?;
    let leap = year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400));
    let days_in_month = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => 28 + u32::from(leap),
        _ => return None,
    };
    if year == 0 || !(1..=days_in_month).contains(&day) || hour > 23 || minute > 59 || second > 59 {
        return None;
    }

    // Howard Hinnant's days-from-civil algorithm; fixed-width four-digit year.
    let y = i64::from(year) - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400).cast_unsigned();
    let m = u64::from(month);
    let d = u64::from(day);
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe.cast_signed() - 719_468;
    Some(days * SECS_PER_DAY.cast_signed() + hour * 3_600 + minute * 60 + second)
}

/// Unsigned decimal syntax with no sign, Unicode digits, or overflow.
fn decimal<T: std::str::FromStr>(digits: &str) -> Option<T> {
    if !digits.as_bytes().first()?.is_ascii_digit() {
        return None;
    }
    digits.parse().ok()
}

fn strip_snapshot_suffix<'a>(name: &'a str, suffix: &str) -> Option<&'a str> {
    let (body, tail) = name.split_at_checked(name.len().checked_sub(suffix.len())?)?;
    (!body.is_empty() && !body.starts_with('.') && tail.eq_ignore_ascii_case(suffix))
        .then_some(body)
}

pub(super) fn split_instance_tag(raw_stem: &str) -> Option<(&str, Option<u32>)> {
    if let Some((prefix, suffix)) = raw_stem.rsplit_once('.')
        && let Some(tag) = suffix
            .strip_prefix('p')
            .or_else(|| suffix.strip_prefix('P'))
        && tag.contains('-')
        && tag.bytes().all(|b| b.is_ascii_digit() || b == b'-')
    {
        let (pid, seq) = tag.split_once('-')?;
        let pid = decimal::<u32>(pid)?;
        decimal::<u64>(seq)?;
        return (pid != 0 && !prefix.is_empty()).then_some((prefix, Some(pid)));
    }
    Some((raw_stem, None))
}

/// Exact emitted name with a 13-digit epoch and either historical 4-digit or current 8-digit
/// sequence padding. Also keep the documented, sequence-less legacy import spelling.
pub(super) fn modern_autosave_parts(file_name: &str) -> Option<(&str, u64, Option<u64>)> {
    let body = strip_snapshot_suffix(file_name, ".ass")?;
    let (prefix, timestamp) = body.rsplit_once('.')?;
    let (raw_stem, marker) = prefix.rsplit_once('.')?;
    if raw_stem.is_empty() || !marker.eq_ignore_ascii_case("AUTOSAVE") {
        return None;
    }
    if let Some((millis, seq)) = timestamp.split_once('-') {
        // HLouisSub has always padded its epoch to 13; older versions used :04
        // for the sequence, while current versions use :08. Larger values are unpadded.
        if millis.len() < 13
            || (millis.len() > 13 && millis.starts_with('0'))
            || seq.len() < 4
            || (!matches!(seq.len(), 4 | 8) && seq.starts_with('0'))
        {
            return None;
        }
        return Some((raw_stem, decimal(millis)?, Some(decimal(seq)?)));
    }
    if timestamp.len() < 10 {
        return None;
    }
    Some((raw_stem, decimal(timestamp)?, None))
}

/// Splits an actual autosave into its raw stem, document key, instance PID and timestamp.
pub(super) fn parse_autosave_parts(
    file_name: &str,
) -> Option<(&str, &str, Option<u32>, Option<u64>)> {
    let (raw_stem, ts_secs) = if let Some((raw, millis, seq)) = modern_autosave_parts(file_name) {
        (raw, seq.map(|_| millis / 1_000))
    } else {
        let before = strip_snapshot_suffix(file_name, ".AUTOSAVE.ass")?;
        let (stem, ts_tag) = before.rsplit_once('.')?;
        if stem.is_empty() {
            return None;
        }
        // Keep valid timestamps from a misconfigured pre-epoch clock; the UI
        // falls back to file modification time just as it did before.
        (
            stem,
            u64::try_from(parse_aegisub_timestamp_secs(ts_tag)?).ok(),
        )
    };
    let (stem_key, instance_pid) = split_instance_tag(raw_stem)?;
    Some((raw_stem, stem_key, instance_pid, ts_secs))
}

#[must_use]
pub fn parse_crash_recovery_parts(
    file_name: &str,
) -> Option<(&str, &str, Option<u32>, Option<u64>)> {
    // The first shipped panic writer used <stem>-<unix-ms>, and newer versions
    // add .p<pid>-<seq> to that same stem. Neither emitted an undated suffix.
    let before_crash = strip_snapshot_suffix(file_name, "-CRASH-RECOVERY.ass")?;
    let (raw_stem, digits) = before_crash.rsplit_once('-')?;
    if raw_stem.is_empty() {
        return None;
    }
    // The panic writers use unpadded decimal. "0" is also their fallback for
    // a pre-epoch clock; a short nonzero value can be a real crash snapshot.
    let ts_secs = match digits {
        "0" => None,
        digits if digits.starts_with('0') => return None,
        digits => Some(decimal::<u64>(digits)? / 1_000),
    };
    let (stem_key, instance_pid) = split_instance_tag(raw_stem)?;
    Some((raw_stem, stem_key, instance_pid, ts_secs))
}

#[must_use]
pub fn parse_autosave_or_recovery_parts(
    file_name: &str,
) -> Option<(&str, &str, Option<u32>, Option<u64>)> {
    parse_autosave_parts(file_name).or_else(|| parse_crash_recovery_parts(file_name))
}

pub(super) struct SnapshotIdentity<'a> {
    pub(super) raw: &'a str,
    pub(super) base: &'a str,
    pub(super) pid: Option<u32>,
    pub(super) timestamp_secs: Option<u64>,
    pub(super) recover_only: bool,
}

pub(super) fn snapshot_identity(name: &str) -> Option<SnapshotIdentity<'_>> {
    let (parts, recover_only) = if let Some(parts) = parse_autosave_parts(name) {
        (parts, false)
    } else {
        let parts = parse_crash_recovery_parts(name)?;
        // Fewer than ten digits of epoch milliseconds means a suspect clock. A zero
        // timestamp with a modern PID tag was also recover-only before CORE-13.
        // Do not trust either clock enough to delete the only surviving copy.
        let recover_only = parts.3.is_some_and(|secs| secs < 1_000_000)
            || (parts.3.is_none() && parts.2.is_some());
        (parts, recover_only)
    };
    let (raw, base, pid, timestamp_secs) = parts;
    Some(SnapshotIdentity {
        raw,
        base,
        pid,
        timestamp_secs,
        recover_only,
    })
}

#[inline]
fn is_second_sub_stem_key(stem_key: &str) -> bool {
    stem_key
        .rsplit_once('.')
        .is_some_and(|(_, tag)| tag.eq_ignore_ascii_case("second"))
}

/// Returns `true` when `file_name` identifies a second-subtitle autosave or crash recovery file via
/// its structured trailing `.second` role segment (prior to optional `.p<pid>-<seq>` and
/// `.AUTOSAVE.`/`-CRASH-RECOVERY.ass`), never falsely matching primary scripts whose filename
/// merely contains `.second.` (such as `demo.second.cut.<hash>.AUTOSAVE...ass`).
#[must_use]
pub fn is_second_sub_autosave_filename(file_name: &str) -> bool {
    parse_autosave_or_recovery_parts(file_name)
        .is_some_and(|(_, stem_key, _, _)| is_second_sub_stem_key(stem_key))
}

#[inline]
fn is_untitled_stem_key(stem_key: &str) -> bool {
    stem_key.eq_ignore_ascii_case("untitled")
        || stem_key.eq_ignore_ascii_case("untitled.second")
        || stem_key.eq_ignore_ascii_case("second_sub.second")
}

fn protected_on_exit(
    autosave_dir: &Path,
    stem: &str,
    own: Option<&crate::SessionLock>,
) -> Result<bool, AutosaveError> {
    use crate::recovery_owner::{Marker, read_marker};
    let path = autosave_dir.join(format!("{stem}.session.lock"));
    match read_marker(&path) {
        Ok(Marker::Live(owner)) if !own.is_some_and(|lock| lock.owns_marker(&path, &owner)) => {
            return Ok(true);
        }
        // Even stale snapshots may be the only copy left by a crashed sibling.
        Ok(Marker::Stale(_) | Marker::Unknown | Marker::Corrupt) | Err(_) => return Ok(true),
        Ok(Marker::Absent | Marker::Live(_)) => {}
    }
    // The caller holds the same guard as marker quarantine/publish. Fail closed
    // if the directory can't be indexed; deleting is never necessary to exit.
    crate::RecoveryLockIndex::scan(autosave_dir)
        .map(|locks| locks.incomplete || locks.has_quarantined_stem(stem))
}

/// Removes transient unsaved `Untitled` autosave files belonging to `my_pid` (or unowned
/// `Absent`-lock legacy untitled files when no other live or crashed session lock protects them).
///
/// Never deletes:
/// - Another live or crashed process's `.p<pid>-<seq>` untitled autosaves
/// - Primary/second-sub untitled autosaves whose `.session.lock` belongs to another live or stale
///   session
/// - `*-CRASH-RECOVERY.ass` panic dumps
/// - Named/path-namespaced autosaves (including a saved disk file literally named `untitled.ass`)
///
/// # Errors
/// Returns [`AutosaveError`] if `autosave_dir` cannot be read or an untitled autosave file cannot
/// be removed.
pub fn cleanup_untitled_autosaves_for_pid(
    autosave_dir: &Path,
    my_pid: u32,
) -> Result<usize, AutosaveError> {
    cleanup_untitled_for_editor(autosave_dir, my_pid, None, None)
}

/// Cleanup for a particular editor. Even a same-PID sibling must not lose its snapshots.
pub fn cleanup_untitled_for_editor(
    autosave_dir: &Path,
    my_pid: u32,
    main: Option<&crate::SessionLock>,
    second: Option<&crate::SessionLock>,
) -> Result<usize, AutosaveError> {
    if !autosave_dir.exists() {
        return Ok(0);
    }

    let entries =
        fs::read_dir(autosave_dir).map_err(|e| classify_io_err(autosave_dir.to_path_buf(), e))?;
    let mut removed = 0usize;
    let mut first_failure: Option<AutosaveError> = None;

    for entry in entries {
        let entry = entry.map_err(|e| classify_io_err(autosave_dir.to_path_buf(), e))?;
        let fname = entry.file_name();
        let Some(name) = fname.to_str() else {
            continue;
        };
        let Some((raw_stem, stem_key, instance_pid, _)) = parse_autosave_parts(name) else {
            continue;
        };
        if !is_untitled_stem_key(stem_key) {
            continue;
        }
        let own = if is_second_sub_stem_key(stem_key) {
            second
        } else {
            main
        };
        let _guard =
            crate::lock_session_guard(&autosave_dir.join(format!("{stem_key}.session.lock")))?;
        if let Some(pid) = instance_pid {
            // Per-PID `.p<pid>-<seq>` untitled snapshots belong strictly to `pid`. Never delete
            // another window's snapshots on clean exit — even if its lock is stale (crashed) or
            // absent!
            if pid != my_pid || protected_on_exit(autosave_dir, raw_stem, own)? {
                continue;
            }
        } else if protected_on_exit(autosave_dir, raw_stem, own)?
            || (stem_key != raw_stem && protected_on_exit(autosave_dir, stem_key, own)?)
            || ((stem_key.eq_ignore_ascii_case("second_sub.second")
                || stem_key.eq_ignore_ascii_case("untitled.second"))
                && protected_on_exit(autosave_dir, "untitled", main)?)
        {
            continue;
        }

        let path = entry.path();
        if !is_regular_entry(&entry, &path) {
            continue;
        }
        match fs::remove_file(&path) {
            Ok(()) => removed += 1,
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => {
                if first_failure.is_none() {
                    first_failure = Some(AutosaveError::PruneFailed { path, source: e });
                }
            }
        }
    }

    if let Some(err) = first_failure {
        return Err(err);
    }
    Ok(removed)
}

/// Removes transient unsaved `Untitled` autosave files for the current process on clean shutdown.
///
/// # Errors
/// Returns [`AutosaveError`] if `autosave_dir` cannot be read or an untitled autosave file cannot
/// be removed.
pub fn cleanup_untitled_autosaves(autosave_dir: &Path) -> Result<usize, AutosaveError> {
    cleanup_untitled_autosaves_for_pid(autosave_dir, std::process::id())
}

/// Strips a `.<16 hex chars>` path-namespace hash suffix (including before `.second`) to
/// produce a readable display name.
fn display_name_from_stem_key(stem_key: &str) -> String {
    let (core, is_second) = match stem_key.strip_suffix(".second") {
        Some(prefix) => (prefix, true),
        None => (stem_key, false),
    };
    let clean = match core.rsplit_once('.') {
        Some((prefix, suffix))
            if suffix.len() == 16 && suffix.bytes().all(|b| b.is_ascii_hexdigit()) =>
        {
            prefix
        }
        _ => core,
    };
    if clean.is_empty() {
        if is_second {
            "Untitled.second".to_owned()
        } else {
            "Untitled".to_owned()
        }
    } else if is_second {
        format!("{clean}.second")
    } else {
        clean.to_owned()
    }
}

/// Result of scanning multiple autosave/recovery directories for grouped versions.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AutosaveGroupsReport {
    pub groups: Vec<AutosaveFileGroup>,
    pub warnings: Vec<String>,
}

fn collect_autosave_groups_dir(
    dir: &Path,
    grouped: &mut HashMap<String, (String, Vec<AutosaveVersionEntry>)>,
    mut seen_files: Option<&mut std::collections::HashSet<PathBuf>>,
    ignore_missing: bool,
) -> Result<bool, AutosaveError> {
    let entries = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if ignore_missing && e.kind() == ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(classify_io_err(dir.to_path_buf(), e)),
    };
    let mut suspect_clock_locks = None;

    for entry in entries {
        let entry = entry.map_err(|e| classify_io_err(dir.to_path_buf(), e))?;
        let fname = entry.file_name();
        let Some(name) = fname.to_str() else {
            continue;
        };
        let Some(identity) = snapshot_identity(name) else {
            continue;
        };
        if identity.recover_only && identity.pid.is_some() {
            // Do not change ordinary Open Autosaved listings; only these
            // suspect-clock, PID-tagged panic dumps need the crash owner gate.
            if suspect_clock_locks.is_none() {
                suspect_clock_locks = Some(crate::RecoveryLockIndex::scan(dir)?);
            }
            if suspect_clock_locks
                .as_mut()
                .is_some_and(|locks| !locks.may_offer_name(name, None))
            {
                continue;
            }
        }
        let path = entry.path();
        if !is_regular_entry(&entry, &path) {
            continue;
        }
        if let Some(seen) = seen_files.as_deref_mut() {
            let file_key = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            if !seen.insert(file_key) {
                continue;
            }
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.len() == 0 {
            continue;
        }
        let mtime_secs = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs());
        let timestamp_unix_secs = identity.timestamp_secs.unwrap_or(mtime_secs);
        let version = AutosaveVersionEntry {
            path,
            timestamp_unix_secs,
            display_time: format_autosave_timestamp(timestamp_unix_secs),
            size_bytes: meta.len(),
        };
        grouped
            .entry(identity.base.to_owned())
            .or_insert_with(|| (display_name_from_stem_key(identity.base), Vec::new()))
            .1
            .push(version);
    }
    Ok(true)
}

fn finalize_autosave_groups(
    grouped: HashMap<String, (String, Vec<AutosaveVersionEntry>)>,
) -> Vec<AutosaveFileGroup> {
    let mut groups: Vec<AutosaveFileGroup> = grouped
        .into_iter()
        .filter_map(|(stem_key, (display_name, mut versions))| {
            if versions.is_empty() {
                return None;
            }
            versions.sort_by(|a, b| {
                b.timestamp_unix_secs
                    .cmp(&a.timestamp_unix_secs)
                    .then_with(|| cmp_autosave_paths(&b.path, &a.path))
            });
            let latest_unix_secs = versions[0].timestamp_unix_secs;
            Some(AutosaveFileGroup {
                display_name,
                stem_key,
                latest_unix_secs,
                versions,
            })
        })
        .collect();

    groups.sort_by(|a, b| {
        b.latest_unix_secs
            .cmp(&a.latest_unix_secs)
            .then_with(|| cmp_autosave_paths(&b.versions[0].path, &a.versions[0].path))
            .then_with(|| a.display_name.cmp(&b.display_name))
    });

    groups
}

/// Lists all valid autosaves in `autosave_dir` grouped by document, newest document first and
/// newest version first within each document group.
///
/// Supports hlouis primary/path-namespaced, secondary-instance, legacy, and Aegisub 3.5.1
/// `<stem>.<YYYY-MM-DD-HH-MM-SS>.AUTOSAVE.ass` filenames. Ignores dotfiles, temp remnants,
/// session lock files, directories, and zero-byte files.
///
/// # Errors
/// Returns [`AutosaveError`] if `autosave_dir` exists but cannot be read.
pub fn list_autosave_groups(autosave_dir: &Path) -> Result<Vec<AutosaveFileGroup>, AutosaveError> {
    if !autosave_dir.exists() {
        return Ok(Vec::new());
    }
    let mut grouped = HashMap::new();
    let _ = collect_autosave_groups_dir(autosave_dir, &mut grouped, None, false)?;
    Ok(finalize_autosave_groups(grouped))
}

/// Lists all valid autosaves across `dirs` (for example primary `autosave_dir` and the crash
/// fallback directory), deduplicating canonical directories and snapshot paths.
///
/// Missing directories are skipped. If one directory fails to read while another succeeds, its
/// error is recorded in [`AutosaveGroupsReport::warnings`]; if no directory could be read and at
/// least one failed, returns the first [`AutosaveError`].
pub fn list_autosave_groups_in_dirs<I, P>(dirs: I) -> Result<AutosaveGroupsReport, AutosaveError>
where
    I: IntoIterator<Item = P>,
    P: AsRef<Path>,
{
    let mut grouped = HashMap::new();
    let mut seen_dirs = std::collections::HashSet::new();
    let mut seen_files = std::collections::HashSet::new();
    let mut warnings = Vec::new();
    let mut first_err: Option<AutosaveError> = None;
    let mut any_readable = false;

    for dir_ref in dirs {
        let dir = dir_ref.as_ref();
        if dir.as_os_str().is_empty() {
            continue;
        }
        let dir_key = crate::canonical_destination(dir);
        #[cfg(windows)]
        let dir_key = PathBuf::from(dir_key.to_string_lossy().to_uppercase());
        if !seen_dirs.insert(dir_key) {
            continue;
        }
        match collect_autosave_groups_dir(dir, &mut grouped, Some(&mut seen_files), true) {
            Ok(true) => any_readable = true,
            Ok(false) => {}
            Err(err) => {
                warnings.push(format!(
                    "could not list autosave directory {}: {err}",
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

    Ok(AutosaveGroupsReport {
        groups: finalize_autosave_groups(grouped),
        warnings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{SessionLock, write_atomic, write_autosave_now};
    use std::sync::atomic::{AtomicU64, Ordering};

    static POLICY_TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_policy_dir(name: &str) -> PathBuf {
        let seq = POLICY_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "hlouis_autosave_policy_{name}_{}_{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn config_defaults_match_owner_policy() {
        let base = temp_policy_dir("defaults");
        let cfg = AutosaveConfig::from_base_dir(&base);
        assert_eq!(cfg.interval, Duration::from_secs(30));
        assert_eq!(cfg.max_keep, 20);
        assert_eq!(cfg.max_age_days, 14);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn scheduler_fake_clock_immediate_on_open_30s_dirty_and_no_write_when_clean() {
        let mut sched = AutosaveScheduler::default();
        assert_eq!(sched.interval(), Duration::from_secs(30));
        assert!(sched.is_enabled());

        let t0 = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        sched.on_document_opened();

        // Immediate autosave right after open even when document is clean.
        assert!(sched.poll(t0, false));
        // Immediately after, clean or dirty within 30s must not write.
        assert!(!sched.poll(t0, false));
        assert!(!sched.poll(t0 + Duration::from_secs(15), true));
        assert!(!sched.poll(t0 + Duration::from_secs(29), true));

        // At 30s, clean document must NOT trigger a write.
        assert!(!sched.poll(t0 + Duration::from_secs(30), false));
        assert!(!sched.poll(t0 + Duration::from_secs(60), false));

        // Once dirty after >= 30s since last save, triggers immediately.
        assert!(sched.poll(t0 + Duration::from_secs(60), true));
        // Next save requires another 30s while dirty.
        assert!(!sched.poll(t0 + Duration::from_secs(89), true));
        assert!(sched.poll(t0 + Duration::from_secs(90), true));

        // Disabled scheduler never triggers even on open or when dirty.
        sched.set_enabled(false);
        sched.on_document_opened();
        assert!(!sched.poll(t0 + Duration::from_secs(200), true));
    }

    #[test]
    fn retention_keeps_last_20_per_doc_and_prunes_older_than_14_days() {
        let base = temp_policy_dir("retention");
        let cfg = AutosaveConfig::from_base_dir(&base);

        // Write 25 versions for doc_a -> keeps last 20.
        for i in 0..25u32 {
            let payload = format!("doc_a version {i}");
            let _ = write_autosave_now(
                &cfg.autosave_dir,
                "doc_a",
                payload.as_bytes(),
                cfg.max_keep,
                None,
            )
            .expect("write doc_a");
        }
        let groups = list_autosave_groups(&cfg.autosave_dir).expect("list");
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].versions.len(), 20);

        // Acquire a live session lock and create an unrelated file; neither may be deleted.
        let (lock, _) = SessionLock::acquire(&cfg.autosave_dir, "doc_a").expect("lock");
        let unrelated = cfg.autosave_dir.join("notes.txt");
        write_atomic(&unrelated, b"keep me").expect("write unrelated");

        // With `now` = SystemTime::now() + 10 days, nothing is > 14 days old.
        let now_plus_10d = SystemTime::now() + Duration::from_secs(10 * SECS_PER_DAY);
        let removed_10d =
            prune_expired_autosaves(&cfg.autosave_dir, cfg.max_age_days, now_plus_10d)
                .expect("prune 10d");
        assert_eq!(removed_10d, 0);

        // With `max_age_days == 0`, age pruning is disabled even at +30 days.
        let now_plus_30d = SystemTime::now() + Duration::from_secs(30 * SECS_PER_DAY);
        let removed_disabled =
            prune_expired_autosaves(&cfg.autosave_dir, 0, now_plus_30d).expect("prune disabled");
        assert_eq!(removed_disabled, 0);

        // Expired snapshots remain protected while another editor holds the marker.
        let now_plus_15d = SystemTime::now() + Duration::from_secs(15 * SECS_PER_DAY);
        assert_eq!(
            prune_expired_autosaves(&cfg.autosave_dir, cfg.max_age_days, now_plus_15d)
                .expect("prune with live marker"),
            0
        );
        assert!(lock.path().exists(), "live session lock must not be pruned");
        drop(lock);
        // Same clock, same files: all 20 expire immediately after release.
        let removed_15d =
            prune_expired_autosaves(&cfg.autosave_dir, cfg.max_age_days, now_plus_15d)
                .expect("prune 15d");
        assert_eq!(removed_15d, 20);
        assert!(unrelated.exists(), "unrelated file must not be pruned");
        assert_eq!(
            list_autosave_groups(&cfg.autosave_dir)
                .expect("list empty")
                .len(),
            0
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn grouped_listing_orders_documents_and_versions_newest_first() {
        let dir = temp_policy_dir("grouped_order");

        // Create older doc_a (two versions) and newer doc_b (one version), plus Aegisub format.
        let a_old = dir.join("ep01.0123456789abcdef.AUTOSAVE.1700000000000-00000001.ass");
        let a_new = dir.join("ep01.0123456789abcdef.AUTOSAVE.1700003600000-00000002.ass");
        let b_mid = dir.join("ep02.AUTOSAVE.1700001800000-00000003.ass");
        let c_aegisub = dir.join("ep03.2026-12-02-19-47-52.AUTOSAVE.ass");
        fs::write(&a_old, b"a1").expect("write a_old");
        fs::write(&a_new, b"a2-longer").expect("write a_new");
        fs::write(&b_mid, b"b1").expect("write b_mid");
        fs::write(&c_aegisub, b"c1").expect("write c_aegisub");

        // Non-autosave files must be ignored.
        fs::write(dir.join("ep01.session.lock"), b"pid=1\n").expect("write lock");
        fs::write(dir.join("ep01.ORIGINAL.ass"), b"orig").expect("write orig");

        let groups = list_autosave_groups(&dir).expect("list groups");
        assert_eq!(groups.len(), 3);

        // Newest document first: ep03 (2026-12-02) -> ep01 (1700003600) -> ep02 (1700001800).
        let ep03_utc =
            u64::try_from(parse_aegisub_timestamp_secs("2026-12-02-19-47-52").expect("parse ep03"))
                .expect("fixture timestamp is post-epoch");
        assert_eq!(groups[0].display_name, "ep03");
        assert_eq!(groups[0].versions.len(), 1);
        assert_eq!(groups[0].versions[0].timestamp_unix_secs, ep03_utc);
        assert_eq!(
            groups[0].versions[0].display_time,
            format_autosave_timestamp(ep03_utc)
        );

        assert_eq!(groups[1].display_name, "ep01");
        assert_eq!(groups[1].stem_key, "ep01.0123456789abcdef");
        assert_eq!(groups[1].versions.len(), 2);
        assert_eq!(groups[1].versions[0].path, a_new);
        assert_eq!(groups[1].versions[0].size_bytes, 9);
        assert_eq!(groups[1].versions[1].path, a_old);
        assert!(
            groups[1].versions[0].timestamp_unix_secs > groups[1].versions[1].timestamp_unix_secs
        );

        assert_eq!(groups[2].display_name, "ep02");
        assert_eq!(groups[2].versions.len(), 1);
        assert_eq!(groups[2].versions[0].path, b_mid);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn format_autosave_timestamp_with_offset_shifts_local_date_and_time() {
        let utc_secs =
            u64::try_from(parse_aegisub_timestamp_secs("2026-12-02-19-47-52").expect("parse"))
                .expect("fixture timestamp is post-epoch");
        assert_eq!(
            format_autosave_timestamp_with_offset(utc_secs, 0),
            "2026-12-02 19:47:52"
        );
        // UTC+07:00 crosses midnight to 2026-12-03 02:47:52.
        assert_eq!(
            format_autosave_timestamp_with_offset(utc_secs, 7 * 3_600),
            "2026-12-03 02:47:52"
        );
        // Negative offset UTC-05:00.
        assert_eq!(
            format_autosave_timestamp_with_offset(utc_secs, -5 * 3_600),
            "2026-12-02 14:47:52"
        );
    }

    #[test]
    fn cleanup_untitled_autosaves_removes_only_transient_untitled_entries() {
        let dir = temp_policy_dir("cleanup_untitled");
        let u1 = dir.join("untitled.AUTOSAVE.1700000001000-0001.ass");
        let u2 = dir.join(format!(
            "untitled.p{}-1.AUTOSAVE.1700000002000-0001.ass",
            std::process::id()
        ));
        let u_sec = dir.join("untitled.second.AUTOSAVE.1700000003000-0001.ass");
        let u_legacy = dir.join("untitled.2026-12-02-19-47-52.AUTOSAVE.ass");
        let named = dir.join("ep01.0123456789abcdef.AUTOSAVE.1700000004000-0001.ass");
        let saved_untitled = dir.join("untitled.fedcba9876543210.AUTOSAVE.1700000005000-0001.ass");

        for p in [&u1, &u2, &u_sec, &u_legacy, &named, &saved_untitled] {
            write_atomic(p, b"[Script Info]\n").expect("write");
        }

        let removed = cleanup_untitled_autosaves(&dir).expect("cleanup");
        assert_eq!(removed, 4);
        assert!(!u1.exists());
        assert!(!u2.exists());
        assert!(!u_sec.exists());
        assert!(!u_legacy.exists());
        assert!(named.exists(), "named autosave must be preserved");
        assert!(
            saved_untitled.exists(),
            "saved file named untitled.ass (namespaced hash) must be preserved"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn opus_06_second_sub_suffix_never_misclassifies_dot_second_primary_files() {
        let pri_stem = crate::namespaced_doc_stem(Some(Path::new("demo.second.cut.ass")), "u");
        let sec_stem =
            crate::namespaced_second_sub_stem(Some(Path::new("demo.second.cut.ass")), "u");
        assert!(!is_second_sub_autosave_filename(&format!(
            "{pri_stem}.AUTOSAVE.1700000001000-0001.ass"
        )));
        assert!(!is_second_sub_autosave_filename(&format!(
            "{pri_stem}.p4321-0.AUTOSAVE.1700000001000-0001.ass"
        )));
        assert!(!is_second_sub_autosave_filename(
            "demo.second.0123456789abcdef.AUTOSAVE.1700000001000-0001.ass"
        ));
        assert!(!is_second_sub_autosave_filename(
            "demo.second.cut-1700000001000-CRASH-RECOVERY.ass"
        ));

        assert!(is_second_sub_autosave_filename(&format!(
            "{sec_stem}.AUTOSAVE.1700000001000-0001.ass"
        )));
        assert!(is_second_sub_autosave_filename(&format!(
            "{sec_stem}.p4321-0.AUTOSAVE.1700000001000-0001.ass"
        )));
        assert!(is_second_sub_autosave_filename(
            "second_sub.second.p4321-0.AUTOSAVE.1700000001000-0001.ass"
        ));
        assert!(is_second_sub_autosave_filename(
            "untitled.second.AUTOSAVE.1700000001000-0001.ass"
        ));
        assert!(is_second_sub_autosave_filename(
            "second_sub.second-1700000001000-CRASH-RECOVERY.ass"
        ));
    }

    #[test]
    fn opus_01_h02_03_cleanup_untitled_preserves_other_pid_live_stale_and_locked_primary() {
        let dir = temp_policy_dir("multi_pid_untitled_cleanup");
        let other_pid = 999_999_991u32;
        let my_pid = std::process::id();

        let other_stale = dir.join(format!(
            "{}.AUTOSAVE.1700000001000-0001.ass",
            crate::untitled_instance_stem_for_pid(false, other_pid, 0)
        ));
        let other_sec = dir.join(format!(
            "{}.AUTOSAVE.1700000002000-0001.ass",
            crate::untitled_instance_stem_for_pid(true, other_pid, 1)
        ));
        let stale_other_lock = dir.join(format!("untitled.p{other_pid}-0.session.lock"));
        let pri_live_or_stale = dir.join("untitled.AUTOSAVE.1700000003000-0001.ass");
        let sec_pidless = dir.join("second_sub.second.AUTOSAVE.1700000003000-0002.ass");
        let pri_lock = dir.join("untitled.session.lock");
        let crash_dump = dir.join("untitled-1700000004000-CRASH-RECOVERY.ass");

        let mine_pri = dir.join(format!(
            "{}.AUTOSAVE.1700000005000-0001.ass",
            crate::untitled_instance_stem_for_pid(false, my_pid, 0)
        ));
        let mine_sec = dir.join(format!(
            "{}.AUTOSAVE.1700000005000-0002.ass",
            crate::untitled_instance_stem_for_pid(true, my_pid, 1)
        ));

        for p in [
            &other_stale,
            &other_sec,
            &pri_live_or_stale,
            &sec_pidless,
            &crash_dump,
            &mine_pri,
            &mine_sec,
        ] {
            write_atomic(
                p,
                b"[Script Info]\n[Events]\nDialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,Hi\n",
            )
            .expect("write");
        }
        // Stale dead PID lock + another stale lock protecting primary untitled.
        fs::write(&stale_other_lock, format!("pid={other_pid}\nts=1\n")).expect("stale lock");
        fs::write(&pri_lock, format!("pid={other_pid}\nts=1\n")).expect("pri lock");

        // Crash recovery dump must be discoverable in list_autosave_groups!
        let groups = list_autosave_groups(&dir).expect("groups");
        assert!(
            groups
                .iter()
                .any(|g| g.versions.iter().any(|v| v.path == crash_dump)),
            "*-CRASH-RECOVERY.ass must be listed in autosave groups"
        );

        let removed = cleanup_untitled_autosaves_for_pid(&dir, my_pid).expect("cleanup");
        assert_eq!(removed, 2);
        assert!(!mine_pri.exists());
        assert!(!mine_sec.exists());
        assert!(other_stale.exists(), "other dead PID untitled preserved");
        assert!(other_sec.exists(), "other PID second_sub preserved");
        assert!(
            pri_live_or_stale.exists(),
            "stale/live primary untitled preserved"
        );
        assert!(
            sec_pidless.exists(),
            "stale/live pidless second_sub preserved"
        );
        assert!(crash_dump.exists(), "panic crash dump preserved");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn opus_07_crash_recovery_filename_places_second_before_truncation_and_parses_ts() {
        let dir = temp_policy_dir("opus_07_crash_recovery");
        let long_name = format!("{}.ass", "a".repeat(200));
        let path_a = dir.join("ep_a").join(&long_name);
        let path_b = dir.join("ep_b").join(&long_name);
        let main_dump = crate::crash_recovery_filename(
            Some(&path_a),
            "untitled",
            false,
            4242,
            1,
            1_700_000_001_234,
        );
        let main_dump_b = crate::crash_recovery_filename(
            Some(&path_b),
            "untitled",
            false,
            4242,
            2,
            1_700_000_001_234,
        );
        let sec_dump = crate::crash_recovery_filename(
            Some(&path_a),
            "second_sub",
            true,
            4242,
            3,
            1_700_000_001_234,
        );
        assert_ne!(main_dump, main_dump_b);
        assert!(main_dump.len() < 255);
        assert!(sec_dump.len() < 255);
        assert!(is_crash_recovery_filename(&main_dump));
        assert!(is_crash_recovery_filename(&sec_dump));
        assert!(!is_second_sub_autosave_filename(&main_dump));
        assert!(is_second_sub_autosave_filename(&sec_dump));
        let (raw, key, pid, ts) = parse_crash_recovery_parts(&sec_dump).expect("parse sec dump");
        assert_eq!(pid, Some(4242));
        assert_eq!(ts, Some(1_700_000_001));
        assert!(key.ends_with(".second"), "key={key} raw={raw}");
        assert!(!raw.contains("1700000001234"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn w23_live_qa_d08_display_name_strips_hash_before_second_suffix() {
        assert_eq!(
            display_name_from_stem_key("core02_sec.fedcba9876543210.second"),
            "core02_sec.second"
        );
        assert_eq!(
            display_name_from_stem_key("core02_sec.fedcba9876543210"),
            "core02_sec"
        );
        assert_eq!(
            display_name_from_stem_key("second_sub.second"),
            "second_sub.second"
        );

        let dir = temp_policy_dir("live_qa_d08_second_display");
        let snap =
            dir.join("core02_sec.fedcba9876543210.second.AUTOSAVE.1700000000000-00000001.ass");
        fs::write(&snap, b"[Script Info]\n").expect("write sec snap");

        let groups = list_autosave_groups(&dir).expect("groups");
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].display_name, "core02_sec.second");
        assert!(
            !groups[0].display_name.contains("fedcba9876543210"),
            "second autosave display name must strip 16-hex hash: {:?}",
            groups[0].display_name
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
