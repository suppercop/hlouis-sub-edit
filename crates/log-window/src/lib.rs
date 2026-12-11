//! Structured `tracing` ring-buffer logger + egui Event Log window with search, per-module
//! filtering, copy, save-to-file, and privacy-respecting problem report bundles.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use egui::{Color32, FontId, Galley, ScrollArea, Ui};
use i18n_catalog::Catalog;
use settings::AppSettings;
use std::borrow::Cow;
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

#[derive(Debug, Clone)]
struct InnerLogRecord {
    timestamp_ms: u64,
    level: LogLevel,
    target: Cow<'static, str>,
    message: String,
}

impl From<&InnerLogRecord> for LogRecord {
    fn from(r: &InnerLogRecord) -> Self {
        Self {
            timestamp_ms: r.timestamp_ms,
            level: r.level,
            target: r.target.as_ref().to_owned(),
            message: r.message.clone(),
        }
    }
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
    total_pushed: u64,
    clear_epoch: u64,
    entries: Vec<InnerLogRecord>,
}

impl RingInner {
    fn iter_chronological(&self) -> impl DoubleEndedIterator<Item = &InnerLogRecord> {
        let (first, second) = if self.entries.len() < self.capacity {
            (self.entries.as_slice(), &[][..])
        } else {
            (&self.entries[self.head..], &self.entries[..self.head])
        };
        first.iter().chain(second.iter())
    }
}

/// Zero-allocation ASCII case-insensitive substring check (`needle_lower` must already be ASCII
/// lowercase) accelerated with 8-byte SWAR first-byte scanning.
#[inline]
fn contains_ascii_ci(haystack: &str, needle_lower: &str) -> bool {
    const HI: u64 = 0x8080_8080_8080_8080;
    let h = haystack.as_bytes();
    let n = needle_lower.as_bytes();
    if n.is_empty() {
        return true;
    }
    if n.len() > h.len() {
        return false;
    }
    let first = n[0];
    let first_alt = first.to_ascii_uppercase();
    let scan_end = h.len() - n.len() + 1;
    let scan = &h[..scan_end];
    let (chunks, rem) = scan.as_chunks::<8>();
    let mut i = 0usize;
    for &chunk in chunks {
        let w = u64::from_ne_bytes(chunk);
        let hit = if first == first_alt {
            has_byte_swar(w, first) & HI
        } else {
            (has_byte_swar(w, first) | has_byte_swar(w, first_alt)) & HI
        };
        let mut hit_le = hit.to_le();
        while hit_le != 0 {
            let off = hit_le.trailing_zeros() as usize >> 3;
            let pos = i + off;
            if (h[pos] == first || h[pos] == first_alt)
                && h[pos + 1..pos + n.len()].eq_ignore_ascii_case(&n[1..])
            {
                return true;
            }
            hit_le &= hit_le - 1;
        }
        i += 8;
    }
    for &b in rem {
        if (b == first || b == first_alt) && h[i + 1..i + n.len()].eq_ignore_ascii_case(&n[1..]) {
            return true;
        }
        i += 1;
    }
    false
}

#[inline]
fn record_matches(r: &InnerLogRecord, min_level: LogLevel, m_low: &str, s_low: &str) -> bool {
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
                    total_pushed: 0,
                    clear_epoch: 0,
                    entries: Vec::with_capacity(cap),
                }),
            }),
        }
    }

    /// Appends one entry, evicting the oldest entry if full (zero heap allocations once at
    /// capacity).
    #[inline]
    pub fn push(&self, record: LogRecord) {
        self.push_inner(InnerLogRecord {
            timestamp_ms: record.timestamp_ms,
            level: record.level,
            target: Cow::Owned(record.target),
            message: record.message,
        });
    }

    #[inline]
    fn push_inner(&self, record: InnerLogRecord) {
        let mut guard = self
            .shared
            .inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        guard.total_pushed = guard.total_pushed.wrapping_add(1);
        guard.revision = guard.revision.wrapping_add(1);
        self.shared
            .revision
            .store(guard.revision, Ordering::Release);
        if guard.entries.len() == guard.capacity {
            let idx = guard.head;
            guard.entries[idx] = record;
            let next = idx + 1;
            guard.head = if next == guard.capacity { 0 } else { next };
        } else {
            guard.entries.push(record);
            self.shared
                .len
                .store(guard.entries.len(), Ordering::Release);
        }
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
            .map(LogRecord::from)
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

    /// Resizes the retained ring capacity (`new_capacity.max(1)`), preserving the most recent
    /// entries in chronological order without wiping the log.
    pub fn set_capacity(&self, new_capacity: usize) {
        let new_cap = new_capacity.max(1);
        let mut guard = self
            .shared
            .inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if guard.capacity == new_cap {
            return;
        }
        let total = guard.entries.len();
        let skip = total.saturating_sub(new_cap);
        let mut kept = Vec::with_capacity(new_cap);
        kept.extend(guard.iter_chronological().skip(skip).cloned());
        guard.entries = kept;
        guard.capacity = new_cap;
        guard.head = 0;
        guard.clear_epoch = guard.clear_epoch.wrapping_add(1);
        guard.revision = guard.revision.wrapping_add(1);
        self.shared
            .len
            .store(guard.entries.len(), Ordering::Release);
        self.shared
            .revision
            .store(guard.revision, Ordering::Release);
    }

    /// Returns the configured maximum entry capacity of the ring buffer.
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.shared
            .inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .capacity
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
        guard.clear_epoch = guard.clear_epoch.wrapping_add(1);
        guard.revision = guard.revision.wrapping_add(1);
        self.shared.len.store(0, Ordering::Release);
        self.shared
            .revision
            .store(guard.revision, Ordering::Release);
    }

    #[inline]
    fn identity_ptr(&self) -> usize {
        Arc::as_ptr(&self.shared) as usize
    }

    #[allow(clippy::too_many_arguments)]
    fn sync_rows_into(
        &self,
        min_level: LogLevel,
        module_filter: &str,
        search: &str,
        can_incremental: bool,
        cache_clear_epoch: &mut u64,
        cache_last_seq: &mut u64,
        scratch: &mut Vec<(u64, InnerLogRecord)>,
        rows_out: &mut Vec<(LogLevel, String)>,
        seqs_out: &mut Vec<u64>,
        galleys_out: &mut Vec<Option<Arc<Galley>>>,
        extra_heights: &mut Vec<(usize, f32)>,
        extra_prefix: &mut Vec<f32>,
        total_extra_height: &mut f32,
    ) -> u64 {
        let (did_incremental, synced_rev, synced_epoch, new_last_seq, oldest_seq) = self
            .collect_log_rows_locked(
                min_level,
                module_filter,
                search,
                can_incremental,
                *cache_clear_epoch,
                *cache_last_seq,
                scratch,
            );

        if did_incremental {
            apply_incremental_log_rows(
                oldest_seq,
                new_last_seq,
                cache_last_seq,
                scratch,
                rows_out,
                seqs_out,
                galleys_out,
                extra_heights,
                extra_prefix,
                total_extra_height,
            );
            return synced_rev;
        }

        apply_full_log_rows(
            synced_epoch,
            new_last_seq,
            cache_clear_epoch,
            cache_last_seq,
            scratch,
            rows_out,
            seqs_out,
            galleys_out,
            extra_heights,
            extra_prefix,
            total_extra_height,
        );
        synced_rev
    }

    #[allow(clippy::too_many_arguments)]
    fn collect_log_rows_locked(
        &self,
        min_level: LogLevel,
        module_filter: &str,
        search: &str,
        can_incremental: bool,
        cache_clear_epoch: u64,
        cache_last_seq: u64,
        scratch: &mut Vec<(u64, InnerLogRecord)>,
    ) -> (bool, u64, u64, u64, u64) {
        let m_low = module_filter.to_ascii_lowercase();
        let s_low = search.to_ascii_lowercase();
        scratch.clear();
        let guard = self
            .shared
            .inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let len = guard.entries.len();
        let base_seq = guard.total_pushed.wrapping_sub(len as u64);
        let oldest = if len == 0 {
            0
        } else {
            base_seq.wrapping_add(1)
        };
        let newest = guard.total_pushed;
        if can_incremental
            && guard.clear_epoch == cache_clear_epoch
            && len > 0
            && oldest <= cache_last_seq
            && cache_last_seq <= newest
        {
            let tail_count = usize::try_from(newest.saturating_sub(cache_last_seq))
                .unwrap_or(len)
                .min(len);
            let skip_count = len - tail_count;
            for (idx, r) in guard.iter_chronological().enumerate().skip(skip_count) {
                if record_matches(r, min_level, &m_low, &s_low) {
                    scratch.push((base_seq.wrapping_add(idx as u64 + 1), r.clone()));
                }
            }
            (true, guard.revision, guard.clear_epoch, newest, oldest)
        } else {
            for (idx, r) in guard.iter_chronological().enumerate() {
                if record_matches(r, min_level, &m_low, &s_low) {
                    scratch.push((base_seq.wrapping_add(idx as u64 + 1), r.clone()));
                }
            }
            let full_newest = if len == 0 { 0 } else { newest };
            (
                false,
                guard.revision,
                guard.clear_epoch,
                full_newest,
                oldest,
            )
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_incremental_log_rows(
    oldest_seq: u64,
    new_last_seq: u64,
    cache_last_seq: &mut u64,
    scratch: &mut Vec<(u64, InnerLogRecord)>,
    rows_out: &mut Vec<(LogLevel, String)>,
    seqs_out: &mut Vec<u64>,
    galleys_out: &mut Vec<Option<Arc<Galley>>>,
    extra_heights: &mut Vec<(usize, f32)>,
    extra_prefix: &mut Vec<f32>,
    total_extra_height: &mut f32,
) {
    let evicted = seqs_out.partition_point(|&s| s < oldest_seq);
    if evicted > 0 {
        rows_out.drain(..evicted);
        seqs_out.drain(..evicted);
        galleys_out.drain(..evicted);
        if !extra_heights.is_empty() {
            let mut w = 0usize;
            let mut acc = 0.0f32;
            for i in 0..extra_heights.len() {
                let (r_idx, h) = extra_heights[i];
                if r_idx >= evicted {
                    let new_r = r_idx - evicted;
                    acc += h;
                    extra_heights[w] = (new_r, h);
                    extra_prefix[w] = acc;
                    w += 1;
                }
            }
            extra_heights.truncate(w);
            extra_prefix.truncate(w);
            *total_extra_height = acc;
        }
    }
    for (seq, r) in scratch.drain(..) {
        let mut line = String::new();
        write_formatted_row(&mut line, &r);
        rows_out.push((r.level, line));
        seqs_out.push(seq);
        galleys_out.push(None);
    }
    *cache_last_seq = new_last_seq;
}

#[allow(clippy::too_many_arguments)]
fn apply_full_log_rows(
    synced_epoch: u64,
    new_last_seq: u64,
    cache_clear_epoch: &mut u64,
    cache_last_seq: &mut u64,
    scratch: &mut Vec<(u64, InnerLogRecord)>,
    rows_out: &mut Vec<(LogLevel, String)>,
    seqs_out: &mut Vec<u64>,
    galleys_out: &mut Vec<Option<Arc<Galley>>>,
    extra_heights: &mut Vec<(usize, f32)>,
    extra_prefix: &mut Vec<f32>,
    total_extra_height: &mut f32,
) {
    let count = scratch.len();
    seqs_out.clear();
    for (idx, (seq, r)) in scratch.drain(..).enumerate() {
        seqs_out.push(seq);
        if let Some((slot_level, slot_buf)) = rows_out.get_mut(idx) {
            *slot_level = r.level;
            slot_buf.clear();
            write_formatted_row(slot_buf, &r);
        } else {
            let mut line = String::new();
            write_formatted_row(&mut line, &r);
            rows_out.push((r.level, line));
        }
    }
    rows_out.truncate(count);
    galleys_out.clear();
    galleys_out.resize(count, None);
    extra_heights.clear();
    extra_prefix.clear();
    *total_extra_height = 0.0;
    *cache_clear_epoch = synced_epoch;
    *cache_last_seq = new_last_seq;
}

impl RingLogBuffer {
    #[cfg(test)]
    fn fill_formatted_rows_with_scratch(
        &self,
        min_level: LogLevel,
        module_filter: &str,
        search: &str,
        scratch: &mut Vec<InnerLogRecord>,
        out: &mut Vec<(LogLevel, String)>,
    ) -> u64 {
        let m_low = module_filter.to_ascii_lowercase();
        let s_low = search.to_ascii_lowercase();
        scratch.clear();
        let rev = {
            let guard = self
                .shared
                .inner
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            scratch.extend(
                guard
                    .iter_chronological()
                    .filter(|r| record_matches(r, min_level, &m_low, &s_low))
                    .cloned(),
            );
            guard.revision
        };
        let count = scratch.len();
        for (idx, r) in scratch.drain(..).enumerate() {
            if let Some((slot_level, slot_buf)) = out.get_mut(idx) {
                *slot_level = r.level;
                slot_buf.clear();
                write_formatted_row(slot_buf, &r);
            } else {
                let mut line = String::new();
                write_formatted_row(&mut line, &r);
                out.push((r.level, line));
            }
        }
        out.truncate(count);
        rev
    }
}

fn write_formatted_row(dst: &mut String, r: &InnerLogRecord) {
    let secs = (r.timestamp_ms / 1_000) % 86_400;
    let h = secs / 3_600;
    let m = (secs % 3_600) / 60;
    let s = secs % 60;
    let ms = r.timestamp_ms % 1_000;
    dst.reserve(32 + r.target.len() + r.message.len());
    let _ = write!(
        dst,
        "[{h:02}:{m:02}:{s:02}.{ms:03}] [{:5}] [{}] {}",
        r.level.tag(),
        r.target,
        r.message
    );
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
        self.buffer.push_inner(InnerLogRecord {
            timestamp_ms,
            level: LogLevel::from_tracing(meta.level()),
            target: Cow::Borrowed(meta.target()),
            message: visitor.out,
        });
    }
}

#[inline]
const fn has_byte_swar(w: u64, byte: u8) -> u64 {
    const LO: u64 = 0x0101_0101_0101_0101;
    let x = w ^ u64::from_ne_bytes([byte; 8]);
    x.wrapping_sub(LO) & !x
}

/// Finds the next `\` or `/` byte at or after `from` using 8-byte SWAR.
#[inline]
fn find_next_slash(bytes: &[u8], from: usize) -> Option<usize> {
    const HI: u64 = 0x8080_8080_8080_8080;
    let mut i = from;
    let tail = &bytes[from..];
    let (chunks, rem) = tail.as_chunks::<8>();
    for &chunk in chunks {
        let w = u64::from_ne_bytes(chunk);
        let hit = (has_byte_swar(w, b'/') | has_byte_swar(w, b'\\')) & HI;
        if hit != 0 {
            return Some(i + (hit.to_le().trailing_zeros() as usize >> 3));
        }
        i += 8;
    }
    for &b in rem {
        if b == b'/' || b == b'\\' {
            return Some(i);
        }
        i += 1;
    }
    None
}

#[inline]
fn skip_path_sep(bytes: &[u8], mut p: usize) -> Option<(usize, u8)> {
    let first = *bytes.get(p)?;
    if first != b'/' && first != b'\\' {
        return None;
    }
    let mut last = first;
    p += 1;
    while let Some(&b) = bytes.get(p) {
        if b != b'/' && b != b'\\' {
            break;
        }
        last = b;
        p += 1;
    }
    Some((p, last))
}

/// Finds the end byte offset of the username segment immediately after a personal path prefix.
/// Supports Windows usernames containing spaces (e.g. `C:\Users\John Doe\subs\ep01.ass` or
/// `C:/Users/John Doe/subs/ep01.ass`) when terminated by `expected_sep` (matching the separator
/// immediately before the username) prior to any delimiter or mismatched separator.
#[inline]
fn username_segment_end(bytes: &[u8], is_windows: bool, expected_sep: u8) -> usize {
    let len = bytes.len();
    let mut basic_end = 0usize;
    while basic_end < len {
        if matches!(
            bytes[basic_end],
            b'\\'
                | b'/'
                | b':'
                | b' '
                | b'\t'
                | b'"'
                | b'\''
                | b','
                | b';'
                | b')'
                | b']'
                | b'}'
                | b'\n'
                | b'\r'
        ) {
            break;
        }
        basic_end += 1;
    }
    if !is_windows || basic_end >= len || bytes[basic_end] != b' ' {
        return basic_end;
    }
    let mut k = basic_end + 1;
    while k < len {
        let ch = bytes[k];
        if ch == expected_sep {
            if bytes[k - 1] != b' ' {
                return k;
            }
            return basic_end;
        }
        match ch {
            b'\\' if expected_sep == b'/' => {
                if bytes[k - 1] != b' ' {
                    return k;
                }
                return basic_end;
            }
            b'\\' | b'/' => return basic_end,
            b' ' if bytes[k - 1] == b' ' => return basic_end,
            b'"' if bytes[k - 1] != b' ' => return k,
            b'\t' | b'"' | b'\'' | b',' | b';' | b'(' | b')' | b'[' | b']' | b'{' | b'}' | b'='
            | b'?' | b'&' | b'\n' | b'\r' | b':' => {
                return basic_end;
            }
            _ => k += 1,
        }
    }
    basic_end
}

#[inline]
fn is_unc_segment_byte(b: u8) -> bool {
    !matches!(
        b,
        b'\\'
            | b'/'
            | b' '
            | b'\t'
            | b'\r'
            | b'\n'
            | b'"'
            | b'\''
            | b'<'
            | b'>'
            | b'|'
            | b'*'
            | b'?'
    ) && !b.is_ascii_control()
}

/// Matches regular UNC `\\host\share\Users\` / `//host/share/Users/`, extended `\\?\<drive>:\Users\`
/// / `\\?\UNC\host\share\Users\`, or JSON-escaped `\\\\...` at `bytes[start..]` and returns
/// `(after_start, user_sep)` immediately following the trailing separator before `<username>`.
#[cold]
#[inline(never)]
fn match_unc_users_prefix(bytes: &[u8], start: usize) -> Option<(usize, u8)> {
    let rem = bytes.get(start..)?;
    let b0 = *rem.first()?;
    let b1 = *rem.get(1)?;
    if (b0 != b'\\' && b0 != b'/') || (b1 != b'\\' && b1 != b'/') {
        return None;
    }
    if b0 == b'/' && start.checked_sub(1).is_some_and(|prev| bytes[prev] == b':') {
        return None;
    }
    let (mut p, _) = skip_path_sep(bytes, start)?;

    if bytes.get(p) == Some(&b'?') {
        (p, _) = skip_path_sep(bytes, p + 1)?;
        if bytes.get(p).is_some_and(u8::is_ascii_alphabetic) && bytes.get(p + 1) == Some(&b':') {
            let (u_start, _) = skip_path_sep(bytes, p + 2)?;
            if bytes
                .get(u_start..u_start + 5)?
                .eq_ignore_ascii_case(b"users")
            {
                return skip_path_sep(bytes, u_start + 5);
            }
            return None;
        }
        if bytes
            .get(p..p + 3)
            .is_some_and(|s| s.eq_ignore_ascii_case(b"unc"))
        {
            (p, _) = skip_path_sep(bytes, p + 3)?;
            let unc_host_start = p;
            while p < bytes.len() && is_unc_segment_byte(bytes[p]) {
                p += 1;
            }
            if p == unc_host_start {
                return None;
            }
            (p, _) = skip_path_sep(bytes, p)?;
        } else {
            return None;
        }
    } else {
        let host_start = p;
        while p < bytes.len() && is_unc_segment_byte(bytes[p]) {
            p += 1;
        }
        if p == host_start {
            return None;
        }
        (p, _) = skip_path_sep(bytes, p)?;
    }

    let share_start = p;
    while p < bytes.len() && is_unc_segment_byte(bytes[p]) {
        p += 1;
    }
    if p == share_start {
        return None;
    }
    (p, _) = skip_path_sep(bytes, p)?;
    if bytes.get(p..p + 5)?.eq_ignore_ascii_case(b"users") {
        return skip_path_sep(bytes, p + 5);
    }
    None
}

#[cold]
#[inline(never)]
fn redact_multi_sep_at(
    input: &str,
    bytes: &[u8],
    slash: usize,
    last_copy: usize,
    out: &mut String,
) -> Option<usize> {
    let (u_start, first_sep) = skip_path_sep(bytes, slash)?;
    let has_drive = slash >= last_copy + 2
        && bytes[slash - 1] == b':'
        && bytes[slash - 2].is_ascii_alphabetic();
    if has_drive
        && bytes
            .get(u_start..u_start + 5)
            .is_some_and(|s| s.eq_ignore_ascii_case(b"users"))
        && let Some((after_start, user_sep)) = skip_path_sep(bytes, u_start + 5)
    {
        let m_start = slash - 2;
        out.push_str(&input[last_copy..m_start]);
        out.push_str("<REDACTED_USER>");
        let end_rel = username_segment_end(&bytes[after_start..], true, user_sep);
        return Some(after_start + end_rel);
    }
    if let Some((after_start, user_sep)) = match_unc_users_prefix(bytes, slash) {
        out.push_str(&input[last_copy..slash]);
        out.push_str("<REDACTED_USER>");
        let end_rel = username_segment_end(&bytes[after_start..], true, user_sep);
        return Some(after_start + end_rel);
    }
    if bytes
        .get(u_start..u_start + 5)
        .is_some_and(|s| s.eq_ignore_ascii_case(b"users"))
        && let Some((after_start, user_sep)) = skip_path_sep(bytes, u_start + 5)
    {
        out.push_str(&input[last_copy..slash]);
        out.push_str("<REDACTED_USER>");
        let is_win = first_sep == b'\\' || user_sep == b'\\';
        let end_rel = username_segment_end(&bytes[after_start..], is_win, user_sep);
        return Some(after_start + end_rel);
    }
    if first_sep == b'/'
        && bytes.get(u_start..u_start + 4) == Some(b"home")
        && let Some((after_start, user_sep)) = skip_path_sep(bytes, u_start + 4)
        && user_sep == b'/'
    {
        out.push_str(&input[last_copy..slash]);
        out.push_str("<REDACTED_USER>");
        let end_rel = username_segment_end(&bytes[after_start..], false, b'/');
        return Some(after_start + end_rel);
    }
    None
}

/// Redacts common Windows (`<drive>:\Users\<name>\...`, `<drive>:\\Users\\<name>\\...`,
/// `<drive>:/Users/<name>/...`, `\Users\<name>\...`), UNC (`\\host\share\Users\<name>\...`,
/// `//host/share/Users/<name>/...`, `\\?\<drive>:\Users\<name>\...`,
/// `\\?\UNC\host\share\Users\<name>\...`, JSON-escaped `\\\\...`), and
/// Unix (`/home/<name>/...`, `/Users/<name>/...`) personal directory paths ASCII
/// case-insensitively on `users` when `include_personal_paths` is `false`.
#[must_use]
pub fn redact_personal_paths(input: &str) -> String {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut last_copy = 0usize;
    let mut i = 0usize;

    while let Some(slash) = find_next_slash(bytes, i) {
        let b = bytes[slash];
        let next = bytes.get(slash + 1).copied().unwrap_or(0);
        if (next | 0x20) == b'u'
            && slash + 7 <= len
            && bytes[slash + 1..slash + 6].eq_ignore_ascii_case(b"users")
        {
            let sep1 = bytes[slash + 6];
            if sep1 == b'\\' || sep1 == b'/' {
                let has_drive = slash >= last_copy + 2
                    && bytes[slash - 1] == b':'
                    && bytes[slash - 2].is_ascii_alphabetic();
                let m_start = if has_drive { slash - 2 } else { slash };
                let (after_start, user_sep) = if bytes
                    .get(slash + 7)
                    .is_some_and(|&c| c == b'/' || c == b'\\')
                {
                    skip_path_sep(bytes, slash + 6).unwrap_or((slash + 7, sep1))
                } else {
                    (slash + 7, sep1)
                };
                out.push_str(&input[last_copy..m_start]);
                out.push_str("<REDACTED_USER>");
                let is_win = has_drive || b == b'\\' || user_sep == b'\\';
                let end_rel = username_segment_end(&bytes[after_start..], is_win, user_sep);
                i = after_start + end_rel;
                last_copy = i;
            } else {
                i = slash + 1;
            }
        } else if b == b'/'
            && next == b'h'
            && slash + 6 <= len
            && &bytes[slash..slash + 6] == b"/home/"
        {
            let after_start = if bytes
                .get(slash + 6)
                .is_some_and(|&c| c == b'/' || c == b'\\')
            {
                skip_path_sep(bytes, slash + 5).map_or(slash + 6, |(p, _)| p)
            } else {
                slash + 6
            };
            out.push_str(&input[last_copy..slash]);
            out.push_str("<REDACTED_USER>");
            let end_rel = username_segment_end(&bytes[after_start..], false, b'/');
            i = after_start + end_rel;
            last_copy = i;
        } else if (next == b'/' || next == b'\\')
            && let Some(new_i) = redact_multi_sep_at(input, bytes, slash, last_copy, &mut out)
        {
            i = new_i;
            last_copy = new_i;
        } else {
            i = slash + 1;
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

static LOG_ATOMIC_TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Writes `content` atomically to `path` via a unique sibling temp file, `sync_all`, and rename.
///
/// # Errors
/// Returns I/O error if writing fails; existing `path` is never deleted prior to rename.
pub fn save_text_file(path: &Path, content: &str) -> std::io::Result<()> {
    use std::io::Write as _;

    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let base = path.file_name().and_then(|n| n.to_str()).unwrap_or("log");
    let pid = std::process::id();
    for _ in 0..32 {
        let seq = LOG_ATOMIC_TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp = parent.join(format!(".{base}.hlouis-tmp-{pid}-{seq}"));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
        {
            Ok(mut f) => {
                if let Err(e) = f.write_all(content.as_bytes()).and_then(|()| f.sync_all()) {
                    drop(f);
                    let _ = fs::remove_file(&tmp);
                    return Err(e);
                }
                drop(f);
                if let Err(e) = fs::rename(&tmp, path) {
                    let _ = fs::remove_file(&tmp);
                    return Err(e);
                }
                return Ok(());
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "failed to allocate unique temp file for log export",
    ))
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
    cache_buffer_ptr: usize,
    cache_revision: u64,
    cache_clear_epoch: u64,
    cache_last_seq: u64,
    cache_level: LogLevel,
    cache_module: String,
    cache_search: String,
    cache_valid: bool,
    cached_rows: Vec<(LogLevel, String)>,
    cached_seqs: Vec<u64>,
    scratch_records: Vec<(u64, InnerLogRecord)>,
    cached_galleys: Vec<Option<Arc<Galley>>>,
    cache_font_id: Option<FontId>,
    cache_wrap_width_bits: u32,
    cache_ppp_bits: u32,
    cache_colors: [Color32; 4],
    cached_extra_heights: Vec<(usize, f32)>,
    cached_extra_prefix: Vec<f32>,
    total_extra_height: f32,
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
            cache_buffer_ptr: 0,
            cache_revision: 0,
            cache_clear_epoch: 0,
            cache_last_seq: 0,
            cache_level: LogLevel::Info,
            cache_module: String::new(),
            cache_search: String::new(),
            cache_valid: false,
            cached_rows: Vec::new(),
            cached_seqs: Vec::new(),
            scratch_records: Vec::new(),
            cached_galleys: Vec::new(),
            cache_font_id: None,
            cache_wrap_width_bits: 0,
            cache_ppp_bits: 0,
            cache_colors: [Color32::TRANSPARENT; 4],
            cached_extra_heights: Vec::new(),
            cached_extra_prefix: Vec::new(),
            total_extra_height: 0.0,
        }
    }
}

impl LogWindowState {
    fn sync_cache(&mut self, buffer: &RingLogBuffer) {
        let buf_ptr = buffer.identity_ptr();
        let rev = buffer.revision();
        let can_incremental = self.cache_valid
            && self.cache_buffer_ptr == buf_ptr
            && self.cache_level == self.min_level
            && self.cache_module == self.module_filter
            && self.cache_search == self.search;
        if can_incremental && self.cache_revision == rev {
            return;
        }
        let synced_rev = buffer.sync_rows_into(
            self.min_level,
            &self.module_filter,
            &self.search,
            can_incremental,
            &mut self.cache_clear_epoch,
            &mut self.cache_last_seq,
            &mut self.scratch_records,
            &mut self.cached_rows,
            &mut self.cached_seqs,
            &mut self.cached_galleys,
            &mut self.cached_extra_heights,
            &mut self.cached_extra_prefix,
            &mut self.total_extra_height,
        );
        self.cache_buffer_ptr = buf_ptr;
        self.cache_revision = synced_rev;
        self.cache_level = self.min_level;
        self.cache_module.clone_from(&self.module_filter);
        self.cache_search.clone_from(&self.search);
        self.cache_valid = true;
    }

    fn sync_galley_cache(
        &mut self,
        font_id: &FontId,
        wrap_width_bits: u32,
        ppp_bits: u32,
        colors: [Color32; 4],
    ) {
        if self.cache_font_id.as_ref() != Some(font_id)
            || self.cache_wrap_width_bits != wrap_width_bits
            || self.cache_ppp_bits != ppp_bits
            || self.cache_colors != colors
        {
            self.cached_galleys.fill(None);
            self.cached_extra_heights.clear();
            self.cached_extra_prefix.clear();
            self.total_extra_height = 0.0;
            self.cache_font_id = Some(font_id.clone());
            self.cache_wrap_width_bits = wrap_width_bits;
            self.cache_ppp_bits = ppp_bits;
            self.cache_colors = colors;
        }
    }

    #[inline]
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    fn floor_f32_to_usize(v: f32, max_val: usize) -> usize {
        if v.is_finite() && v > 0.0 {
            (v.floor() as usize).min(max_val)
        } else {
            0
        }
    }

    fn row_start_at_y(&self, target_y: f32, row_height: f32, total_rows: usize) -> (usize, f32) {
        if total_rows == 0 || row_height <= 0.0 {
            return (0, 0.0);
        }
        if self.cached_extra_heights.is_empty() {
            let r = Self::floor_f32_to_usize(target_y / row_height, total_rows);
            return (r, r as f32 * row_height);
        }
        let len = self.cached_extra_heights.len();
        let mut lo = 0usize;
        let mut hi = len;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let row_idx = self.cached_extra_heights[mid].0;
            let prefix_after = self.cached_extra_prefix[mid];
            let end_y = (row_idx + 1) as f32 * row_height + prefix_after;
            if end_y <= target_y {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        let prefix_before = if lo > 0 {
            self.cached_extra_prefix[lo - 1]
        } else {
            0.0
        };
        if lo < len {
            let row_idx = self.cached_extra_heights[lo].0;
            let row_start_y = row_idx as f32 * row_height + prefix_before;
            if target_y >= row_start_y {
                return (row_idx.min(total_rows), row_start_y);
            }
        }
        let base_row = if lo > 0 {
            self.cached_extra_heights[lo - 1].0 + 1
        } else {
            0
        };
        let base_y = base_row as f32 * row_height + prefix_before;
        let offset = Self::floor_f32_to_usize((target_y - base_y) / row_height, total_rows);
        let r = (base_row + offset).min(total_rows);
        (r, r as f32 * row_height + prefix_before)
    }

    fn set_row_extra_height(&mut self, row_idx: usize, extra: f32) -> bool {
        if extra <= 0.5 && self.cached_extra_heights.is_empty() {
            return false;
        }
        let mut rebuild_from = None;
        if extra <= 0.5 {
            if let Ok(pos) = self
                .cached_extra_heights
                .binary_search_by_key(&row_idx, |&(r, _)| r)
            {
                self.cached_extra_heights.remove(pos);
                self.cached_extra_prefix.remove(pos);
                rebuild_from = Some(pos);
            }
        } else if self
            .cached_extra_heights
            .last()
            .is_some_and(|&(last_r, _)| last_r < row_idx)
        {
            let new_prefix = self.total_extra_height + extra;
            self.cached_extra_heights.push((row_idx, extra));
            self.cached_extra_prefix.push(new_prefix);
            self.total_extra_height = new_prefix;
            return true;
        } else {
            match self
                .cached_extra_heights
                .binary_search_by_key(&row_idx, |&(r, _)| r)
            {
                Ok(pos) => {
                    if (self.cached_extra_heights[pos].1 - extra).abs() > 0.5 {
                        self.cached_extra_heights[pos].1 = extra;
                        rebuild_from = Some(pos);
                    }
                }
                Err(pos) => {
                    self.cached_extra_heights.insert(pos, (row_idx, extra));
                    self.cached_extra_prefix.insert(pos, 0.0);
                    rebuild_from = Some(pos);
                }
            }
        }
        if let Some(start) = rebuild_from {
            let mut acc = if start > 0 {
                self.cached_extra_prefix[start - 1]
            } else {
                0.0
            };
            for i in start..self.cached_extra_heights.len() {
                acc += self.cached_extra_heights[i].1;
                self.cached_extra_prefix[i] = acc;
            }
            self.total_extra_height = self.cached_extra_prefix.last().copied().unwrap_or(0.0);
            true
        } else {
            false
        }
    }
}

/// Action emitted by [`show_log_window`] when the user triggers an external operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LogWindowAction {
    /// User clicked "Export Problem Report..."; payload holds the generated report bundle text.
    ExportProblemReport(String),
}

/// Renders the egui Event Log window with search, level/module filters, Clear, Auto-scroll, Copy,
/// and Problem Report export.
fn paint_log_controls(
    ui: &mut Ui,
    state: &mut LogWindowState,
    buffer: &RingLogBuffer,
    settings: &AppSettings,
    app_version: &str,
    catalog: &Catalog,
) -> Option<LogWindowAction> {
    let mut action = None;
    ui.horizontal(|ui| {
        ui.label(catalog.get("log-level").unwrap_or("Level:"));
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
    });

    ui.horizontal(|ui| {
        let mod_lbl = ui.label(catalog.get("log-module").unwrap_or("Module:"));
        ui.add(egui::TextEdit::singleline(&mut state.module_filter).desired_width(110.0))
            .labelled_by(mod_lbl.id);
        ui.separator();
        let search_lbl = ui.label(catalog.get("log-search").unwrap_or("Search:"));
        let search_w = (ui.available_width() - 4.0).max(180.0);
        ui.add(egui::TextEdit::singleline(&mut state.search).desired_width(search_w))
            .labelled_by(search_lbl.id);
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
            let bundle = build_problem_report_bundle(
                app_version,
                settings,
                buffer,
                state.include_personal_paths,
            );
            state.last_bundle = Some(bundle.clone());
            action = Some(LogWindowAction::ExportProblemReport(bundle));
        }
        ui.checkbox(
            &mut state.auto_scroll,
            catalog.get("log-auto-scroll").unwrap_or("Auto-scroll"),
        );
        ui.checkbox(
            &mut state.include_personal_paths,
            catalog
                .get("log-include-paths")
                .unwrap_or("Include personal file paths in report"),
        );
    });
    action
}

#[allow(clippy::too_many_arguments)]
pub fn show_log_window(
    ui: &mut Ui,
    state: &mut LogWindowState,
    buffer: &RingLogBuffer,
    settings: &AppSettings,
    app_version: &str,
    catalog: &Catalog,
) -> Option<LogWindowAction> {
    let action = paint_log_controls(ui, state, buffer, settings, app_version, catalog);

    state.sync_cache(buffer);

    ui.separator();
    let item_spacing_y = ui.spacing().item_spacing.y;
    let row_height = ui.text_style_height(&egui::TextStyle::Monospace) + item_spacing_y;
    let total_rows = state.cached_rows.len();
    let colors = [
        ui.visuals().text_color(),
        ui.visuals().warn_fg_color,
        ui.visuals().error_fg_color,
        ui.visuals().weak_text_color(),
    ];
    let font_id = egui::TextStyle::Monospace.resolve(ui.style());
    let ppp_bits = ui.ctx().pixels_per_point().to_bits();

    ScrollArea::vertical()
        .max_height(260.0)
        .stick_to_bottom(state.auto_scroll)
        .show_viewport(ui, |ui, viewport| {
            let wrap_width = ui.available_width().max(1.0);
            state.sync_galley_cache(&font_id, wrap_width.to_bits(), ppp_bits, colors);
            let total_height = (total_rows as f32 * row_height + state.total_extra_height).max(0.0);
            let (content_rect, _) =
                ui.allocate_exact_size(egui::vec2(wrap_width, total_height), egui::Sense::hover());

            let (start_row, mut y) = state.row_start_at_y(viewport.min.y, row_height, total_rows);
            let mut height_changed = false;
            for row_idx in start_row..total_rows {
                if y > viewport.max.y {
                    break;
                }
                let (level, ref line) = state.cached_rows[row_idx];
                let color = match level {
                    LogLevel::Error => colors[2],
                    LogLevel::Warn => colors[1],
                    LogLevel::Trace | LogLevel::Debug => colors[3],
                    LogLevel::Info => colors[0],
                };
                let galley = Arc::clone(state.cached_galleys[row_idx].get_or_insert_with(|| {
                    ui.painter()
                        .layout(line.clone(), font_id.clone(), color, wrap_width)
                }));
                let row_step = (galley.size().y + item_spacing_y).max(row_height);
                if state.set_row_extra_height(row_idx, (row_step - row_height).max(0.0)) {
                    height_changed = true;
                }
                ui.painter().galley(
                    egui::pos2(content_rect.min.x, content_rect.min.y + y),
                    galley,
                    color,
                );
                y += row_step;
            }
            if height_changed {
                ui.ctx().request_repaint();
            }
        });
    action
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable as _;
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
    fn redact_handles_json_escaped_windows_paths_unicode_and_brackets() {
        let json = r#"{"recent":["C:\\Users\\Alice\\subs\\ep01.ass","D:\\users\\John Doe\\Documents\\ep02.ass"],"unix":"(/home/nguyễn) [/Users/日本語]\t"}"#;
        let out = redact_personal_paths(json);
        assert!(!out.contains("Alice"), "leaked Alice: {out}");
        assert!(!out.contains("John"), "leaked John: {out}");
        assert!(!out.contains("Doe"), "leaked Doe: {out}");
        assert!(!out.contains("nguyễn"), "leaked nguyễn: {out}");
        assert!(!out.contains("日本語"), "leaked 日本語: {out}");
        assert!(out.contains(r"<REDACTED_USER>\\subs\\ep01.ass"), "{out}");
        assert!(
            out.contains(r"<REDACTED_USER>\\Documents\\ep02.ass"),
            "{out}"
        );
        assert!(out.contains("(<REDACTED_USER>) [<REDACTED_USER>]"), "{out}");

        // Problem report bundle with Windows path inside settings JSON.
        let mut settings = AppSettings::default();
        settings.paths.autosave_dir = r"C:\Users\SecretPerson\AppData\Local\autosave".to_owned();
        let buf = RingLogBuffer::new(4);
        let bundle = build_problem_report_bundle("0.1.0", &settings, &buf, false);
        assert!(
            !bundle.contains("SecretPerson"),
            "settings JSON leaked personal username in bundle:\n{bundle}"
        );
        assert!(bundle.contains("<REDACTED_USER>"));
    }

    #[test]
    fn swar_contains_ascii_ci_matches_scalar_across_alignments() {
        for pad in 0..=17 {
            let hay = format!("{}AbCdEfGh{}", "x".repeat(pad), "y".repeat(17 - pad));
            for needle in ["", "a", "abcdefgh", "efgh", "xy", "z", "abcdefghy"] {
                let expected = hay.to_ascii_lowercase().contains(needle);
                assert_eq!(
                    contains_ascii_ci(&hay, needle),
                    expected,
                    "pad={pad} hay={hay:?} needle={needle:?}"
                );
            }
        }
    }

    #[test]
    fn log_window_cache_invalidates_on_buffer_swap_filter_font_width_dpi_and_theme() {
        let buf_a = RingLogBuffer::new(4);
        buf_a.push(LogRecord {
            timestamp_ms: 1_000,
            level: LogLevel::Info,
            target: "alpha".to_owned(),
            message: "from A".to_owned(),
        });
        let buf_b = RingLogBuffer::new(4);
        buf_b.push(LogRecord {
            timestamp_ms: 2_000,
            level: LogLevel::Info,
            target: "beta".to_owned(),
            message: "from B".to_owned(),
        });
        assert_eq!(buf_a.revision(), buf_b.revision());

        let mut state = LogWindowState::default();
        state.sync_cache(&buf_a);
        assert_eq!(state.cached_rows.len(), 1);
        assert!(state.cached_rows[0].1.contains("from A"));

        // Swapping to a different RingLogBuffer with the same revision must invalidate.
        state.sync_cache(&buf_b);
        assert_eq!(state.cached_rows.len(), 1);
        assert!(state.cached_rows[0].1.contains("from B"));

        // Render once to populate cached_galleys[0], then drop harness to inspect/mutate state.
        let settings = AppSettings::default();
        let cat = Catalog::for_locale(Locale::En);
        let render_once = |st: &mut LogWindowState| {
            let mut harness = Harness::builder()
                .with_accessibility_check(false)
                .build_ui(|ui| {
                    show_log_window(ui, st, &buf_b, &settings, "0.1.0", &cat);
                });
            harness.run();
        };

        render_once(&mut state);
        assert!(state.cached_galleys[0].is_some());

        // Font change invalidates galleys.
        let orig_font = state.cache_font_id.clone().expect("font");
        let alt_font = FontId::monospace(orig_font.size + 4.0);
        state.sync_galley_cache(
            &alt_font,
            state.cache_wrap_width_bits,
            state.cache_ppp_bits,
            state.cache_colors,
        );
        assert!(state.cached_galleys[0].is_none());

        // Width change invalidates galleys.
        render_once(&mut state);
        assert!(state.cached_galleys[0].is_some());
        let cur_font = state.cache_font_id.clone().expect("font");
        state.sync_galley_cache(
            &cur_font,
            999.0f32.to_bits(),
            state.cache_ppp_bits,
            state.cache_colors,
        );
        assert!(state.cached_galleys[0].is_none());

        // DPI change invalidates galleys.
        render_once(&mut state);
        assert!(state.cached_galleys[0].is_some());
        let cur_font = state.cache_font_id.clone().expect("font");
        state.sync_galley_cache(
            &cur_font,
            state.cache_wrap_width_bits,
            2.0f32.to_bits(),
            state.cache_colors,
        );
        assert!(state.cached_galleys[0].is_none());

        // Theme color change invalidates galleys.
        render_once(&mut state);
        assert!(state.cached_galleys[0].is_some());
        let cur_font = state.cache_font_id.clone().expect("font");
        state.sync_galley_cache(
            &cur_font,
            state.cache_wrap_width_bits,
            state.cache_ppp_bits,
            [Color32::RED; 4],
        );
        assert!(state.cached_galleys[0].is_none());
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

    #[test]
    fn contains_ascii_ci_rejects_swar_intra_word_borrows_across_alignments() {
        for pad in 0..=16usize {
            let pfx = "z".repeat(pad);
            assert!(!contains_ascii_ci(&format!("{pfx}nothing !"), "nt"));
            assert!(!contains_ascii_ci(&format!("{pfx}default  "), "df"));
            assert!(!contains_ascii_ci(&format!("{pfx}103000000"), "13"));
            // True positives adjacent to borrow-prone pairs still match at every alignment.
            assert!(contains_ascii_ci(&format!("{pfx}nothing !NT"), "nt"));
            assert!(contains_ascii_ci(&format!("{pfx}default  Df"), "df"));
            assert!(contains_ascii_ci(&format!("{pfx}103000013"), "13"));
        }
    }

    #[test]
    fn log_window_multiline_layout_tracks_wrapped_heights_and_localizes_vi() {
        use egui_kittest::kittest::Queryable;
        let buf = RingLogBuffer::new(8);
        buf.push(LogRecord {
            timestamp_ms: 1_000,
            level: LogLevel::Warn,
            target: "mkv".to_owned(),
            message: "Long wrapped diagnostic message repeated multiple times to force line wrapping inside the event log viewport cleanly ".repeat(3),
        });
        buf.push(LogRecord {
            timestamp_ms: 2_000,
            level: LogLevel::Info,
            target: "sub".to_owned(),
            message: "Second row after wrapped row".to_owned(),
        });

        let state = LogWindowState::default();
        let settings = AppSettings::default();
        let cat_vi = Catalog::for_locale(Locale::Vi);
        let state_cell = std::rc::Rc::new(std::cell::RefCell::new(state));
        let st_ui = std::rc::Rc::clone(&state_cell);
        let mut harness = Harness::builder()
            .with_size(egui::Vec2::new(420.0, 360.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                ui.ctx()
                    .set_missing_glyph_policy(egui::MissingGlyphPolicy::Tofu);
                let mut st = st_ui.borrow_mut();
                show_log_window(ui, &mut st, &buf, &settings, "0.1.0", &cat_vi);
            });
        harness.run_steps(2);
        let st = state_cell.borrow();
        assert!(
            st.total_extra_height > 0.0 && !st.cached_extra_heights.is_empty(),
            "wrapped multiline row must record positive extra height"
        );
        assert!(harness.query_by_label("Mức:").is_some());
        assert!(harness.query_by_label("Tự cuộn").is_some());
    }

    #[test]
    fn redact_personal_paths_stops_at_colon_and_redacts_both_users() {
        let raw = format!("{}:{}", r"C:\Users\Alice", r"E:\Users\Bob\sub.ass");
        let redacted = redact_personal_paths(&raw);
        assert!(!redacted.contains("Alice"), "leaked Alice: {redacted}");
        assert!(!redacted.contains("Bob"), "leaked Bob: {redacted}");
        assert_eq!(redacted, r"<REDACTED_USER>:<REDACTED_USER>\sub.ass");
    }

    #[test]
    fn tracing_layer_borrows_static_target_and_fill_rows_reuses_string_buffers() {
        use tracing_subscriber::layer::SubscriberExt as _;

        let buf = RingLogBuffer::new(4);
        let subscriber = tracing_subscriber::registry().with(TracingRingLayer::new(buf.clone()));
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(target: "static_mod", "first message");
        });
        {
            let guard = buf.shared.inner.lock().expect("lock");
            assert_eq!(guard.entries.len(), 1);
            assert!(matches!(
                guard.entries[0].target,
                Cow::Borrowed("static_mod")
            ));
        }

        let mut scratch = Vec::new();
        let mut out = Vec::new();
        let rev1 =
            buf.fill_formatted_rows_with_scratch(LogLevel::Trace, "", "", &mut scratch, &mut out);
        assert_eq!(rev1, 1);
        assert_eq!(out.len(), 1);
        out[0].1.reserve(256);
        let cap_before = out[0].1.capacity();
        let ptr_before = out[0].1.as_ptr();

        buf.push(LogRecord {
            timestamp_ms: 2_000,
            level: LogLevel::Warn,
            target: "other".to_owned(),
            message: "second".to_owned(),
        });
        let rev2 =
            buf.fill_formatted_rows_with_scratch(LogLevel::Trace, "", "", &mut scratch, &mut out);
        assert_eq!(rev2, 2);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].1.capacity(), cap_before);
        assert_eq!(out[0].1.as_ptr(), ptr_before);
    }

    #[test]
    fn incremental_sync_cache_retains_existing_galleys_on_append_and_eviction() {
        let buf = RingLogBuffer::new(3);
        for i in 1..=2u64 {
            buf.push(LogRecord {
                timestamp_ms: i * 100,
                level: LogLevel::Info,
                target: "app".to_owned(),
                message: format!("row-{i}"),
            });
        }

        let state = std::rc::Rc::new(std::cell::RefCell::new(LogWindowState::default()));
        let settings = AppSettings::default();
        let cat = Catalog::for_locale(Locale::En);
        let run_frame = |st: &std::rc::Rc<std::cell::RefCell<LogWindowState>>| {
            let st_ui = std::rc::Rc::clone(st);
            let buf_ui = buf.clone();
            let settings_ui = settings.clone();
            let cat_ui = cat.clone();
            let mut harness =
                Harness::builder()
                    .with_accessibility_check(false)
                    .build_ui(move |ui| {
                        let mut s = st_ui.borrow_mut();
                        show_log_window(ui, &mut s, &buf_ui, &settings_ui, "0.1.0", &cat_ui);
                    });
            harness.run();
        };

        run_frame(&state);
        let g0_before = Arc::clone(state.borrow().cached_galleys[0].as_ref().expect("g0"));
        let g1_before = Arc::clone(state.borrow().cached_galleys[1].as_ref().expect("g1"));

        // Push 1 new log line without eviction -> existing galleys MUST remain identical Arcs.
        buf.push(LogRecord {
            timestamp_ms: 300,
            level: LogLevel::Info,
            target: "app".to_owned(),
            message: "row-3".to_owned(),
        });
        run_frame(&state);
        {
            let st = state.borrow();
            assert_eq!(st.cached_rows.len(), 3);
            assert!(Arc::ptr_eq(
                st.cached_galleys[0].as_ref().expect("g0 after"),
                &g0_before
            ));
            assert!(Arc::ptr_eq(
                st.cached_galleys[1].as_ref().expect("g1 after"),
                &g1_before
            ));
            assert!(st.cached_galleys[2].is_some());
        }

        // Push 4th line (ring capacity=3 evicts row-1) -> row-2's galley moves to slot 0 cleanly.
        buf.push(LogRecord {
            timestamp_ms: 400,
            level: LogLevel::Info,
            target: "app".to_owned(),
            message: "row-4".to_owned(),
        });
        run_frame(&state);
        {
            let st = state.borrow();
            assert_eq!(st.cached_rows.len(), 3);
            assert!(st.cached_rows[0].1.contains("row-2"));
            assert!(st.cached_rows[2].1.contains("row-4"));
            assert!(Arc::ptr_eq(
                st.cached_galleys[0].as_ref().expect("g_row2 shifted"),
                &g1_before
            ));
        }

        // Clear buffer -> invalidates cleanly via clear_epoch.
        buf.clear();
        buf.push(LogRecord {
            timestamp_ms: 500,
            level: LogLevel::Info,
            target: "app".to_owned(),
            message: "after-clear".to_owned(),
        });
        run_frame(&state);
        {
            let st = state.borrow();
            assert_eq!(st.cached_rows.len(), 1);
            assert!(st.cached_rows[0].1.contains("after-clear"));
        }
    }

    #[test]
    fn redact_personal_paths_does_not_swallow_text_before_slash_or_delimiters() {
        let win_users = ["C:", "Users", ""].join("\\");
        let exact = format!("Opened {win_users}Alice in sub/ep01.ass");
        assert_eq!(
            redact_personal_paths(&exact),
            "Opened <REDACTED_USER> in sub/ep01.ass"
        );

        let delim_cases = [
            ("Alice (test)\\a", "<REDACTED_USER> (test)\\a"),
            ("Alice [tag]\\a", "<REDACTED_USER> [tag]\\a"),
            ("Alice {ok}\\a", "<REDACTED_USER> {ok}\\a"),
            ("Alice a=1\\a", "<REDACTED_USER> a=1\\a"),
            ("Alice why?\\a", "<REDACTED_USER> why?\\a"),
            ("Alice a&b\\a", "<REDACTED_USER> a&b\\a"),
            ("Alice  two\\a", "<REDACTED_USER>  two\\a"),
        ];
        for (tail, expected) in delim_cases {
            let input = format!("{win_users}{tail}");
            assert_eq!(redact_personal_paths(&input), expected, "input={input}");
        }
    }

    #[test]
    fn export_problem_report_button_emits_log_window_action() {
        let buf = RingLogBuffer::new(8);
        buf.push(LogRecord {
            timestamp_ms: 42,
            level: LogLevel::Warn,
            target: "autosave".to_owned(),
            message: "Transient sharing lock".to_owned(),
        });
        let settings = AppSettings::default();
        let cat = Catalog::for_locale(Locale::En);
        let state = std::rc::Rc::new(std::cell::RefCell::new(LogWindowState::default()));
        let emitted = std::rc::Rc::new(std::cell::RefCell::new(None));

        let st_ui = std::rc::Rc::clone(&state);
        let em_ui = std::rc::Rc::clone(&emitted);
        let mut harness = Harness::builder()
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let mut s = st_ui.borrow_mut();
                if let Some(act) = show_log_window(ui, &mut s, &buf, &settings, "0.9.9", &cat) {
                    *em_ui.borrow_mut() = Some(act);
                }
            });
        harness.run();
        harness.get_by_label("Export Problem Report...").click();
        harness.run();

        let action = emitted.borrow_mut().take();
        assert!(matches!(
            action,
            Some(LogWindowAction::ExportProblemReport(ref body))
                if body.contains("0.9.9") && body.contains("Transient sharing lock")
        ));
    }

    #[test]
    fn h15_12_redacts_case_insensitive_unix_windows_and_unc_personal_paths() {
        assert_eq!(
            redact_personal_paths("Loaded /users/Alice/subs/ep01.ass"),
            "Loaded <REDACTED_USER>/subs/ep01.ass"
        );
        assert_eq!(
            redact_personal_paths(r"Loaded \users\Alice\subs\ep01.ass"),
            r"Loaded <REDACTED_USER>\subs\ep01.ass"
        );
        assert_eq!(
            redact_personal_paths(r"Opened \\nas01\share\Users\Bob Doe\ep01.ass and done"),
            r"Opened <REDACTED_USER>\ep01.ass and done"
        );
        assert_eq!(
            redact_personal_paths("Opened //nas01/share/users/Bob/ep01.ass"),
            "Opened <REDACTED_USER>/ep01.ass"
        );
        assert_eq!(
            redact_personal_paths(r"Json \\\\filesrv\\team\\USERS\\Jane Doe\\ep01.ass"),
            r"Json <REDACTED_USER>\\ep01.ass"
        );
        assert_eq!(
            redact_personal_paths(r"Keep C:\work\subtitles\ep01.ass untouched"),
            r"Keep C:\work\subtitles\ep01.ass untouched"
        );
    }

    #[test]
    fn opus_16_and_55_ring_set_capacity_and_mixed_slash_spaced_usernames() {
        // Opus #16: set_capacity preserves the most recent chronological entries without wiping.
        let buf = RingLogBuffer::new(4);
        for ts in 1..=6u64 {
            buf.push(LogRecord {
                timestamp_ms: ts,
                level: LogLevel::Info,
                target: "app".to_owned(),
                message: format!("m{ts}"),
            });
        }
        buf.set_capacity(2);
        assert_eq!(buf.capacity(), 2);
        assert_eq!(buf.len(), 2);
        let msgs: Vec<String> = buf
            .snapshot_filtered(LogLevel::Trace, "", "")
            .into_iter()
            .map(|r| r.message)
            .collect();
        assert_eq!(msgs, vec!["m5", "m6"]);

        buf.set_capacity(8);
        buf.push(LogRecord {
            timestamp_ms: 7,
            level: LogLevel::Info,
            target: "app".to_owned(),
            message: "m7".to_owned(),
        });
        assert_eq!(buf.len(), 3);
        let msgs_after: Vec<String> = buf
            .snapshot_filtered(LogLevel::Trace, "", "")
            .into_iter()
            .map(|r| r.message)
            .collect();
        assert_eq!(msgs_after, vec!["m5", "m6", "m7"]);

        // Opus #55: forward-slash and mixed-slash Windows user paths with spaces are redacted fully.
        assert_eq!(
            redact_personal_paths("C:/Users/John Doe/Documents/ep01.ass"),
            "<REDACTED_USER>/Documents/ep01.ass"
        );
        assert_eq!(
            redact_personal_paths("C:/Users\\Alice\\ep01.ass"),
            "<REDACTED_USER>\\ep01.ass"
        );
        assert_eq!(
            redact_personal_paths("//nas/share/Users/John Doe/ep01.ass"),
            "<REDACTED_USER>/ep01.ass"
        );
    }

    #[test]
    fn event_log_search_input_receives_generous_width_alongside_module_filter() {
        use egui_kittest::kittest::Queryable as _;

        let cat = Catalog::for_locale(Locale::En);
        let buf = RingLogBuffer::new(32);
        let settings = AppSettings::default();
        let mut state = LogWindowState::default();
        let mut h = egui_kittest::Harness::builder()
            .with_size(egui::vec2(640.0, 360.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let _ = show_log_window(ui, &mut state, &buf, &settings, "0.1.0", &cat);
            });
        h.run();
        let search_box = h.get_by_role_and_label(egui::accesskit::Role::TextInput, "Search:");
        assert!(
            search_box.rect().width() >= 145.0,
            "Event Log Search input must not be squeezed: rect={:?}",
            search_box.rect()
        );
    }
}
