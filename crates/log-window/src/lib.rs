//! Structured `tracing` ring-buffer logger + egui Event Log window with search, per-module
//! filtering, copy, save-to-file, and privacy-respecting problem report bundles.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use egui::{RichText, ScrollArea, Ui};
use i18n_catalog::Catalog;
use settings::AppSettings;
use std::fmt::{self, Write as _};
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::Layer;
use tracing_subscriber::layer::Context;

/// Numeric log severity matching `tracing::Level`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum LogLevel {
    Trace = 0,
    Debug = 1,
    Info = 2,
    Warn = 3,
    Error = 4,
}

impl LogLevel {
    /// Converts from `tracing::Level`.
    #[must_use]
    pub const fn from_tracing(level: &Level) -> Self {
        match *level {
            Level::TRACE => Self::Trace,
            Level::DEBUG => Self::Debug,
            Level::INFO => Self::Info,
            Level::WARN => Self::Warn,
            Level::ERROR => Self::Error,
        }
    }

    /// Short uppercase tag for display and file export.
    #[must_use]
    pub const fn tag(self) -> &'static str {
        match self {
            Self::Trace => "TRACE",
            Self::Debug => "DEBUG",
            Self::Info => "INFO",
            Self::Warn => "WARN",
            Self::Error => "ERROR",
        }
    }
}

/// One structured log entry stored in the bounded ring buffer.
#[derive(Debug, Clone)]
pub struct LogRecord {
    pub timestamp_ms: u64,
    pub level: LogLevel,
    pub target: String,
    pub message: String,
}

/// Thread-safe bounded ring buffer backing both [`TracingRingLayer`] and [`show_log_window`].
#[derive(Debug, Clone)]
pub struct RingLogBuffer {
    shared: Arc<RingShared>,
}

#[derive(Debug)]
struct RingShared {
    len: AtomicUsize,
    revision: AtomicU64,
    inner: Mutex<RingInner>,
}

#[derive(Debug)]
struct RingInner {
    capacity: usize,
    head: usize,
    revision: u64,
    entries: Vec<LogRecord>,
}

impl RingInner {
    fn iter_chronological(&self) -> impl Iterator<Item = &LogRecord> {
        let (first, second) = if self.entries.len() < self.capacity {
            (self.entries.as_slice(), &[][..])
        } else {
            (&self.entries[self.head..], &self.entries[..self.head])
        };
        first.iter().chain(second.iter())
    }
}

/// Zero-allocation ASCII case-insensitive substring check (`needle_lower` must already be ASCII
/// lowercase).
#[inline]
fn contains_ascii_ci(haystack: &str, needle_lower: &str) -> bool {
    let h = haystack.as_bytes();
    let n = needle_lower.as_bytes();
    if n.is_empty() {
        return true;
    }
    if n.len() > h.len() {
        return false;
    }
    let first = n[0];
    let limit = h.len() - n.len();
    let mut i = 0;
    while i <= limit {
        if h[i].to_ascii_lowercase() == first {
            let mut matched = true;
            let mut j = 1;
            while j < n.len() {
                if h[i + j].to_ascii_lowercase() != n[j] {
                    matched = false;
                    break;
                }
                j += 1;
            }
            if matched {
                return true;
            }
        }
        i += 1;
    }
    false
}

#[inline]
fn record_matches(r: &LogRecord, min_level: LogLevel, m_low: &str, s_low: &str) -> bool {
    r.level >= min_level
        && (m_low.is_empty() || contains_ascii_ci(&r.target, m_low))
        && (s_low.is_empty()
            || contains_ascii_ci(&r.message, s_low)
            || contains_ascii_ci(&r.target, s_low))
}

impl RingLogBuffer {
    /// Creates a ring buffer retaining at most `capacity` recent entries.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            shared: Arc::new(RingShared {
                len: AtomicUsize::new(0),
                revision: AtomicU64::new(0),
                inner: Mutex::new(RingInner {
                    capacity: cap,
                    head: 0,
                    revision: 0,
                    entries: Vec::with_capacity(cap),
                }),
            }),
        }
    }

    /// Appends one entry, evicting the oldest entry if full (zero heap allocations once at
    /// capacity).
    #[inline]
    pub fn push(&self, record: LogRecord) {
        let mut guard = self
            .shared
            .inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if guard.entries.len() < guard.capacity {
            guard.entries.push(record);
            self.shared
                .len
                .store(guard.entries.len(), Ordering::Release);
        } else {
            let idx = guard.head;
            guard.entries[idx] = record;
            let next = idx + 1;
            guard.head = if next == guard.capacity { 0 } else { next };
        }
        guard.revision = guard.revision.wrapping_add(1);
        self.shared
            .revision
            .store(guard.revision, Ordering::Release);
    }

    /// Returns the number of entries currently stored in the ring buffer (lock-free).
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.shared.len.load(Ordering::Relaxed)
    }

    /// Returns `true` when the ring buffer holds no entries.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Monotonic revision bumped on every `push` or `clear` (lock-free).
    #[inline]
    #[must_use]
    pub fn revision(&self) -> u64 {
        self.shared.revision.load(Ordering::Acquire)
    }

    /// Copies filtered entries matching `min_level`, `module_filter`, and `search`.
    #[must_use]
    pub fn snapshot_filtered(
        &self,
        min_level: LogLevel,
        module_filter: &str,
        search: &str,
    ) -> Vec<LogRecord> {
        let m_low = module_filter.to_ascii_lowercase();
        let s_low = search.to_ascii_lowercase();
        let guard = self
            .shared
            .inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        guard
            .iter_chronological()
            .filter(|r| record_matches(r, min_level, &m_low, &s_low))
            .cloned()
            .collect()
    }

    /// Formats all matching entries as plain text lines.
    #[must_use]
    pub fn format_text(&self, min_level: LogLevel, module_filter: &str, search: &str) -> String {
        let m_low = module_filter.to_ascii_lowercase();
        let s_low = search.to_ascii_lowercase();
        let guard = self
            .shared
            .inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut out = String::with_capacity(guard.entries.len().min(64) * 64);
        for r in guard
            .iter_chronological()
            .filter(|r| record_matches(r, min_level, &m_low, &s_low))
        {
            let _ = writeln!(
                out,
                "[{}] {:5} [{}] {}",
                r.timestamp_ms,
                r.level.tag(),
                r.target,
                r.message
            );
        }
        out
    }

    /// Clears all buffered entries.
    pub fn clear(&self) {
        let mut guard = self
            .shared
            .inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        guard.entries.clear();
        guard.head = 0;
        guard.revision = guard.revision.wrapping_add(1);
        self.shared.len.store(0, Ordering::Release);
        self.shared
            .revision
            .store(guard.revision, Ordering::Release);
    }

    fn fill_formatted_rows(
        &self,
        min_level: LogLevel,
        module_filter: &str,
        search: &str,
        out: &mut Vec<(LogLevel, String)>,
    ) {
        out.clear();
        let m_low = module_filter.to_ascii_lowercase();
        let s_low = search.to_ascii_lowercase();
        let guard = self
            .shared
            .inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for r in guard
            .iter_chronological()
            .filter(|r| record_matches(r, min_level, &m_low, &s_low))
        {
            let secs = (r.timestamp_ms / 1_000) % 86_400;
            let h = secs / 3_600;
            let m = (secs % 3_600) / 60;
            let s = secs % 60;
            let ms = r.timestamp_ms % 1_000;
            let mut line = String::with_capacity(32 + r.target.len() + r.message.len());
            let _ = write!(
                line,
                "[{h:02}:{m:02}:{s:02}.{ms:03}] [{:5}] [{}] {}",
                r.level.tag(),
                r.target,
                r.message
            );
            out.push((r.level, line));
        }
    }
}

/// `tracing-subscriber` layer capturing structured events directly into [`RingLogBuffer`].
pub struct TracingRingLayer {
    buffer: RingLogBuffer,
}

impl TracingRingLayer {
    /// Creates a layer writing to `buffer`.
    #[must_use]
    pub const fn new(buffer: RingLogBuffer) -> Self {
        Self { buffer }
    }
}

struct MessageVisitor {
    out: String,
}

impl Visit for MessageVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if !self.out.is_empty() {
            self.out.push(' ');
        }
        if field.name() == "message" {
            let _ = write!(self.out, "{value:?}");
        } else {
            let _ = write!(self.out, "{}={value:?}", field.name());
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if !self.out.is_empty() {
            self.out.push(' ');
        }
        if field.name() == "message" {
            self.out.push_str(value);
        } else {
            let _ = write!(self.out, "{}={value}", field.name());
        }
    }
}

impl<S: Subscriber> Layer<S> for TracingRingLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let meta = event.metadata();
        let mut visitor = MessageVisitor { out: String::new() };
        event.record(&mut visitor);
        #[allow(clippy::cast_possible_truncation)]
        let timestamp_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64);
        self.buffer.push(LogRecord {
            timestamp_ms,
            level: LogLevel::from_tracing(meta.level()),
            target: meta.target().to_owned(),
            message: visitor.out,
        });
    }
}

/// Matches a personal directory prefix at byte offset `i` in `bytes`, returning its byte length.
/// Recognizes `<drive>:\Users\`, `<drive>:/Users/` (case-insensitive), `/home/`, and `/Users/`.
#[inline]
fn personal_path_prefix_len(bytes: &[u8], i: usize) -> Option<usize> {
    let rem = &bytes[i..];
    // Windows: `[A-Za-z]:\Users\` or `[A-Za-z]:/Users/` (9 bytes)
    if rem.len() >= 9
        && rem[0].is_ascii_alphabetic()
        && rem[1] == b':'
        && (rem[2] == b'\\' || rem[2] == b'/')
        && rem[3..8].eq_ignore_ascii_case(b"users")
        && (rem[8] == b'\\' || rem[8] == b'/')
    {
        return Some(9);
    }
    if rem.starts_with(b"/home/") {
        return Some(6);
    }
    if rem.starts_with(b"/Users/") {
        return Some(7);
    }
    None
}

/// Finds the end byte offset of the username segment immediately after a personal path prefix.
/// Supports Windows usernames containing spaces (e.g. `C:\Users\John Doe\subs\ep01.ass`) when
/// terminated by a path separator before any delimiter or another path prefix.
#[inline]
fn username_segment_end(after: &str, is_windows: bool) -> usize {
    let basic_end = after
        .find(['\\', '/', ' ', '"', '\'', ',', ';', '\n', '\r'])
        .unwrap_or(after.len());
    if !is_windows || after.as_bytes().get(basic_end) != Some(&b' ') {
        return basic_end;
    }
    let bytes = after.as_bytes();
    let mut k = basic_end;
    while k < bytes.len() {
        match bytes[k] {
            b'\\' | b'/' => {
                // Only treat spaces as part of the username if the separator is not preceded by
                // whitespace (which would indicate a separate path token like ` /home/...`).
                if k > 0 && bytes[k - 1] != b' ' {
                    return k;
                }
                return basic_end;
            }
            b'"' | b'\'' | b',' | b';' | b'\n' | b'\r' | b':' => return basic_end,
            _ => k += 1,
        }
    }
    basic_end
}

/// Redacts common Windows (`<drive>:\Users\<name>\...`, `<drive>:/Users/<name>/...`) and Unix
/// (`/home/<name>/...`, `/Users/<name>/...`) personal directory paths when `include_personal_paths`
/// is `false`.
#[must_use]
pub fn redact_personal_paths(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut last_copy = 0usize;
    let mut i = 0usize;

    while i < bytes.len() {
        if let Some(prefix_len) = personal_path_prefix_len(bytes, i) {
            out.push_str(&input[last_copy..i]);
            out.push_str("<REDACTED_USER>");
            let after_start = i + prefix_len;
            let after = &input[after_start..];
            let end_rel = username_segment_end(after, prefix_len == 9);
            i = after_start + end_rel;
            last_copy = i;
        } else {
            i += 1;
        }
    }
    out.push_str(&input[last_copy..]);
    out
}

/// Builds a "Report a Problem" diagnostics bundle containing app version, OS/arch, sanitized
/// settings JSON, and recent log entries. Personal paths are redacted unless `include_personal_paths`
/// is explicitly `true`.
#[must_use]
pub fn build_problem_report_bundle(
    app_version: &str,
    settings: &AppSettings,
    buffer: &RingLogBuffer,
    include_personal_paths: bool,
) -> String {
    let settings_json = settings
        .save_json()
        .unwrap_or_else(|e| format!("<settings serialization error: {e}>"));
    let logs = buffer.format_text(LogLevel::Trace, "", "");
    let raw = format!(
        "=== HLouis Sub Edit Problem Report ===\n\
         Version: {app_version}\n\
         OS: {} ({})\n\
         Personal paths included: {include_personal_paths}\n\n\
         --- Settings ---\n{settings_json}\n\n\
         --- Event Log ---\n{logs}",
        std::env::consts::OS,
        std::env::consts::ARCH,
    );
    if include_personal_paths {
        raw
    } else {
        redact_personal_paths(&raw)
    }
}

/// Writes `content` to `path`.
///
/// # Errors
/// Returns I/O error if writing fails.
pub fn save_text_file(path: &Path, content: &str) -> std::io::Result<()> {
    fs::write(path, content)
}

/// Persistent UI state for the egui Log window.
#[derive(Debug, Clone)]
pub struct LogWindowState {
    pub min_level: LogLevel,
    pub module_filter: String,
    pub search: String,
    pub include_personal_paths: bool,
    pub auto_scroll: bool,
    pub last_copied: Option<String>,
    pub last_bundle: Option<String>,
    cache_revision: u64,
    cache_level: LogLevel,
    cache_module: String,
    cache_search: String,
    cache_valid: bool,
    cached_rows: Vec<(LogLevel, String)>,
}

impl Default for LogWindowState {
    fn default() -> Self {
        Self {
            min_level: LogLevel::Info,
            module_filter: String::new(),
            search: String::new(),
            include_personal_paths: false,
            auto_scroll: true,
            last_copied: None,
            last_bundle: None,
            cache_revision: 0,
            cache_level: LogLevel::Info,
            cache_module: String::new(),
            cache_search: String::new(),
            cache_valid: false,
            cached_rows: Vec::new(),
        }
    }
}

impl LogWindowState {
    fn sync_cache(&mut self, buffer: &RingLogBuffer) {
        let rev = buffer.revision();
        if self.cache_valid
            && self.cache_revision == rev
            && self.cache_level == self.min_level
            && self.cache_module == self.module_filter
            && self.cache_search == self.search
        {
            return;
        }
        buffer.fill_formatted_rows(
            self.min_level,
            &self.module_filter,
            &self.search,
            &mut self.cached_rows,
        );
        self.cache_revision = rev;
        self.cache_level = self.min_level;
        self.cache_module.clone_from(&self.module_filter);
        self.cache_search.clone_from(&self.search);
        self.cache_valid = true;
    }
}

/// Renders the egui Event Log window with search, level/module filters, Clear, Auto-scroll, Copy,
/// and Problem Report export.
pub fn show_log_window(
    ui: &mut Ui,
    state: &mut LogWindowState,
    buffer: &RingLogBuffer,
    settings: &AppSettings,
    app_version: &str,
    catalog: &Catalog,
) {
    ui.horizontal(|ui| {
        ui.label("Level:");
        for lvl in [
            LogLevel::Trace,
            LogLevel::Debug,
            LogLevel::Info,
            LogLevel::Warn,
            LogLevel::Error,
        ] {
            if ui
                .selectable_label(state.min_level == lvl, lvl.tag())
                .clicked()
            {
                state.min_level = lvl;
            }
        }
        ui.separator();
        ui.label("Module:");
        ui.text_edit_singleline(&mut state.module_filter);
        ui.label("Search:");
        ui.text_edit_singleline(&mut state.search);
    });

    ui.horizontal(|ui| {
        if ui
            .button(catalog.get("log-copy").unwrap_or("Copy"))
            .clicked()
        {
            let txt = buffer.format_text(state.min_level, &state.module_filter, &state.search);
            ui.ctx().copy_text(txt.clone());
            state.last_copied = Some(txt);
        }
        if ui
            .button(catalog.get("log-clear").unwrap_or("Clear"))
            .clicked()
        {
            buffer.clear();
        }
        if ui
            .button(
                catalog
                    .get("log-report-bundle")
                    .unwrap_or("Export Problem Report..."),
            )
            .clicked()
        {
            state.last_bundle = Some(build_problem_report_bundle(
                app_version,
                settings,
                buffer,
                state.include_personal_paths,
            ));
        }
        ui.checkbox(&mut state.auto_scroll, "Auto-scroll");
        ui.checkbox(
            &mut state.include_personal_paths,
            "Include personal file paths in report",
        );
    });

    state.sync_cache(buffer);

    ui.separator();
    let row_height =
        ui.text_style_height(&egui::TextStyle::Monospace) + ui.spacing().item_spacing.y;
    let total_rows = state.cached_rows.len();
    let warn_color = ui.visuals().warn_fg_color;
    let err_color = ui.visuals().error_fg_color;
    let weak_color = ui.visuals().weak_text_color();

    ScrollArea::vertical()
        .max_height(260.0)
        .stick_to_bottom(state.auto_scroll)
        .show_rows(ui, row_height, total_rows, |ui, range| {
            for (level, line) in &state.cached_rows[range] {
                let text = match level {
                    LogLevel::Error => RichText::new(line).monospace().color(err_color),
                    LogLevel::Warn => RichText::new(line).monospace().color(warn_color),
                    LogLevel::Trace | LogLevel::Debug => {
                        RichText::new(line).monospace().color(weak_color)
                    }
                    LogLevel::Info => RichText::new(line).monospace(),
                };
                ui.label(text);
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui_kittest::Harness;
    use i18n_catalog::Locale;
    use tracing_subscriber::layer::SubscriberExt;

    #[test]
    fn tracing_layer_captures_events_redacts_paths_and_renders_window() {
        let buf = RingLogBuffer::new(4);
        let subscriber = tracing_subscriber::registry().with(TracingRingLayer::new(buf.clone()));
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(target: "ass_core", "Loaded C:\\Users\\Alice\\subs\\ep01.ass");
            tracing::warn!(target: "mkv_subs", "Track 12 is PGS bitmap");
            tracing::error!(target: "audio", "Decode hiccup");
        });

        assert_eq!(buf.len(), 3);
        let mkv_only = buf.snapshot_filtered(LogLevel::Info, "mkv_subs", "");
        assert_eq!(mkv_only.len(), 1);

        let settings = AppSettings::default();
        let redacted = build_problem_report_bundle("0.1.0", &settings, &buf, false);
        assert!(!redacted.contains("Alice"));
        assert!(redacted.contains("<REDACTED_USER>"));

        let unredacted = build_problem_report_bundle("0.1.0", &settings, &buf, true);
        assert!(unredacted.contains("Alice"));

        // Test save_text_file
        let dir = tempfile::tempdir().expect("tempdir");
        let p = dir.path().join("report.txt");
        save_text_file(&p, &redacted).expect("save");
        assert!(
            fs::read_to_string(&p)
                .expect("read")
                .contains("HLouis Sub Edit")
        );

        // Render egui Log window
        let mut state = LogWindowState::default();
        let cat = Catalog::for_locale(Locale::En);
        let builder = Harness::builder().with_accessibility_check(false);
        let mut harness = builder.build_ui(|ui| {
            show_log_window(ui, &mut state, &buf, &settings, "0.1.0", &cat);
        });
        harness.run();
    }

    #[test]
    fn ring_buffer_wrap_preserves_chronological_order() {
        let buf = RingLogBuffer::new(3);
        for i in 1..=5u64 {
            buf.push(LogRecord {
                timestamp_ms: i * 100,
                level: LogLevel::Info,
                target: "mod".to_owned(),
                message: format!("msg-{i}"),
            });
        }
        assert_eq!(buf.len(), 3);
        let snap = buf.snapshot_filtered(LogLevel::Trace, "", "");
        let msgs: Vec<&str> = snap.iter().map(|r| r.message.as_str()).collect();
        assert_eq!(msgs, vec!["msg-3", "msg-4", "msg-5"]);
    }

    #[test]
    fn redact_handles_case_insensitive_windows_and_unix_without_extra_newline() {
        let input = r"D:\users\Bob\a.ass C:/Users/Carol/b.ass /home/dave/c.ass /Users/eve/d.ass";
        let out = redact_personal_paths(input);
        assert!(!out.ends_with('\n'));
        assert!(!out.contains("Bob"));
        assert!(!out.contains("Carol"));
        assert!(!out.contains("dave"));
        assert!(!out.contains("eve"));
        assert_eq!(out.matches("<REDACTED_USER>").count(), 4);
    }

    #[test]
    fn redact_handles_windows_username_with_spaces() {
        let input = r"Opened C:\Users\John Doe\Documents\ep01.ass cleanly";
        let out = redact_personal_paths(input);
        assert!(!out.contains("John"));
        assert!(!out.contains("Doe"));
        assert_eq!(out, r"Opened <REDACTED_USER>\Documents\ep01.ass cleanly");
    }

    #[test]
    fn ring_buffer_recovers_after_poisoned_mutex() {
        let buf = RingLogBuffer::new(4);
        let shared = Arc::clone(&buf.shared);
        let _ = std::thread::spawn(move || {
            let _guard = shared.inner.lock().expect("lock");
            panic!("intentional poison");
        })
        .join();

        buf.push(LogRecord {
            timestamp_ms: 42,
            level: LogLevel::Error,
            target: "app".to_owned(),
            message: "still logging".to_owned(),
        });
        assert_eq!(buf.len(), 1);
        let snap = buf.snapshot_filtered(LogLevel::Trace, "", "");
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].message, "still logging");
    }
}
