//! Owner autosave policy (2026-12-02): age-based retention cleanup, fake-clock cadence
//! scheduler, and document-grouped autosave listing for Aegisub's "Open autosave file" dialog.

use std::collections::HashMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::{
    AutosaveConfig, AutosaveError, classify_io_err, cmp_autosave_paths, has_ass_extension,
    is_aegisub_timestamp, is_instance_tag, is_regular_entry, parse_autosave_order_key,
};

const SECS_PER_DAY: u64 = 86_400;

/// Returns `true` if `file_name` is an autosave `.ass` file (never a dotfile, session lock,
/// guard file, autobackup `.ORIGINAL.`, or unrelated file).
fn is_autosave_filename(file_name: &str) -> bool {
    if file_name.starts_with('.') || !has_ass_extension(file_name) {
        return false;
    }
    file_name.contains(".AUTOSAVE.")
        || file_name
            .get(file_name.len().saturating_sub(13)..)
            .is_some_and(|tail| tail.eq_ignore_ascii_case(".AUTOSAVE.ass"))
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
        if !is_autosave_filename(name) {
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

/// Parses an Aegisub `YYYY-MM-DD-HH-MM-SS` timestamp into Unix seconds (UTC).
fn parse_aegisub_timestamp_secs(tag: &str) -> Option<u64> {
    let mut parts = tag.split('-');
    let year: i64 = parts.next()?.parse().ok()?;
    let month: u32 = parts.next()?.parse().ok()?;
    let day: u32 = parts.next()?.parse().ok()?;
    let hour: u64 = parts.next()?.parse().ok()?;
    let minute: u64 = parts.next()?.parse().ok()?;
    let second: u64 = parts.next()?.parse().ok()?;
    if parts.next().is_some()
        || !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 59
    {
        return None;
    }

    // Howard Hinnant's days-from-civil algorithm.
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400).cast_unsigned();
    let m = u64::from(month);
    let d = u64::from(day);
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe.cast_signed() - 719_468;
    if days < 0 {
        return None;
    }
    let secs = days
        .cast_unsigned()
        .checked_mul(SECS_PER_DAY)?
        .checked_add(hour * 3_600 + minute * 60 + second)?;
    Some(secs)
}

/// Splits `<stem_with_instance>` into `(raw_stem, stem_key, optional_instance_pid)` and optional
/// Aegisub/hlouis timestamp seconds from `file_name`.
fn parse_autosave_parts(file_name: &str) -> Option<(&str, &str, Option<u32>, Option<u64>)> {
    if !is_autosave_filename(file_name) {
        return None;
    }

    let (raw_stem, ts_secs) = if file_name.len() > 13 {
        let suffix_start = file_name.len() - 13;
        if file_name.is_char_boundary(suffix_start)
            && file_name[suffix_start..].eq_ignore_ascii_case(".AUTOSAVE.ass")
        {
            let before = &file_name[..suffix_start];
            let (stem, ts_tag) = before.rsplit_once('.')?;
            if !is_aegisub_timestamp(ts_tag) || stem.is_empty() {
                return None;
            }
            (stem, parse_aegisub_timestamp_secs(ts_tag))
        } else {
            let (raw_stem, _) = file_name.rsplit_once(".AUTOSAVE.")?;
            if raw_stem.is_empty() {
                return None;
            }
            (
                raw_stem,
                parse_autosave_order_key(file_name).map(|(ms, _)| ms / 1_000),
            )
        }
    } else {
        return None;
    };

    let (stem_key, instance_pid) = if let Some((prefix, suffix)) = raw_stem.rsplit_once('.')
        && let Some(tag) = suffix.strip_prefix('p')
        && is_instance_tag(tag)
    {
        let pid = tag
            .split_once('-')
            .and_then(|(pid_s, _)| pid_s.parse::<u32>().ok());
        (prefix, pid)
    } else {
        (raw_stem, None)
    };
    Some((raw_stem, stem_key, instance_pid, ts_secs))
}

#[inline]
fn is_untitled_stem_key(stem_key: &str) -> bool {
    stem_key.eq_ignore_ascii_case("untitled")
        || stem_key.eq_ignore_ascii_case("untitled.second")
        || stem_key.eq_ignore_ascii_case("second_sub.second")
}

/// Removes transient unsaved `Untitled` autosave files (`untitled.AUTOSAVE.*.ass`,
/// `untitled.p<pid>-<seq>.AUTOSAVE.*.ass`, `untitled.second*.AUTOSAVE.*.ass`, and legacy
/// `untitled.<ts>.AUTOSAVE.ass`) in `autosave_dir` on clean shutdown.
///
/// Never deletes named or path-namespaced subtitle autosaves (including a saved disk file literally
/// named `untitled.ass`, whose stem has a `.<hash16>` namespace suffix), `.ORIGINAL.` backups,
/// session locks owned by another live process, or temporary crash remnants.
///
/// # Errors
/// Returns [`AutosaveError`] if `autosave_dir` cannot be read or an untitled autosave file cannot
/// be removed.
pub fn cleanup_untitled_autosaves(autosave_dir: &Path) -> Result<usize, AutosaveError> {
    if !autosave_dir.exists() {
        return Ok(0);
    }

    let entries =
        fs::read_dir(autosave_dir).map_err(|e| classify_io_err(autosave_dir.to_path_buf(), e))?;
    let mut removed = 0usize;
    let mut first_failure: Option<AutosaveError> = None;
    let my_pid = std::process::id();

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
        // Preserve autosaves belonging to another currently live secondary window.
        if let Some(pid) = instance_pid
            && pid != my_pid
            && matches!(
                crate::inspect_lock_file(&autosave_dir.join(format!("{raw_stem}.session.lock"))),
                crate::LockStatus::Live { .. }
            )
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

/// Strips a trailing `.<16 hex chars>` path-namespace hash suffix to produce a readable name.
fn display_name_from_stem_key(stem_key: &str) -> String {
    let base = if let Some((prefix, suffix)) = stem_key.rsplit_once('.')
        && suffix.len() == 16
        && suffix.bytes().all(|b| b.is_ascii_hexdigit())
    {
        prefix
    } else {
        stem_key
    };
    if base.is_empty() {
        "Untitled".to_owned()
    } else {
        base.to_owned()
    }
}

/// Extracts `(stem_key, display_name, optional_filename_unix_secs)` from an autosave filename.
fn parse_autosave_identity(file_name: &str) -> Option<(String, String, Option<u64>)> {
    let (_, stem_key, _, ts_secs) = parse_autosave_parts(file_name)?;
    let display_name = display_name_from_stem_key(stem_key);
    Some((stem_key.to_owned(), display_name, ts_secs))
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

    let entries =
        fs::read_dir(autosave_dir).map_err(|e| classify_io_err(autosave_dir.to_path_buf(), e))?;
    let mut grouped: HashMap<String, (String, Vec<AutosaveVersionEntry>)> = HashMap::new();

    for entry in entries {
        let entry = entry.map_err(|e| classify_io_err(autosave_dir.to_path_buf(), e))?;
        let fname = entry.file_name();
        let Some(name) = fname.to_str() else {
            continue;
        };
        let Some((stem_key, display_name, filename_ts)) = parse_autosave_identity(name) else {
            continue;
        };
        let path = entry.path();
        if !is_regular_entry(&entry, &path) {
            continue;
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
        let timestamp_unix_secs = filename_ts.unwrap_or(mtime_secs);
        let version = AutosaveVersionEntry {
            path,
            timestamp_unix_secs,
            display_time: format_autosave_timestamp(timestamp_unix_secs),
            size_bytes: meta.len(),
        };
        grouped
            .entry(stem_key)
            .or_insert_with(|| (display_name, Vec::new()))
            .1
            .push(version);
    }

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

    Ok(groups)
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

        // With `now` = SystemTime::now() + 15 days and max_age_days = 14, all 20 autosaves expire,
        // while live session lock and unrelated file remain intact.
        let now_plus_15d = SystemTime::now() + Duration::from_secs(15 * SECS_PER_DAY);
        let removed_15d =
            prune_expired_autosaves(&cfg.autosave_dir, cfg.max_age_days, now_plus_15d)
                .expect("prune 15d");
        assert_eq!(removed_15d, 20);
        assert!(lock.path().exists(), "live session lock must not be pruned");
        assert!(unrelated.exists(), "unrelated file must not be pruned");
        assert_eq!(
            list_autosave_groups(&cfg.autosave_dir)
                .expect("list empty")
                .len(),
            0
        );

        drop(lock);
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
        let ep03_utc = parse_aegisub_timestamp_secs("2026-12-02-19-47-52").expect("parse ep03");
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
        let utc_secs = parse_aegisub_timestamp_secs("2026-12-02-19-47-52").expect("parse");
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
        let u1 = dir.join("untitled.AUTOSAVE.1700000001000-1.ass");
        let u2 = dir.join(format!(
            "untitled.p{}-1.AUTOSAVE.1700000002000-1.ass",
            std::process::id()
        ));
        let u_sec = dir.join("untitled.second.AUTOSAVE.1700000003000-1.ass");
        let u_legacy = dir.join("untitled.2026-12-02-19-47-52.AUTOSAVE.ass");
        let named = dir.join("ep01.0123456789abcdef.AUTOSAVE.1700000004000-1.ass");
        let saved_untitled = dir.join("untitled.fedcba9876543210.AUTOSAVE.1700000005000-1.ass");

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
}
