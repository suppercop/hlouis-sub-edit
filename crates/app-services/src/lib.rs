//! Application services: zero-alloc-steady-state log ring buffer, fast log filtering/export,
//! safe panic/crash report builder, and offline GitHub release version checker.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

pub mod version;

use std::fmt::Write as _;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;
pub use version::{
    ReleaseChannel, ReleaseInfo, SemVer, UpdateCheckState, VersionError,
    parse_github_releases_json, parse_github_releases_with_skipped,
};

/// Log severity level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum LogLevel {
    Trace = 0,
    Debug = 1,
    Info = 2,
    Warn = 3,
    Error = 4,
}

impl LogLevel {
    /// Short uppercase tag for log lines and exported files.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Trace => "TRACE",
            Self::Debug => "DEBUG",
            Self::Info => "INFO",
            Self::Warn => "WARN",
            Self::Error => "ERROR",
        }
    }
}

/// One entry stored inside [`LogRingBuffer`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogEntry {
    pub timestamp_ms: u64,
    pub level: LogLevel,
    pub source: &'static str,
    pub message: String,
}

/// Fixed-capacity ring buffer for application logs.
///
/// Once filled to `capacity`, [`Self::push`] overwrites the oldest slot in place and reuses its
/// `String` allocation (`push_str` after `clear`), keeping steady-state appends well under 100 ns.
#[derive(Debug, Clone)]
pub struct LogRingBuffer {
    slots: Vec<LogEntry>,
    /// Compact 1-byte-per-entry level shadow array so `filter_into` scans 48x less memory
    /// before touching `slots`.
    levels: Vec<u8>,
    capacity: usize,
    head: usize,
    len: usize,
}

impl LogRingBuffer {
    /// Creates a new ring buffer holding up to `capacity` entries (`>= 1`).
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            slots: Vec::with_capacity(cap),
            levels: Vec::with_capacity(cap),
            capacity: cap,
            head: 0,
            len: 0,
        }
    }

    /// Number of entries currently stored.
    #[inline]
    #[must_use]
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` if no entries have been logged.
    #[inline]
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Clears all stored entries while retaining underlying buffer capacity.
    pub fn clear(&mut self) {
        self.slots.clear();
        self.levels.clear();
        self.head = 0;
        self.len = 0;
    }

    #[cold]
    #[inline(never)]
    fn push_growing(
        &mut self,
        timestamp_ms: u64,
        level: LogLevel,
        source: &'static str,
        message: &str,
    ) {
        let mut msg = String::with_capacity(message.len().max(64));
        msg.push_str(message);
        self.slots.push(LogEntry {
            timestamp_ms,
            level,
            source,
            message: msg,
        });
        self.levels.push(level as u8);
        self.len = self.slots.len();
    }

    /// Appends a log entry. Reuses the overwritten slot's `String` buffer once at capacity (< 50 ns).
    #[inline]
    pub fn push(
        &mut self,
        timestamp_ms: u64,
        level: LogLevel,
        source: &'static str,
        message: &str,
    ) {
        if self.slots.len() < self.capacity {
            self.push_growing(timestamp_ms, level, source, message);
            return;
        }
        let head = self.head;
        let next = head + 1;
        self.head = if next == self.capacity { 0 } else { next };
        if let Some(slot) = self.slots.get_mut(head) {
            slot.timestamp_ms = timestamp_ms;
            if slot.level != level {
                slot.level = level;
                if let Some(lvl) = self.levels.get_mut(head) {
                    *lvl = level as u8;
                }
            }
            slot.source = source;
            slot.message.clear();
            slot.message.push_str(message);
        }
    }

    /// Returns the `logical_idx`-th entry from oldest (`0`) to newest (`len() - 1`).
    #[inline]
    #[must_use]
    pub fn get(&self, logical_idx: usize) -> Option<&LogEntry> {
        if logical_idx >= self.len {
            return None;
        }
        let phys = if self.len < self.capacity {
            logical_idx
        } else {
            let sum = self.head + logical_idx;
            if sum >= self.capacity {
                sum - self.capacity
            } else {
                sum
            }
        };
        self.slots.get(phys)
    }

    /// Iterates over all stored entries in chronological order (oldest to newest).
    pub fn iter(&self) -> impl Iterator<Item = &LogEntry> {
        let (first, second) = self.slices();
        first.iter().chain(second.iter())
    }

    #[inline]
    fn slices(&self) -> (&[LogEntry], &[LogEntry]) {
        if self.len < self.capacity {
            (&self.slots[..self.len], &[])
        } else {
            (&self.slots[self.head..], &self.slots[..self.head])
        }
    }

    #[inline]
    fn level_slices(&self) -> (&[u8], &[u8]) {
        if self.len < self.capacity {
            (&self.levels[..self.len], &[])
        } else {
            (&self.levels[self.head..], &self.levels[..self.head])
        }
    }

    /// Filters entries by minimum [`LogLevel`], optional case-insensitive ASCII `source`
    /// substring, and optional case-insensitive ASCII `query` substring, writing matching
    /// logical indices into `out` (zero allocation on reuse for queries <= 128 bytes).
    pub fn filter_into(
        &self,
        min_level: LogLevel,
        source_filter: Option<&str>,
        query: Option<&str>,
        out: &mut Vec<usize>,
    ) {
        out.clear();
        let min_lvl = min_level as u8;

        let mut src_stack = [0u8; 64];
        let mut src_heap = Vec::new();
        let src_lower: &[u8] = match source_filter.filter(|s| !s.is_empty()) {
            None => &[],
            Some(s) => lowercase_ascii_bytes(s.as_bytes(), &mut src_stack, &mut src_heap),
        };

        let mut q_stack = [0u8; 128];
        let mut q_heap = Vec::new();
        let q_lower: &[u8] = match query.filter(|q| !q.is_empty()) {
            None => &[],
            Some(q) => lowercase_ascii_bytes(q.as_bytes(), &mut q_stack, &mut q_heap),
        };

        let (first_lvls, second_lvls) = self.level_slices();
        let (first_slots, second_slots) = self.slices();

        filter_slice(first_lvls, first_slots, 0, min_lvl, src_lower, q_lower, out);
        if !second_lvls.is_empty() {
            filter_slice(
                second_lvls,
                second_slots,
                first_lvls.len(),
                min_lvl,
                src_lower,
                q_lower,
                out,
            );
        }
    }

    /// Exports all stored log entries in chronological order to `path`.
    ///
    /// # Errors
    /// Returns [`std::io::Error`] if creating or writing the file fails.
    pub fn export_to_file(&self, path: &Path) -> std::io::Result<()> {
        let file = File::create(path)?;
        let mut writer = BufWriter::new(file);
        for e in self.iter() {
            write_log_line(&mut writer, e)?;
        }
        writer.flush()
    }

    /// Exports only the entries at the given logical `indices` (e.g. from [`Self::filter_into`])
    /// to `path`.
    ///
    /// # Errors
    /// Returns [`std::io::Error`] if creating or writing the file fails.
    pub fn export_filtered_to_file(&self, indices: &[usize], path: &Path) -> std::io::Result<()> {
        let file = File::create(path)?;
        let mut writer = BufWriter::new(file);
        for &idx in indices {
            if let Some(e) = self.get(idx) {
                write_log_line(&mut writer, e)?;
            }
        }
        writer.flush()
    }
}

fn write_log_line(writer: &mut impl Write, e: &LogEntry) -> std::io::Result<()> {
    writeln!(
        writer,
        "[{:>10} ms] [{}] [{}] {}",
        e.timestamp_ms,
        e.level.as_str(),
        e.source,
        e.message
    )
}

#[inline]
fn lowercase_ascii_bytes<'a>(input: &[u8], stack: &'a mut [u8], heap: &'a mut Vec<u8>) -> &'a [u8] {
    if input.len() <= stack.len() {
        for (dst, &src) in stack.iter_mut().zip(input) {
            *dst = src.to_ascii_lowercase();
        }
        &stack[..input.len()]
    } else {
        heap.clear();
        heap.reserve(input.len());
        heap.extend(input.iter().map(u8::to_ascii_lowercase));
        heap.as_slice()
    }
}

fn filter_slice(
    levels: &[u8],
    slots: &[LogEntry],
    base_idx: usize,
    min_lvl: u8,
    src_lower: &[u8],
    q_lower: &[u8],
    out: &mut Vec<usize>,
) {
    let has_src = !src_lower.is_empty();
    let has_q = !q_lower.is_empty();
    for (i, &lvl) in levels.iter().enumerate() {
        if lvl < min_lvl {
            continue;
        }
        if has_src || has_q {
            let entry = &slots[i];
            if has_src && !contains_ascii_icase(entry.source.as_bytes(), src_lower) {
                continue;
            }
            if has_q && !contains_ascii_icase(entry.message.as_bytes(), q_lower) {
                continue;
            }
        }
        out.push(base_idx + i);
    }
}

/// Zero-allocation ASCII case-insensitive substring match (`needle_lower` must already be ASCII
/// lowercase).
#[inline]
fn contains_ascii_icase(haystack: &[u8], needle_lower: &[u8]) -> bool {
    let nlen = needle_lower.len();
    if nlen == 0 {
        return true;
    }
    if haystack.len() < nlen {
        return false;
    }
    let first = needle_lower[0];
    let rest = &needle_lower[1..];
    let limit = haystack.len() - nlen;
    if first.is_ascii_lowercase() {
        let mut i = 0usize;
        while i <= limit {
            if (haystack[i] | 0x20) == first && haystack[i + 1..i + nlen].eq_ignore_ascii_case(rest)
            {
                return true;
            }
            i += 1;
        }
    } else {
        let mut i = 0usize;
        while i <= limit {
            if haystack[i] == first && haystack[i + 1..i + nlen].eq_ignore_ascii_case(rest) {
                return true;
            }
            i += 1;
        }
    }
    false
}

/// Structured panic / crash context passed to [`build_crash_report`].
#[derive(Debug, Clone)]
pub struct CrashContext<'a> {
    pub app_version: &'a str,
    pub os_info: &'a str,
    pub thread_name: &'a str,
    pub panic_message: &'a str,
    pub location: Option<&'a str>,
    pub backtrace: Option<&'a str>,
}

/// Builds a human-readable plain-text crash report combining panic details and the last
/// `tail_logs` entries from `log`.
#[must_use]
pub fn build_crash_report(ctx: &CrashContext<'_>, log: &LogRingBuffer, tail_logs: usize) -> String {
    let mut out = String::with_capacity(2048);
    let _ = writeln!(out, "=== hlouis-sub-edit Crash Report ===");
    let _ = writeln!(out, "App Version : {}", ctx.app_version);
    let _ = writeln!(out, "OS          : {}", ctx.os_info);
    let _ = writeln!(out, "Thread      : {}", ctx.thread_name);
    let _ = writeln!(out, "Panic       : {}", ctx.panic_message);
    if let Some(loc) = ctx.location {
        let _ = writeln!(out, "Location    : {loc}");
    }
    if let Some(bt) = ctx.backtrace {
        let _ = writeln!(out, "\n--- Backtrace ---\n{bt}");
    }
    let _ = writeln!(out, "\n--- Recent Log Entries ---");
    let skip = log.len().saturating_sub(tail_logs);
    for e in log.iter().skip(skip) {
        let _ = writeln!(
            out,
            "[{:>10} ms] [{}] [{}] {}",
            e.timestamp_ms,
            e.level.as_str(),
            e.source,
            e.message
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn log_ring_buffer_wrap_filter_export_and_crash_report() {
        let mut log = LogRingBuffer::with_capacity(3);
        log.push(1, LogLevel::Info, "media", "opened video.mkv");
        log.push(2, LogLevel::Warn, "ass", "bad timestamp on line 4");
        log.push(3, LogLevel::Error, "render", "libass font fallback");
        log.push(4, LogLevel::Debug, "audio", "decoded block 0");

        // Oldest entry ("opened video.mkv") overwritten cleanly
        assert_eq!(log.len(), 3);
        assert_eq!(log.get(0).expect("0").message, "bad timestamp on line 4");
        assert_eq!(log.get(2).expect("2").message, "decoded block 0");

        let mut hits = Vec::new();
        log.filter_into(LogLevel::Warn, None, Some("FONT"), &mut hits);
        assert_eq!(hits, vec![1]);

        let dir = tempdir().expect("tmp");
        let path = dir.path().join("app.log");
        log.export_to_file(&path).expect("export");
        let exported = std::fs::read_to_string(&path).expect("read");
        assert!(exported.contains("libass font fallback"));

        let filtered_path = dir.path().join("filtered.log");
        log.export_filtered_to_file(&hits, &filtered_path)
            .expect("export filtered");
        let filtered_txt = std::fs::read_to_string(&filtered_path).expect("read filtered");
        assert!(filtered_txt.contains("libass font fallback"));
        assert!(!filtered_txt.contains("decoded block 0"));

        let report = build_crash_report(
            &CrashContext {
                app_version: "0.2.0",
                os_info: "Windows 11 x64",
                thread_name: "main",
                panic_message: "index out of bounds",
                location: Some("crates/app/src/main.rs:42"),
                backtrace: None,
            },
            &log,
            10,
        );
        assert!(report.contains("hlouis-sub-edit Crash Report"));
        assert!(report.contains("libass font fallback"));
    }

    #[test]
    fn filter_source_substring_case_insensitive_and_clear() {
        let mut log = LogRingBuffer::with_capacity(4);
        log.push(1, LogLevel::Info, "media-decode", "frame 1");
        log.push(2, LogLevel::Info, "render-gpu", "upload ok");
        log.push(3, LogLevel::Warn, "media-audio", "underrun");

        let mut hits = Vec::new();
        // Regression: source_filter matches case-insensitive substring as documented
        log.filter_into(LogLevel::Trace, Some("MEDIA"), None, &mut hits);
        assert_eq!(hits, vec![0, 2]);

        log.clear();
        assert!(log.is_empty());
        assert_eq!(log.len(), 0);
        assert!(log.get(0).is_none());
        log.push(10, LogLevel::Error, "app", "after clear");
        assert_eq!(log.len(), 1);
        assert_eq!(log.get(0).expect("0").message, "after clear");
    }

    #[test]
    fn github_releases_semver_channel_skip_and_rate_limit() {
        let json = r#"[
            {"tag_name": "v1.2.0-beta.1", "name": "1.2 Beta", "html_url": "https://example.invalid/1.2b", "prerelease": true, "draft": false, "body": "beta"},
            {"tag_name": "v1.1.0", "name": "1.1 Stable", "html_url": "https://example.invalid/1.1", "prerelease": false, "draft": false, "body": "stable"},
            {"tag_name": "v1.3.0", "name": "Draft", "html_url": "", "prerelease": false, "draft": true, "body": ""}
        ]"#;
        let releases = parse_github_releases_json(json).expect("parse");
        let cur = SemVer::parse("1.0.0").expect("cur");
        let mut state = UpdateCheckState::default();

        // Stable channel picks v1.1.0 (ignores prerelease and draft)
        let upd = state.find_update(&cur, &releases).expect("upd");
        assert_eq!(upd.tag_name, "v1.1.0");

        // Skip v1.1.0 -> no stable update left
        state.skip_version(upd.version.clone());
        assert!(state.find_update(&cur, &releases).is_none());

        // Switching to PreRelease channel surfaces v1.2.0-beta.1
        state.channel = ReleaseChannel::PreRelease;
        assert_eq!(
            state.find_update(&cur, &releases).expect("pre").tag_name,
            "v1.2.0-beta.1"
        );

        // Rate limit & remind later
        state.last_check_epoch_sec = 100_000;
        assert!(!state.should_check(100_500));
        assert!(state.should_check(200_000));
        state.remind_later(200_000, 3600);
        assert!(!state.should_check(201_000));
        assert!(state.should_check(204_000));
    }

    #[test]
    fn semver_build_metadata_prerelease_numeric_and_skip_regressions() {
        // Regression: build metadata containing '-' must not be misparsed as prerelease
        let with_build = SemVer::parse("V1.2.3+build-42").expect("build");
        assert!(!with_build.is_prerelease());
        assert_eq!(with_build, SemVer::parse("1.2.3").expect("plain"));

        // Regression: build metadata after prerelease must be stripped
        let pre_build = SemVer::parse("1.2.3-beta.2+sha.abc").expect("pre+build");
        let pre_plain = SemVer::parse("1.2.3-beta.2").expect("pre");
        assert_eq!(pre_build, pre_plain);

        // Regression: numeric prerelease identifiers compare numerically (beta.2 < beta.10)
        let beta2 = SemVer::parse("1.2.3-beta.2").expect("b2");
        let beta10 = SemVer::parse("1.2.3-beta.10").expect("b10");
        assert!(beta2 < beta10);

        // Regression: invalid empty prerelease / build / leading '+' rejected
        assert!(SemVer::parse("1.2.3-").is_err());
        assert!(SemVer::parse("1.2.3+").is_err());
        assert!(SemVer::parse("1.+2.3").is_err());
        assert!(SemVer::parse("1.2.3-alpha..1").is_err());

        // Regression: first check (last_check_epoch_sec == 0) allowed even at small epoch
        let state = UpdateCheckState::default();
        assert!(state.should_check(100));

        // Regression: skipping v1.1.0 also suppresses older v1.0.5
        let json = r#"[
            {"tag_name": "v1.1.0", "prerelease": false, "draft": false},
            {"tag_name": "v1.0.5", "prerelease": false, "draft": false}
        ]"#;
        let releases = parse_github_releases_json(json).expect("parse");
        let mut st = UpdateCheckState::default();
        st.skip_version(SemVer::parse("1.1.0").expect("v"));
        assert!(
            st.find_update(&SemVer::parse("1.0.0").expect("c"), &releases)
                .is_none()
        );
    }
}
