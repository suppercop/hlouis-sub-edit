//! Aegisub 3.5.1 Fonts Collector backend: checks font availability and per-character glyph
//! coverage (reporting missing fonts and missing glyphs with [`CollectorLogSeverity::Error`]),
//! and collects font files to a folder, script folder, standard uncompressed ZIP archive, or
//! in-memory byte buffers ready for `[Fonts]` attachment.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{BufWriter, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use ass_core::ScriptFile;
use i18n_catalog::{Catalog, Locale};
use tempfile::{NamedTempFile, TempPath};
use thiserror::Error;

use crate::{
    FontCheckReport, FontCheckWarning, FontProvider, FontSpec, MockFontProvider, check_fonts,
};

static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Action to execute in the Fonts Collector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CollectorAction {
    /// Only check font availability and glyph coverage without copying or attaching files.
    CheckOnly,
    /// Copy all required font files into the specified destination folder.
    CopyToFolder,
    /// Symlink (with atomic copy fallback on restricted permissions) all required font files
    /// into the specified destination folder.
    SymlinkToFolder,
    /// Copy all required font files into the saved subtitle script's parent directory.
    CopyToScriptFolder,
    /// Package required font files into a standard uncompressed (STORE) ZIP archive if any were found.
    CopyToZip,
    /// Read all required font files into memory (`(filename, bytes)`) for `[Fonts]` attachment.
    AttachToSubtitles,
}

/// Severity level for entries in [`CollectorResult::log`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CollectorLogSeverity {
    Info,
    Warning,
    Error,
}

/// Single diagnostic or progress log entry emitted by [`run_fonts_collector`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollectorLogEntry {
    pub severity: CollectorLogSeverity,
    pub message: String,
}

/// Filesystem operation attempted before a collector I/O error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CollectorIoOperation {
    Read,
    Write,
    /// Streaming a copy can fail on either the source read or the destination write.
    Copy,
}

impl CollectorIoOperation {
    fn message_key(self) -> &'static str {
        match self {
            Self::Read => "dlg-fonts-io-read",
            Self::Write => "dlg-fonts-io-write",
            Self::Copy => "dlg-fonts-io-copy",
        }
    }

    fn permission_key(self) -> &'static str {
        match self {
            Self::Read => "dlg-fonts-io-permission-read",
            Self::Write => "dlg-fonts-io-permission-write",
            Self::Copy => "dlg-fonts-io-permission-access",
        }
    }
}
/// Typed errors returned by [`run_fonts_collector`].
#[derive(Debug, Error)]
pub enum FontsCollectorError {
    #[error(
        "cannot copy fonts to the subtitle script folder because the script has not been saved yet"
    )]
    ScriptNotSaved,
    #[error("a destination path is required for this fonts collector action")]
    MissingDestination,
    #[error("font file path has no valid file name: {path}")]
    InvalidFontPath { path: PathBuf },
    #[error("font entry `{entry}` exceeds the standard 4 GiB ZIP archive limit")]
    ZipLimitExceeded { entry: String },
    #[error("I/O error on {path}: {source}")]
    Io {
        operation: CollectorIoOperation,
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("fonts collection was cancelled")]
    Cancelled,
}

impl FontsCollectorError {
    fn format_io_error_message(
        &self,
        operation: CollectorIoOperation,
        path: &Path,
        source: &std::io::Error,
        catalog: &Catalog,
    ) -> String {
        use std::io::ErrorKind;

        let reason_key = match source.kind() {
            ErrorKind::PermissionDenied => operation.permission_key(),
            ErrorKind::NotFound => "dlg-fonts-io-not-found",
            ErrorKind::AlreadyExists => "dlg-fonts-io-already-exists",
            ErrorKind::StorageFull => "dlg-fonts-io-storage-full",
            ErrorKind::ReadOnlyFilesystem => "dlg-fonts-io-read-only",
            _ => "dlg-fonts-io-other",
        };
        let Some(reason) = catalog.get(reason_key) else {
            return self.to_string();
        };
        let path_lossy = path.to_string_lossy();
        let detail = source.to_string();
        let mut message = String::new();
        if catalog.format_into(
            operation.message_key(),
            &[
                ("path", path_lossy.as_ref()),
                ("reason", reason),
                ("detail", &detail),
            ],
            &mut message,
        ) {
            message
        } else {
            self.to_string()
        }
    }

    /// Formats a collector error for display, keeping the original path and OS detail.
    #[must_use]
    pub fn localized_message(&self, vi: bool) -> String {
        let catalog = collector_catalog(vi);
        match self {
            Self::ScriptNotSaved => {
                if !vi {
                    return self.to_string();
                }
                catalog
                    .get("err-fonts-script-unsaved")
                    .unwrap_or("Vui lòng lưu tệp phụ đề trước khi thu thập vào thư mục phụ đề.")
                    .to_owned()
            }
            Self::MissingDestination => {
                if !vi {
                    return self.to_string();
                }
                catalog
                    .get("err-fonts-missing-dest")
                    .unwrap_or("Vui lòng chọn thư mục hoặc tệp đích.")
                    .to_owned()
            }
            Self::InvalidFontPath { path } => {
                let path_s = path.display().to_string();
                let mut msg = String::new();
                if catalog.format_into(
                    "dlg-fonts-err-invalid-path",
                    &[("path", path_s.as_str())],
                    &mut msg,
                ) {
                    msg
                } else {
                    self.to_string()
                }
            }
            Self::ZipLimitExceeded { entry } => {
                let mut msg = String::new();
                if catalog.format_into(
                    "dlg-fonts-err-zip-limit",
                    &[("entry", entry.as_str())],
                    &mut msg,
                ) {
                    msg
                } else {
                    self.to_string()
                }
            }
            Self::Cancelled => {
                if !vi {
                    return self.to_string();
                }
                catalog
                    .get("status-fonts-collector-cancelled")
                    .or_else(|| catalog.get("err-fonts-cancelled"))
                    .unwrap_or("Đã hủy Thu thập phông chữ.")
                    .to_owned()
            }
            Self::Io {
                operation,
                path,
                source,
            } => self.format_io_error_message(*operation, path, source, catalog),
        }
    }
}
#[inline]
fn is_cancelled(cancel: Option<&AtomicBool>) -> bool {
    cancel.is_some_and(|c| c.load(Ordering::Relaxed))
}

/// Result of running [`run_fonts_collector`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollectorResult {
    pub report: FontCheckReport,
    pub log: Vec<CollectorLogEntry>,
    pub collected_files: Vec<PathBuf>,
    pub attached_fonts: Vec<(String, Vec<u8>)>,
    /// The archive written by a ZIP collection, or `None` if no archive was written.
    pub zip_path: Option<PathBuf>,
}

/// Extends [`FontProvider`] with on-disk font file resolution for collecting, zipping, or
/// attaching fonts.
pub trait FontFileProvider: FontProvider {
    /// Returns the font file path(s) backing `spec` on disk (empty if unavailable).
    fn font_files(&self, spec: &FontSpec) -> Vec<PathBuf>;
}

/// Adapter that wraps any [`FontProvider`] as a [`FontFileProvider`] returning no backing files
/// (useful for [`CollectorAction::CheckOnly`] callers).
pub struct CheckOnlyFontFileProvider<'a, P: FontProvider + ?Sized>(pub &'a P);

impl<P: FontProvider + ?Sized> FontProvider for CheckOnlyFontFileProvider<'_, P> {
    fn has_font(&self, spec: &FontSpec) -> bool {
        self.0.has_font(spec)
    }

    fn missing_glyphs(&self, spec: &FontSpec, glyphs: &BTreeSet<char>) -> Vec<char> {
        self.0.missing_glyphs(spec, glyphs)
    }
}

impl<P: FontProvider + ?Sized> FontFileProvider for CheckOnlyFontFileProvider<'_, P> {
    fn font_files(&self, _spec: &FontSpec) -> Vec<PathBuf> {
        Vec::new()
    }
}

/// In-memory mock [`FontFileProvider`] for tests and benchmarks.
#[derive(Debug, Default, Clone)]
pub struct MockFontFileProvider {
    inner: MockFontProvider,
    files: HashMap<FontSpec, Vec<PathBuf>>,
}

impl MockFontFileProvider {
    /// Registers an installed font covering all glyphs with optional backing font files.
    pub fn add_full_font(&mut self, spec: FontSpec, files: Vec<PathBuf>) {
        self.inner.add_full_font(spec.clone());
        if !files.is_empty() {
            self.files.insert(spec, files);
        }
    }

    /// Registers an installed font covering only `supported_chars` with optional backing files.
    pub fn add_partial_font(&mut self, spec: FontSpec, supported_chars: &str, files: Vec<PathBuf>) {
        self.inner.add_partial_font(spec.clone(), supported_chars);
        if !files.is_empty() {
            self.files.insert(spec, files);
        }
    }
}

impl FontProvider for MockFontFileProvider {
    fn has_font(&self, spec: &FontSpec) -> bool {
        self.inner.has_font(spec)
    }

    fn missing_glyphs(&self, spec: &FontSpec, glyphs: &BTreeSet<char>) -> Vec<char> {
        self.inner.missing_glyphs(spec, glyphs)
    }
}

impl FontFileProvider for MockFontFileProvider {
    fn font_files(&self, spec: &FontSpec) -> Vec<PathBuf> {
        self.files.get(spec).cloned().unwrap_or_default()
    }
}

fn format_line_sample(lines: &BTreeSet<usize>, vi: bool) -> String {
    const MAX_SHOWN: usize = 8;
    let mut parts: Vec<String> = lines
        .iter()
        .take(MAX_SHOWN)
        .map(|idx| (idx + 1).to_string())
        .collect();
    if lines.len() > MAX_SHOWN {
        if vi {
            parts.push(format!("... (+{} dòng nữa)", lines.len() - MAX_SHOWN));
        } else {
            parts.push(format!("... (+{} more)", lines.len() - MAX_SHOWN));
        }
    }
    parts.join(", ")
}

fn format_font_label(spec: &FontSpec, vi: bool) -> String {
    match (spec.weight != crate::WEIGHT_NORMAL, spec.italic) {
        (true, true) => {
            if vi {
                format!("{} (đậm {}, nghiêng)", spec.family, spec.weight)
            } else {
                format!("{} (weight {}, italic)", spec.family, spec.weight)
            }
        }
        (true, false) => {
            if vi {
                format!("{} (đậm {})", spec.family, spec.weight)
            } else {
                format!("{} (weight {})", spec.family, spec.weight)
            }
        }
        (false, true) => {
            if vi {
                format!("{} (nghiêng)", spec.family)
            } else {
                format!("{} (italic)", spec.family)
            }
        }
        (false, false) => spec.family.clone(),
    }
}

fn push_log(log: &mut Vec<CollectorLogEntry>, severity: CollectorLogSeverity, message: String) {
    log.push(CollectorLogEntry { severity, message });
}

fn collector_catalog(vi: bool) -> &'static Catalog {
    static EN: LazyLock<Catalog> = LazyLock::new(|| Catalog::for_locale(Locale::En));
    static VI: LazyLock<Catalog> = LazyLock::new(|| Catalog::for_locale(Locale::Vi));
    if vi { &VI } else { &EN }
}

fn localized_font_warning(warning: &FontCheckWarning, vi: bool) -> String {
    if !vi {
        return warning.to_string();
    }
    let catalog = collector_catalog(true);
    let localized = match warning {
        FontCheckWarning::NoEventsSection => catalog.get("dlg-fonts-warn-no-events"),
        FontCheckWarning::NoRenderedText => catalog.get("dlg-fonts-warn-no-text"),
        FontCheckWarning::UnknownStyle { line, style } => {
            let line = (line + 1).to_string();
            let mut message = String::new();
            if catalog.format_into(
                "dlg-fonts-warn-unknown-style",
                &[("line", line.as_str()), ("style", style.as_str())],
                &mut message,
            ) {
                return message;
            }
            None
        }
    };
    localized.map_or_else(|| warning.to_string(), str::to_owned)
}

fn build_collector_diagnostics(report: &FontCheckReport, vi: bool) -> Vec<CollectorLogEntry> {
    let mut log = Vec::new();

    for warning in &report.warnings {
        push_log(
            &mut log,
            CollectorLogSeverity::Warning,
            localized_font_warning(warning, vi),
        );
    }

    let missing_font_set: HashSet<&FontSpec> =
        report.missing_fonts.iter().map(|u| &u.spec).collect();
    let missing_glyph_map: HashMap<&FontSpec, &[char]> = report
        .missing_glyphs
        .iter()
        .map(|mg| (&mg.spec, mg.missing.as_slice()))
        .collect();

    for usage in &report.used_fonts {
        let label = format_font_label(&usage.spec, vi);
        if missing_font_set.contains(&usage.spec) {
            let lines_s = format_line_sample(&usage.lines, vi);
            let msg = if vi {
                format!("Không tìm thấy phông '{label}' (dùng ở dòng: {lines_s}).")
            } else {
                format!("Could not find font '{label}' (used on lines: {lines_s}).")
            };
            push_log(&mut log, CollectorLogSeverity::Error, msg);
        } else if let Some(&missing_chars) = missing_glyph_map.get(&usage.spec) {
            let mut chars_str = String::new();
            for (idx, &ch) in missing_chars.iter().enumerate() {
                if idx > 0 {
                    chars_str.push_str(", ");
                }
                let _ = write!(chars_str, "'{ch}' (U+{:04X})", u32::from(ch));
            }
            let lines_s = format_line_sample(&usage.lines, vi);
            let msg = if vi {
                format!(
                    "Phông '{label}' thiếu {} ký tự: {chars_str} (dòng: {lines_s}).",
                    missing_chars.len()
                )
            } else {
                format!(
                    "Font '{label}' is missing {} glyph(s): {chars_str} (lines: {lines_s}).",
                    missing_chars.len()
                )
            };
            push_log(&mut log, CollectorLogSeverity::Error, msg);
        } else {
            let msg = if vi {
                format!("Đã tìm thấy phông '{label}'.")
            } else {
                format!("Found font '{label}'.")
            };
            push_log(&mut log, CollectorLogSeverity::Info, msg);
        }
    }

    log
}

fn resolve_source_font_files(
    report: &FontCheckReport,
    provider: &dyn FontFileProvider,
    action: CollectorAction,
    log: &mut Vec<CollectorLogEntry>,
    vi: bool,
) -> Vec<PathBuf> {
    let missing_specs: HashSet<&FontSpec> = report.missing_fonts.iter().map(|u| &u.spec).collect();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let mut files = Vec::new();

    for usage in &report.used_fonts {
        if missing_specs.contains(&usage.spec) {
            continue;
        }
        let found = provider.font_files(&usage.spec);
        if found.is_empty() && action != CollectorAction::CheckOnly {
            let label = format_font_label(&usage.spec, vi);
            let msg = if vi {
                format!("Không tìm thấy đường dẫn tệp cho phông '{label}'.")
            } else {
                format!("No font file path was returned for installed font '{label}'.")
            };
            push_log(log, CollectorLogSeverity::Warning, msg);
        }
        for path in found {
            if seen.insert(path.clone()) {
                files.push(path);
            }
        }
    }
    files
}

struct TempFileGuard {
    path: Option<PathBuf>,
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(ref path) = self.path {
            let _ = fs::remove_file(path);
        }
    }
}

fn create_atomic_temp_file(
    dir: &Path,
    tag: &str,
) -> Result<(File, TempFileGuard), FontsCollectorError> {
    fs::create_dir_all(dir).map_err(|source| FontsCollectorError::Io {
        operation: CollectorIoOperation::Write,
        path: dir.to_path_buf(),
        source,
    })?;
    let pid = std::process::id();
    for _ in 0..64 {
        let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = dir.join(format!(".{tag}.{pid}.{seq}.tmp"));
        match File::options()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => {
                return Ok((
                    file,
                    TempFileGuard {
                        path: Some(candidate),
                    },
                ));
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(source) => {
                return Err(FontsCollectorError::Io {
                    operation: CollectorIoOperation::Write,
                    path: candidate,
                    source,
                });
            }
        }
    }
    Err(FontsCollectorError::Io {
        operation: CollectorIoOperation::Write,
        path: dir.to_path_buf(),
        source: std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "exhausted temporary filename attempts",
        ),
    })
}

fn dedup_target_filenames(
    source_files: &[PathBuf],
) -> Result<Vec<(PathBuf, String)>, FontsCollectorError> {
    dedup_target_filenames_for_dest(source_files, None)
}

fn assign_dedup_filename(orig: String, used_lower: &mut HashSet<String>) -> String {
    if used_lower.insert(orig.to_lowercase()) {
        return orig;
    }
    let (stem, ext) = match orig.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s, Some(e)),
        _ => (orig.as_str(), None),
    };
    let mut n = 1usize;
    loop {
        let cand = match ext {
            Some(e) => format!("{stem}_{n}.{e}"),
            None => format!("{orig}_{n}"),
        };
        if used_lower.insert(cand.to_lowercase()) {
            return cand;
        }
        n += 1;
    }
}

fn dedup_target_filenames_for_dest(
    source_files: &[PathBuf],
    dest_dir: Option<&Path>,
) -> Result<Vec<(PathBuf, String)>, FontsCollectorError> {
    let canon_dest = dest_dir.and_then(canonical_dir_or_dot);
    let mut in_dest = vec![false; source_files.len()];
    let mut names = Vec::with_capacity(source_files.len());
    for (idx, src) in source_files.iter().enumerate() {
        let orig = src
            .file_name()
            .ok_or_else(|| FontsCollectorError::InvalidFontPath { path: src.clone() })?
            .to_string_lossy()
            .into_owned();
        names.push(orig);
        if let Some(ref dest_canon) = canon_dest
            && let Some(parent_canon) = src.parent().and_then(canonical_dir_or_dot)
            && parent_canon == *dest_canon
        {
            in_dest[idx] = true;
        }
    }

    let mut used_lower = HashSet::with_capacity(source_files.len());
    let mut assigned = vec![String::new(); source_files.len()];
    // Pass 1: reserve names for files already living inside `dest_dir` so earlier colliding
    // source paths from other folders never overwrite them.
    for (idx, orig) in names.iter().enumerate() {
        if in_dest[idx] {
            assigned[idx] = assign_dedup_filename(orig.clone(), &mut used_lower);
        }
    }
    // Pass 2: assign names for all remaining source files.
    for (idx, orig) in names.into_iter().enumerate() {
        if !in_dest[idx] {
            assigned[idx] = assign_dedup_filename(orig, &mut used_lower);
        }
    }

    Ok(source_files.iter().cloned().zip(assigned).collect())
}

fn canonical_dir_or_dot(path: &Path) -> Option<PathBuf> {
    let dir = if path.as_os_str().is_empty() {
        Path::new(".")
    } else {
        path
    };
    fs::canonicalize(dir).ok()
}

fn same_existing_file(src: &Path, target: &Path) -> bool {
    let Ok(target_meta) = fs::symlink_metadata(target) else {
        return false;
    };
    if target_meta.file_type().is_symlink() {
        if let (Some(sp), Some(tp), Some(sn), Some(tn)) = (
            src.parent().and_then(canonical_dir_or_dot),
            target.parent().and_then(canonical_dir_or_dot),
            src.file_name(),
            target.file_name(),
        ) {
            #[cfg(windows)]
            let same_name =
                sn.to_string_lossy().to_lowercase() == tn.to_string_lossy().to_lowercase();
            #[cfg(not(windows))]
            let same_name = sn == tn;
            if sp == tp && same_name {
                return true;
            }
        }
        return false;
    }
    let (Ok(canon_src), Ok(canon_target)) = (fs::canonicalize(src), fs::canonicalize(target))
    else {
        return false;
    };
    canon_src == canon_target
}

fn copy_file_atomic(src: &Path, target: &Path, dest_dir: &Path) -> Result<(), FontsCollectorError> {
    if same_existing_file(src, target) {
        return Ok(());
    }
    let mut reader = File::open(src).map_err(|source| FontsCollectorError::Io {
        operation: CollectorIoOperation::Read,
        path: src.to_path_buf(),
        source,
    })?;
    let (tmp_file, mut guard) = create_atomic_temp_file(dest_dir, "font_copy")?;
    let tmp_path = guard.path.clone().unwrap_or_else(|| target.to_path_buf());
    {
        let mut writer = BufWriter::with_capacity(64 * 1024, tmp_file);
        std::io::copy(&mut reader, &mut writer).map_err(|source| FontsCollectorError::Io {
            operation: CollectorIoOperation::Copy,
            path: tmp_path.clone(),
            source,
        })?;
        writer.flush().map_err(|source| FontsCollectorError::Io {
            operation: CollectorIoOperation::Write,
            path: tmp_path.clone(),
            source,
        })?;
        writer
            .get_ref()
            .sync_all()
            .map_err(|source| FontsCollectorError::Io {
                operation: CollectorIoOperation::Write,
                path: tmp_path.clone(),
                source,
            })?;
    }
    drop(reader);
    fs::rename(&tmp_path, target).map_err(|source| FontsCollectorError::Io {
        operation: CollectorIoOperation::Write,
        path: target.to_path_buf(),
        source,
    })?;
    guard.path = None;
    Ok(())
}

fn copy_font_files_to_dir(
    source_files: &[PathBuf],
    dest_dir: &Path,
    log: &mut Vec<CollectorLogEntry>,
    vi: bool,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<PathBuf>, FontsCollectorError> {
    if is_cancelled(cancel) {
        return Err(FontsCollectorError::Cancelled);
    }
    fs::create_dir_all(dest_dir).map_err(|source| FontsCollectorError::Io {
        operation: CollectorIoOperation::Write,
        path: dest_dir.to_path_buf(),
        source,
    })?;
    let planned = dedup_target_filenames_for_dest(source_files, Some(dest_dir))?;
    let mut copied = Vec::with_capacity(planned.len());
    for (src, fname) in planned {
        if is_cancelled(cancel) {
            return Err(FontsCollectorError::Cancelled);
        }
        let target = dest_dir.join(&fname);
        if same_existing_file(&src, &target) {
            let msg = if vi {
                format!(
                    "Phông '{fname}' đã nằm tại '{}', giữ nguyên tệp nguồn.",
                    target.display()
                )
            } else {
                format!(
                    "Font '{fname}' already resides at '{}'; kept source file.",
                    target.display()
                )
            };
            push_log(log, CollectorLogSeverity::Info, msg);
            copied.push(target);
            continue;
        }
        copy_file_atomic(&src, &target, dest_dir)?;
        let msg = if vi {
            format!("Đã chép '{fname}' tới '{}'.", target.display())
        } else {
            format!("Copied '{fname}' to '{}'.", target.display())
        };
        push_log(log, CollectorLogSeverity::Info, msg);
        copied.push(target);
    }
    Ok(copied)
}

fn create_file_symlink(src: &Path, dst: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        std::os::windows::fs::symlink_file(src, dst)
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(src, dst)
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = (src, dst);
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "symlinks are unsupported on this target",
        ))
    }
}

fn unique_temp_path(dir: &Path, tag: &str) -> PathBuf {
    let pid = std::process::id();
    let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    dir.join(format!(".{tag}.{pid}.{seq}.tmp"))
}

fn symlink_font_files_to_dir(
    source_files: &[PathBuf],
    dest_dir: &Path,
    log: &mut Vec<CollectorLogEntry>,
    vi: bool,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<PathBuf>, FontsCollectorError> {
    if is_cancelled(cancel) {
        return Err(FontsCollectorError::Cancelled);
    }
    fs::create_dir_all(dest_dir).map_err(|source| FontsCollectorError::Io {
        operation: CollectorIoOperation::Write,
        path: dest_dir.to_path_buf(),
        source,
    })?;
    let planned = dedup_target_filenames_for_dest(source_files, Some(dest_dir))?;
    let mut collected = Vec::with_capacity(planned.len());
    for (src, fname) in planned {
        if is_cancelled(cancel) {
            return Err(FontsCollectorError::Cancelled);
        }
        let target = dest_dir.join(&fname);
        if same_existing_file(&src, &target) {
            let msg = if vi {
                format!(
                    "Phông '{fname}' đã nằm tại '{}', giữ nguyên tệp nguồn.",
                    target.display()
                )
            } else {
                format!(
                    "Font '{fname}' already resides at '{}'; kept source file.",
                    target.display()
                )
            };
            push_log(log, CollectorLogSeverity::Info, msg);
            collected.push(target);
            continue;
        }
        let tmp_link = unique_temp_path(dest_dir, "font_sym");
        let symlink_replaced = if create_file_symlink(&src, &tmp_link).is_ok() {
            let mut guard = TempFileGuard {
                path: Some(tmp_link.clone()),
            };
            if fs::rename(&tmp_link, &target).is_ok() {
                guard.path = None;
                true
            } else {
                false
            }
        } else {
            false
        };
        if symlink_replaced {
            let msg = if vi {
                format!("Đã tạo liên kết '{fname}' tới '{}'.", target.display())
            } else {
                format!("Symlinked '{fname}' to '{}'.", target.display())
            };
            push_log(log, CollectorLogSeverity::Info, msg);
        } else {
            copy_file_atomic(&src, &target, dest_dir)?;
            let msg = if vi {
                format!(
                    "Không thể tạo liên kết '{fname}', đã sao chép dự phòng tới '{}'.",
                    target.display()
                )
            } else {
                format!(
                    "Symlink unavailable for '{fname}', copied fallback to '{}'.",
                    target.display()
                )
            };
            push_log(log, CollectorLogSeverity::Warning, msg);
        }
        collected.push(target);
    }
    Ok(collected)
}

const fn build_crc32_tables() -> [[u32; 256]; 8] {
    let mut tables = [[0u32; 256]; 8];
    let mut i: u32 = 0;
    while i < 256 {
        let mut c = i;
        let mut bit = 0;
        while bit < 8 {
            c = if (c & 1) != 0 {
                0xEDB8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
            bit += 1;
        }
        tables[0][i as usize] = c;
        i += 1;
    }
    let mut t = 1usize;
    while t < 8 {
        let mut j = 0usize;
        while j < 256 {
            let prev = tables[t - 1][j];
            tables[t][j] = (prev >> 8) ^ tables[0][(prev & 0xFF) as usize];
            j += 1;
        }
        t += 1;
    }
    tables
}

const CRC32_TABLES: [[u32; 256]; 8] = build_crc32_tables();

/// Computes incremental IEEE 802.3 CRC-32 using slice-by-8 table lookup (~8x-30x faster).
#[inline]
fn crc32_ieee_update(crc: u32, data: &[u8]) -> u32 {
    let mut c = !crc;
    let (chunks, tail) = data.as_chunks::<8>();
    for chunk in chunks {
        let lo = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]) ^ c;
        let hi = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
        c = CRC32_TABLES[7][(lo & 0xFF) as usize]
            ^ CRC32_TABLES[6][((lo >> 8) & 0xFF) as usize]
            ^ CRC32_TABLES[5][((lo >> 16) & 0xFF) as usize]
            ^ CRC32_TABLES[4][(lo >> 24) as usize]
            ^ CRC32_TABLES[3][(hi & 0xFF) as usize]
            ^ CRC32_TABLES[2][((hi >> 8) & 0xFF) as usize]
            ^ CRC32_TABLES[1][((hi >> 16) & 0xFF) as usize]
            ^ CRC32_TABLES[0][(hi >> 24) as usize];
    }
    for &byte in tail {
        c = (c >> 8) ^ CRC32_TABLES[0][((c ^ u32::from(byte)) & 0xFF) as usize];
    }
    !c
}

/// Computes standard IEEE 802.3 CRC-32 used by ZIP archives.
#[cfg(test)]
fn crc32_ieee(data: &[u8]) -> u32 {
    crc32_ieee_update(0, data)
}

struct ZipStreamState<'a> {
    writer: &'a mut BufWriter<File>,
    tmp_path: &'a Path,
    central_dir: &'a mut Vec<u8>,
    written_bytes: &'a mut u64,
    chunk_buf: &'a mut [u8],
}

fn stream_zip_store_entry(
    state: &mut ZipStreamState<'_>,
    src: &Path,
    name: &str,
    cancel: Option<&AtomicBool>,
) -> Result<(), FontsCollectorError> {
    use std::io::{Seek as _, SeekFrom};

    const DOS_TIME: u16 = 0;
    const DOS_DATE: u16 = (46 << 9) | (1 << 5) | 1;
    const UTF8_FLAG: u16 = 0x0800;

    let io_tmp = |source| FontsCollectorError::Io {
        operation: CollectorIoOperation::Write,
        path: state.tmp_path.to_path_buf(),
        source,
    };
    let name_bytes = name.as_bytes();
    let name_len =
        u16::try_from(name_bytes.len()).map_err(|_| FontsCollectorError::ZipLimitExceeded {
            entry: name.to_owned(),
        })?;
    let local_offset =
        u32::try_from(*state.written_bytes).map_err(|_| FontsCollectorError::ZipLimitExceeded {
            entry: name.to_owned(),
        })?;

    let header_pos = *state.written_bytes;
    let mut local_hdr = [0u8; 30];
    local_hdr[0..4].copy_from_slice(&0x0403_4b50u32.to_le_bytes());
    local_hdr[4..6].copy_from_slice(&20u16.to_le_bytes());
    local_hdr[6..8].copy_from_slice(&UTF8_FLAG.to_le_bytes());
    local_hdr[10..12].copy_from_slice(&DOS_TIME.to_le_bytes());
    local_hdr[12..14].copy_from_slice(&DOS_DATE.to_le_bytes());
    local_hdr[26..28].copy_from_slice(&name_len.to_le_bytes());
    state.writer.write_all(&local_hdr).map_err(io_tmp)?;
    state.writer.write_all(name_bytes).map_err(io_tmp)?;
    *state.written_bytes = state
        .written_bytes
        .checked_add(30 + u64::from(name_len))
        .ok_or_else(|| FontsCollectorError::ZipLimitExceeded {
            entry: name.to_owned(),
        })?;

    let mut reader = File::open(src).map_err(|source| FontsCollectorError::Io {
        operation: CollectorIoOperation::Read,
        path: src.to_path_buf(),
        source,
    })?;
    let mut crc = 0u32;
    let mut data_len_u64: u64 = 0;
    loop {
        if is_cancelled(cancel) {
            return Err(FontsCollectorError::Cancelled);
        }
        let n = reader
            .read(state.chunk_buf)
            .map_err(|source| FontsCollectorError::Io {
                operation: CollectorIoOperation::Read,
                path: src.to_path_buf(),
                source,
            })?;
        if n == 0 {
            break;
        }
        crc = crc32_ieee_update(crc, &state.chunk_buf[..n]);
        state
            .writer
            .write_all(&state.chunk_buf[..n])
            .map_err(io_tmp)?;
        data_len_u64 = data_len_u64.checked_add(n as u64).ok_or_else(|| {
            FontsCollectorError::ZipLimitExceeded {
                entry: name.to_owned(),
            }
        })?;
    }
    let data_len =
        u32::try_from(data_len_u64).map_err(|_| FontsCollectorError::ZipLimitExceeded {
            entry: name.to_owned(),
        })?;
    *state.written_bytes = state
        .written_bytes
        .checked_add(data_len_u64)
        .ok_or_else(|| FontsCollectorError::ZipLimitExceeded {
            entry: name.to_owned(),
        })?;

    // Back-patch CRC-32 and sizes directly inside the local file header.
    let mut patch = [0u8; 12];
    patch[0..4].copy_from_slice(&crc.to_le_bytes());
    patch[4..8].copy_from_slice(&data_len.to_le_bytes());
    patch[8..12].copy_from_slice(&data_len.to_le_bytes());
    state
        .writer
        .seek(SeekFrom::Start(header_pos + 14))
        .map_err(io_tmp)?;
    state.writer.write_all(&patch).map_err(io_tmp)?;
    state
        .writer
        .seek(SeekFrom::Start(*state.written_bytes))
        .map_err(io_tmp)?;

    append_zip_central_directory_entry(
        state.central_dir,
        UTF8_FLAG,
        DOS_TIME,
        DOS_DATE,
        &patch,
        name_len,
        local_offset,
        name_bytes,
    );
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn append_zip_central_directory_entry(
    central_dir: &mut Vec<u8>,
    utf8_flag: u16,
    dos_time: u16,
    dos_date: u16,
    patch: &[u8; 12],
    name_len: u16,
    local_offset: u32,
    name_bytes: &[u8],
) {
    let mut hdr = [0u8; 46];
    hdr[0..4].copy_from_slice(&0x0201_4b50u32.to_le_bytes());
    hdr[4..6].copy_from_slice(&20u16.to_le_bytes());
    hdr[6..8].copy_from_slice(&20u16.to_le_bytes());
    hdr[8..10].copy_from_slice(&utf8_flag.to_le_bytes());
    hdr[12..14].copy_from_slice(&dos_time.to_le_bytes());
    hdr[14..16].copy_from_slice(&dos_date.to_le_bytes());
    hdr[16..28].copy_from_slice(patch);
    hdr[28..30].copy_from_slice(&name_len.to_le_bytes());
    hdr[42..46].copy_from_slice(&local_offset.to_le_bytes());
    central_dir.extend_from_slice(&hdr);
    central_dir.extend_from_slice(name_bytes);
}

fn create_zip_stage(parent: &Path) -> Result<NamedTempFile, FontsCollectorError> {
    let parent_error = |source| FontsCollectorError::Io {
        operation: CollectorIoOperation::Write,
        path: parent.to_path_buf(),
        source,
    };
    fs::create_dir_all(parent).map_err(parent_error)?;
    // tempfile's Windows publish takes UTF-16 paths directly. A canonical parent provides the
    // extended-length prefix for long paths and gives staging and publish the same directory.
    #[cfg(windows)]
    let canonical = parent.canonicalize().map_err(parent_error)?;
    #[cfg(windows)]
    let parent = canonical.as_path();

    tempfile::Builder::new()
        .prefix(".fonts_zip.")
        .suffix(".tmp")
        .tempfile_in(parent)
        .map_err(parent_error)
}

fn publish_staged_zip(
    mut staged: TempPath,
    requested: &Path,
    cancel: Option<&AtomicBool>,
) -> Result<PathBuf, FontsCollectorError> {
    const MAX_NAME_ATTEMPTS: usize = 10_000;
    use std::io::ErrorKind;

    let invalid_path = || FontsCollectorError::Io {
        operation: CollectorIoOperation::Write,
        path: requested.to_path_buf(),
        source: ErrorKind::InvalidInput.into(),
    };
    let directory = staged.parent().ok_or_else(invalid_path)?.to_path_buf();
    if requested
        .file_name()
        .is_none_or(|name| name.as_encoded_bytes().contains(&0))
    {
        return Err(invalid_path());
    }
    let mut archive = requested.to_path_buf();
    let mut index = 1;
    loop {
        if index > 1 {
            let mut filename = requested
                .file_stem()
                .ok_or_else(invalid_path)?
                .to_os_string();
            filename.push(format!(" ({index})"));
            if let Some(extension) = requested.extension() {
                filename.push(".");
                filename.push(extension);
            }
            archive.set_file_name(filename);
        }
        // Publish is the commit point. Before it, cancellation only drops the staged path.
        if is_cancelled(cancel) {
            return Err(FontsCollectorError::Cancelled);
        }
        let name = archive.file_name().ok_or_else(invalid_path)?;
        // On Windows this uses a same-volume move without replacement; a concurrent winner
        // cannot be overwritten. A collision gives the same fsynced stage back for the next name.
        match staged.persist_noclobber(directory.join(name)) {
            Ok(()) => return Ok(archive),
            Err(failure)
                if failure.error.kind() == ErrorKind::AlreadyExists
                    && index < MAX_NAME_ATTEMPTS =>
            {
                staged = failure.path;
                index += 1;
            }
            Err(failure) => {
                return Err(FontsCollectorError::Io {
                    operation: CollectorIoOperation::Write,
                    path: archive,
                    source: failure.error,
                });
            }
        }
    }
}
/// Streams a standard uncompressed (STORE, method 0) ZIP archive with UTF-8 filenames and valid
/// IEEE 802.3 CRC-32 checksums into an atomic temporary file without buffering font payloads.
fn write_store_zip_streaming(
    zip_dest: &Path,
    planned: &[(PathBuf, String)],
    cancel: Option<&AtomicBool>,
) -> Result<PathBuf, FontsCollectorError> {
    if is_cancelled(cancel) {
        return Err(FontsCollectorError::Cancelled);
    }
    let parent_dir = zip_dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let entry_count =
        u16::try_from(planned.len()).map_err(|_| FontsCollectorError::ZipLimitExceeded {
            entry: "archive entry count".to_owned(),
        })?;

    let (tmp_file, staged) = create_zip_stage(parent_dir)?.into_parts();
    let tmp_path: &Path = staged.as_ref();
    let mut writer = BufWriter::with_capacity(64 * 1024, tmp_file);
    let mut central_dir = Vec::with_capacity(planned.len() * 64);
    let mut written_bytes: u64 = 0;
    let mut chunk_buf = vec![0u8; 64 * 1024];

    {
        let mut state = ZipStreamState {
            writer: &mut writer,
            tmp_path,
            central_dir: &mut central_dir,
            written_bytes: &mut written_bytes,
            chunk_buf: &mut chunk_buf,
        };
        for (src, name) in planned {
            if is_cancelled(cancel) {
                return Err(FontsCollectorError::Cancelled);
            }
            stream_zip_store_entry(&mut state, src, name, cancel)?;
        }
    }

    let cd_offset =
        u32::try_from(written_bytes).map_err(|_| FontsCollectorError::ZipLimitExceeded {
            entry: "central directory offset".to_owned(),
        })?;
    let cd_size =
        u32::try_from(central_dir.len()).map_err(|_| FontsCollectorError::ZipLimitExceeded {
            entry: "central directory size".to_owned(),
        })?;
    writer
        .write_all(&central_dir)
        .map_err(|source| FontsCollectorError::Io {
            operation: CollectorIoOperation::Write,
            path: tmp_path.to_path_buf(),
            source,
        })?;

    let mut eocd = [0u8; 22];
    eocd[0..4].copy_from_slice(&0x0605_4b50u32.to_le_bytes());
    eocd[8..10].copy_from_slice(&entry_count.to_le_bytes());
    eocd[10..12].copy_from_slice(&entry_count.to_le_bytes());
    eocd[12..16].copy_from_slice(&cd_size.to_le_bytes());
    eocd[16..20].copy_from_slice(&cd_offset.to_le_bytes());
    writer
        .write_all(&eocd)
        .map_err(|source| FontsCollectorError::Io {
            operation: CollectorIoOperation::Write,
            path: tmp_path.to_path_buf(),
            source,
        })?;
    writer.flush().map_err(|source| FontsCollectorError::Io {
        operation: CollectorIoOperation::Write,
        path: tmp_path.to_path_buf(),
        source,
    })?;
    writer
        .get_ref()
        .sync_all()
        .map_err(|source| FontsCollectorError::Io {
            operation: CollectorIoOperation::Write,
            path: tmp_path.to_path_buf(),
            source,
        })?;
    drop(writer);
    publish_staged_zip(staged, zip_dest, cancel)
}

fn log_numbered_zip(log: &mut Vec<CollectorLogEntry>, requested: &Path, archive: &Path, vi: bool) {
    if archive == requested {
        return;
    }
    let existing = requested.to_string_lossy();
    let output = archive.to_string_lossy();
    let mut message = String::new();
    if !collector_catalog(vi).format_into(
        "dlg-fonts-zip-kept-existing",
        &[("existing", existing.as_ref()), ("output", output.as_ref())],
        &mut message,
    ) {
        message = format!("Kept the existing archive '{existing}'. Saved to '{output}'.");
    }
    push_log(log, CollectorLogSeverity::Info, message);
}
fn read_font_entries(
    source_files: &[PathBuf],
    cancel: Option<&AtomicBool>,
) -> Result<Vec<(String, Vec<u8>)>, FontsCollectorError> {
    let planned = dedup_target_filenames(source_files)?;
    let mut entries = Vec::with_capacity(planned.len());
    for (src, name) in planned {
        if is_cancelled(cancel) {
            return Err(FontsCollectorError::Cancelled);
        }
        let bytes = fs::read(&src).map_err(|source| FontsCollectorError::Io {
            operation: CollectorIoOperation::Read,
            path: src,
            source,
        })?;
        entries.push((name, bytes));
    }
    Ok(entries)
}

/// Runs the Aegisub 3.5.1 Fonts Collector against `script` using `provider`.
///
/// Validates every font used across styles and `\fn`/`\b`/`\i`/`\r` overrides and checks every
/// rendered character for glyph coverage (logging missing fonts and missing glyphs with
/// [`CollectorLogSeverity::Error`]). Then executes `action`:
/// - [`CollectorAction::CheckOnly`]: reports diagnostics without touching the filesystem.
/// - [`CollectorAction::CopyToFolder`]: copies required font files to `destination`.
/// - [`CollectorAction::CopyToScriptFolder`]: copies required font files to `script_path`'s
///   parent folder (returns [`FontsCollectorError::ScriptNotSaved`] if `script_path` is `None`).
/// - [`CollectorAction::CopyToZip`]: writes a standard uncompressed ZIP archive at `destination`
///   (or `destination/fonts.zip` if `destination` is an existing directory). An occupied filename
///   is kept; the new ZIP receives a numbered sibling name. If there are no font files to collect,
///   logs a warning and leaves the destination untouched.
/// - [`CollectorAction::AttachToSubtitles`]: reads required font bytes into
///   [`CollectorResult::attached_fonts`] ready to embed into `[Fonts]`.
///
/// # Errors
/// Returns [`FontsCollectorError`] when required paths are missing, the script is unsaved for
/// [`CollectorAction::CopyToScriptFolder`], or filesystem I/O fails.
pub fn run_fonts_collector(
    script: &ScriptFile,
    provider: &dyn FontFileProvider,
    action: CollectorAction,
    destination: Option<&Path>,
    script_path: Option<&Path>,
) -> Result<CollectorResult, FontsCollectorError> {
    run_fonts_collector_localized(script, provider, action, destination, script_path, false)
}

/// Runs Fonts Collector with English (`vi == false`) or Vietnamese (`vi == true`) diagnostic log
/// lines.
///
/// # Errors
/// Returns [`FontsCollectorError`] when required paths are missing, the script is unsaved for
/// [`CollectorAction::CopyToScriptFolder`], or filesystem I/O fails.
pub fn run_fonts_collector_localized(
    script: &ScriptFile,
    provider: &dyn FontFileProvider,
    action: CollectorAction,
    destination: Option<&Path>,
    script_path: Option<&Path>,
    vi: bool,
) -> Result<CollectorResult, FontsCollectorError> {
    run_fonts_collector_localized_cancellable(
        script,
        provider,
        action,
        destination,
        script_path,
        vi,
        None,
    )
}

fn validate_collector_destination(
    action: CollectorAction,
    destination: Option<&Path>,
    script_path: Option<&Path>,
) -> Result<(), FontsCollectorError> {
    match action {
        CollectorAction::CheckOnly | CollectorAction::AttachToSubtitles => {}
        CollectorAction::CopyToFolder
        | CollectorAction::SymlinkToFolder
        | CollectorAction::CopyToZip => {
            if destination.is_none() {
                return Err(FontsCollectorError::MissingDestination);
            }
        }
        CollectorAction::CopyToScriptFolder => {
            if script_path.is_none() {
                return Err(FontsCollectorError::ScriptNotSaved);
            }
        }
    }
    Ok(())
}

/// Cancellable variant of [`run_fonts_collector_localized`] polling `cancel` before font lookup
/// and across every filesystem/ZIP/attachment step.
///
/// # Errors
/// Returns [`FontsCollectorError::Cancelled`] when cancelled via `cancel`, or any collector error.
pub fn run_fonts_collector_localized_cancellable(
    script: &ScriptFile,
    provider: &dyn FontFileProvider,
    action: CollectorAction,
    destination: Option<&Path>,
    script_path: Option<&Path>,
    vi: bool,
    cancel: Option<&AtomicBool>,
) -> Result<CollectorResult, FontsCollectorError> {
    if is_cancelled(cancel) {
        return Err(FontsCollectorError::Cancelled);
    }
    validate_collector_destination(action, destination, script_path)?;

    let report = check_fonts(script, provider);
    if is_cancelled(cancel) {
        return Err(FontsCollectorError::Cancelled);
    }
    let mut log = build_collector_diagnostics(&report, vi);
    let source_files = resolve_source_font_files(&report, provider, action, &mut log, vi);
    if is_cancelled(cancel) {
        return Err(FontsCollectorError::Cancelled);
    }
    let mut collected_files = Vec::new();
    let mut attached_fonts = Vec::new();
    let mut zip_path = None;

    match action {
        CollectorAction::CheckOnly => {}
        CollectorAction::CopyToFolder => {
            let dest_dir = destination.ok_or(FontsCollectorError::MissingDestination)?;
            collected_files =
                copy_font_files_to_dir(&source_files, dest_dir, &mut log, vi, cancel)?;
        }
        CollectorAction::SymlinkToFolder => {
            let dest_dir = destination.ok_or(FontsCollectorError::MissingDestination)?;
            collected_files =
                symlink_font_files_to_dir(&source_files, dest_dir, &mut log, vi, cancel)?;
        }
        CollectorAction::CopyToScriptFolder => {
            let sp = script_path.ok_or(FontsCollectorError::ScriptNotSaved)?;
            let dest_dir = sp
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            collected_files =
                copy_font_files_to_dir(&source_files, dest_dir, &mut log, vi, cancel)?;
        }
        CollectorAction::CopyToZip if source_files.is_empty() => {
            let msg = if vi {
                "Không có tệp phông để đóng gói. Không tạo hay thay đổi tệp ZIP."
            } else {
                "No font files to archive. No ZIP was created or changed."
            };
            push_log(&mut log, CollectorLogSeverity::Warning, msg.to_owned());
        }
        CollectorAction::CopyToZip => {
            let dest = destination.ok_or(FontsCollectorError::MissingDestination)?;
            let requested_archive = if dest.is_dir() {
                dest.join("fonts.zip")
            } else {
                dest.to_path_buf()
            };
            let planned = dedup_target_filenames(&source_files)?;
            let archive_path = write_store_zip_streaming(&requested_archive, &planned, cancel)?;
            log_numbered_zip(&mut log, &requested_archive, &archive_path, vi);
            for (_, name) in &planned {
                let msg = if vi {
                    format!("Đã thêm '{name}' vào '{}'.", archive_path.display())
                } else {
                    format!("Added '{name}' to '{}'.", archive_path.display())
                };
                push_log(&mut log, CollectorLogSeverity::Info, msg);
            }
            collected_files = source_files;
            zip_path = Some(archive_path);
        }
        CollectorAction::AttachToSubtitles => {
            let entries = read_font_entries(&source_files, cancel)?;
            for (name, bytes) in &entries {
                let msg = if vi {
                    format!(
                        "Đã chuẩn bị phông '{name}' ({} byte) để đính kèm.",
                        bytes.len()
                    )
                } else {
                    format!(
                        "Prepared font '{name}' ({} bytes) for attachment.",
                        bytes.len()
                    )
                };
                push_log(&mut log, CollectorLogSeverity::Info, msg);
            }
            collected_files = source_files;
            attached_fonts = entries;
        }
    }

    Ok(CollectorResult {
        report,
        log,
        collected_files,
        attached_fonts,
        zip_path,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{WEIGHT_BOLD, WEIGHT_NORMAL};
    use ass_core::parse_ass;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    static COLLECTOR_TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_collector_dir(name: &str) -> PathBuf {
        let seq = COLLECTOR_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "hlouis_fonts_collector_{name}_{}_{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn sample_script() -> ScriptFile {
        let raw = "\
[Script Info]
ScriptType: v4.00+

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Segoe UI,48,&H00FFFFFF,&H0000FFFF,&H00000000,&H80000000,0,0,0,0,100,100,0,0,1,2,1,2,10,10,20,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,Hello {\\fnRoboto\\b1}Tiếng Việt: ắ ệ ữ
";
        parse_ass(raw).value
    }

    #[test]
    fn collector_logs_missing_font_and_missing_vietnamese_diacritics_as_errors() {
        let script = sample_script();
        let segoe = FontSpec::new("Segoe UI", WEIGHT_NORMAL, false);
        let roboto_bold = FontSpec::new("Roboto", WEIGHT_BOLD, false);

        // Case 1: Roboto Bold missing completely.
        let mut prov_missing = MockFontFileProvider::default();
        prov_missing.add_full_font(segoe.clone(), Vec::new());
        let res1 = run_fonts_collector(
            &script,
            &prov_missing,
            CollectorAction::CheckOnly,
            None,
            None,
        )
        .expect("check only");
        assert_eq!(res1.report.missing_fonts.len(), 1);
        assert!(res1.log.iter().any(|e| {
            e.severity == CollectorLogSeverity::Error && e.message.contains("Roboto")
        }));

        // Case 2: Roboto Bold installed, but missing Vietnamese diacritics `ắ`, `ệ`, `ữ`.
        let mut prov_partial = MockFontFileProvider::default();
        prov_partial.add_full_font(segoe, Vec::new());
        prov_partial.add_partial_font(roboto_bold, "Tiếng Vệt: ", Vec::new());
        let res2 = run_fonts_collector(
            &script,
            &prov_partial,
            CollectorAction::CheckOnly,
            None,
            None,
        )
        .expect("check only partial");
        assert_eq!(res2.report.missing_fonts.len(), 0);
        assert_eq!(res2.report.missing_glyphs.len(), 1);
        let missing = &res2.report.missing_glyphs[0].missing;
        assert!(missing.contains(&'ắ'));
        assert!(missing.contains(&'ữ'));
        let err_entry = res2
            .log
            .iter()
            .find(|e| e.severity == CollectorLogSeverity::Error && e.message.contains("missing"))
            .expect("missing-glyph error log entry");
        assert!(err_entry.message.contains('ắ'), "{}", err_entry.message);
        assert!(err_entry.message.contains('ữ'), "{}", err_entry.message);
    }

    #[test]
    fn collector_copy_to_folder_and_script_folder_and_untitled_error() {
        let base = temp_collector_dir("copy");
        let font_src_dir = base.join("sys_fonts");
        fs::create_dir_all(&font_src_dir).expect("mkdir sys_fonts");
        let segoe_ttf = font_src_dir.join("segoeui.ttf");
        let roboto_ttf = font_src_dir.join("Roboto-Bold.ttf");
        fs::write(&segoe_ttf, b"FAKE-TTF-SEGOE").expect("write segoe");
        fs::write(&roboto_ttf, b"FAKE-TTF-ROBOTO").expect("write roboto");

        let mut provider = MockFontFileProvider::default();
        provider.add_full_font(
            FontSpec::new("Segoe UI", WEIGHT_NORMAL, false),
            vec![segoe_ttf],
        );
        provider.add_full_font(
            FontSpec::new("Roboto", WEIGHT_BOLD, false),
            vec![roboto_ttf],
        );
        let script = sample_script();

        // CopyToFolder copies both font files.
        let out_dir = base.join("collected");
        let res_folder = run_fonts_collector(
            &script,
            &provider,
            CollectorAction::CopyToFolder,
            Some(&out_dir),
            None,
        )
        .expect("copy to folder");
        assert_eq!(res_folder.collected_files.len(), 2);
        assert_eq!(
            fs::read(out_dir.join("segoeui.ttf")).expect("read segoe"),
            b"FAKE-TTF-SEGOE"
        );
        assert_eq!(
            fs::read(out_dir.join("Roboto-Bold.ttf")).expect("read roboto"),
            b"FAKE-TTF-ROBOTO"
        );

        // CopyToScriptFolder fails clearly when script is Untitled (`script_path: None`).
        let err = run_fonts_collector(
            &script,
            &provider,
            CollectorAction::CopyToScriptFolder,
            None,
            None,
        )
        .expect_err("must fail on untitled");
        assert!(matches!(err, FontsCollectorError::ScriptNotSaved));

        // CopyToScriptFolder succeeds when script has a saved path.
        let script_dir = base.join("episode");
        fs::create_dir_all(&script_dir).expect("mkdir episode");
        let saved_script = script_dir.join("ep01.ass");
        let res_script = run_fonts_collector(
            &script,
            &provider,
            CollectorAction::CopyToScriptFolder,
            None,
            Some(&saved_script),
        )
        .expect("copy to script folder");
        assert_eq!(res_script.collected_files.len(), 2);
        assert!(script_dir.join("segoeui.ttf").exists());
        assert!(script_dir.join("Roboto-Bold.ttf").exists());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn ass05_g7_localizes_io_kinds_and_keeps_os_detail_once() {
        use std::io::{Error, ErrorKind};

        let path = PathBuf::from("Thư mục").join("Phông.zip");
        let detail = "OS fixture detail (code 77)";
        let cases = [
            (
                CollectorIoOperation::Write,
                ErrorKind::PermissionDenied,
                "Cannot write to",
                "Không ghi được",
                "write permission denied",
                "không có quyền ghi",
            ),
            (
                CollectorIoOperation::Read,
                ErrorKind::PermissionDenied,
                "Cannot read",
                "Không đọc được",
                "read permission denied",
                "không có quyền đọc",
            ),
            (
                CollectorIoOperation::Copy,
                ErrorKind::PermissionDenied,
                "Cannot copy the font to",
                "Không chép được phông tới",
                "access denied",
                "không có quyền truy cập",
            ),
            (
                CollectorIoOperation::Read,
                ErrorKind::NotFound,
                "Cannot read",
                "Không đọc được",
                "the file or folder was not found",
                "không tìm thấy tệp hoặc thư mục",
            ),
            (
                CollectorIoOperation::Write,
                ErrorKind::AlreadyExists,
                "Cannot write to",
                "Không ghi được",
                "the file or folder already exists",
                "tệp hoặc thư mục đã tồn tại",
            ),
            (
                CollectorIoOperation::Write,
                ErrorKind::StorageFull,
                "Cannot write to",
                "Không ghi được",
                "there is no free storage space",
                "không còn dung lượng lưu trữ",
            ),
            (
                CollectorIoOperation::Write,
                ErrorKind::ReadOnlyFilesystem,
                "Cannot write to",
                "Không ghi được",
                "the file system is read-only",
                "hệ thống tệp chỉ cho phép đọc",
            ),
            (
                CollectorIoOperation::Read,
                ErrorKind::InvalidData,
                "Cannot read",
                "Không đọc được",
                "a file operation failed",
                "đã xảy ra lỗi thao tác tệp",
            ),
        ];
        for (operation, kind, en_action, vi_action, en_reason, vi_reason) in cases {
            let err = FontsCollectorError::Io {
                operation,
                path: path.clone(),
                source: Error::new(kind, detail),
            };
            for (vi, action, reason) in
                [(false, en_action, en_reason), (true, vi_action, vi_reason)]
            {
                assert_eq!(
                    err.localized_message(vi),
                    format!("{action} '{}': {reason}. ({detail})", path.display())
                );
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn ass05_g7_keeps_windows_access_denied_source() {
        let path = PathBuf::from("Thư mục").join("fonts.zip");
        let source = std::io::Error::from_raw_os_error(5);
        let detail = source.to_string();
        let err = FontsCollectorError::Io {
            operation: CollectorIoOperation::Write,
            path: path.clone(),
            source,
        };
        assert_eq!(
            err.localized_message(true),
            format!(
                "Không ghi được '{}': không có quyền ghi. ({detail})",
                path.display()
            )
        );
        let cause = std::error::Error::source(&err)
            .and_then(|source| source.downcast_ref::<std::io::Error>())
            .expect("original I/O cause");
        assert_eq!(cause.raw_os_error(), Some(5));
    }
    #[test]
    fn collector_zip_keeps_existing_archive_and_reports_the_new_name() {
        let base = temp_collector_dir("zip_existing_name");
        let archive_dir = base.join("archives");
        fs::create_dir(&archive_dir).expect("create archive directory");
        let font = base.join("sample.ttf");
        fs::write(&font, b"FIRST FONT PAYLOAD").expect("seed first font");
        let mut provider = MockFontFileProvider::default();
        provider.add_full_font(
            FontSpec::new("Segoe UI", WEIGHT_NORMAL, false),
            vec![font.clone()],
        );
        let script = sample_script();
        let old_zip = archive_dir.join("fonts.zip");
        let seeded = run_fonts_collector(
            &script,
            &provider,
            CollectorAction::CopyToZip,
            Some(&archive_dir),
            None,
        )
        .expect("seed a valid ZIP");
        assert_eq!(seeded.zip_path.as_deref(), Some(old_zip.as_path()));
        let original = fs::read(&old_zip).expect("read original ZIP");
        fs::write(&font, b"NEW FICTITIOUS PAYLOAD").expect("change fake font payload");

        let collected = run_fonts_collector_localized(
            &script,
            &provider,
            CollectorAction::CopyToZip,
            Some(&archive_dir),
            None,
            true,
        )
        .expect("collect without replacing an archive");
        let second_zip = archive_dir.join("fonts (2).zip");
        assert_eq!(
            fs::read(&old_zip).expect("read old ZIP after collection"),
            original
        );
        assert_eq!(collected.zip_path.as_deref(), Some(second_zip.as_path()));
        assert!(collected.log.iter().any(|entry| {
            entry.severity == CollectorLogSeverity::Info
                && entry.message.contains("Đã giữ nguyên")
                && entry.message.contains("fonts.zip")
                && entry.message.contains("fonts (2).zip")
        }));
        let archive = fs::read(&second_zip).expect("read new ZIP");
        assert!(archive.starts_with(b"PK\x03\x04"));
        assert!(
            archive
                .windows(b"NEW FICTITIOUS PAYLOAD".len())
                .any(|w| w == b"NEW FICTITIOUS PAYLOAD")
        );

        let next = run_fonts_collector(
            &script,
            &provider,
            CollectorAction::CopyToZip,
            Some(&archive_dir),
            None,
        )
        .expect("skip both reserved ZIP filenames");
        assert_eq!(next.zip_path, Some(archive_dir.join("fonts (3).zip")));
        assert!(next.log.iter().any(|entry| {
            entry.severity == CollectorLogSeverity::Info
                && entry.message.contains("Kept the existing archive")
                && entry.message.contains("fonts (3).zip")
        }));
        assert_eq!(
            fs::read(&second_zip).expect("read ZIP after second collision"),
            archive
        );
        assert_eq!(
            fs::read_dir(&archive_dir)
                .expect("enumerate outputs")
                .count(),
            3
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn collector_zip_concurrent_explicit_destination_never_replaces() {
        let base = temp_collector_dir("zip_concurrent");
        let archive_dir = base.join("archives");
        fs::create_dir(&archive_dir).expect("create archive directory");
        let font = base.join("sample.ttf");
        fs::write(&font, [42; 128]).expect("seed font bytes");
        let mut provider = MockFontFileProvider::default();
        provider.add_full_font(FontSpec::new("Segoe UI", WEIGHT_NORMAL, false), vec![font]);
        let script = sample_script();
        let zip = archive_dir.join("Custom Archive.zip");

        let barrier = std::sync::Barrier::new(2);
        // Both collectors race for the same previously unoccupied filename.
        let collect = || {
            barrier.wait();
            run_fonts_collector(
                &script,
                &provider,
                CollectorAction::CopyToZip,
                Some(&zip),
                None,
            )
            .expect("publish ZIP")
            .zip_path
            .expect("published archive path")
        };
        let (first, second) = std::thread::scope(|scope| {
            let first = scope.spawn(collect);
            let second = collect();
            (first.join().expect("collector did not panic"), second)
        });
        assert_eq!(
            BTreeSet::from([first, second]),
            BTreeSet::from([zip.clone(), archive_dir.join("Custom Archive (2).zip")])
        );
        assert_eq!(
            fs::read(&zip).expect("read first ZIP"),
            fs::read(archive_dir.join("Custom Archive (2).zip")).expect("read second ZIP")
        );
        assert_eq!(
            fs::read_dir(&archive_dir)
                .expect("enumerate outputs")
                .count(),
            2
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn collector_zip_stream_error_preserves_old_file_and_cleans_stage() {
        let base = temp_collector_dir("zip_stream_failure");
        let dest = base.join("fonts.zip");
        fs::write(&dest, b"original archive bytes").expect("seed prior bytes");
        let good = base.join("sample.ttf");
        fs::write(&good, vec![42; 128 * 1024]).expect("seed fake font");
        let missing = base.join("missing.ttf");
        let result = write_store_zip_streaming(
            &dest,
            &[
                (good, "sample.ttf".into()),
                (missing.clone(), "missing.ttf".into()),
            ],
            None,
        );
        assert!(
            matches!(result, Err(FontsCollectorError::Io { path, source, .. })
            if path == missing && source.kind() == std::io::ErrorKind::NotFound)
        );
        assert_eq!(
            fs::read(&dest).expect("read preserved old bytes"),
            b"original archive bytes"
        );
        assert_eq!(
            fs::read_dir(&base)
                .expect("list after write failure")
                .count(),
            2
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn collector_worker_localizes_empty_and_unknown_style_warnings() {
        let no_events = parse_ass("[Script Info]\nScriptType: v4.00+\n").value;
        let no_text = ScriptFile::new_default();
        let mut unknown_style = sample_script();
        unknown_style
            .events_section_mut()
            .expect("sample contains Events")
            .events_mut()
            .next()
            .expect("sample contains a dialogue")
            .set_style("Fictitious style");
        let provider = MockFontFileProvider::default();
        for (script, en, vi) in [
            (
                &no_events,
                "the script has no [Events] section; no fonts were checked",
                "tệp phụ đề không có mục [Events]; chưa kiểm tra phông chữ nào",
            ),
            (
                &no_text,
                "no dialogue line contains visible text; no fonts were checked",
                "không có dòng thoại nào chứa văn bản hiển thị; chưa kiểm tra phông chữ nào",
            ),
            (
                &unknown_style,
                "line 1 uses undefined style `Fictitious style`; the default style's font was assumed",
                "dòng 1 dùng kiểu chưa định nghĩa `Fictitious style`; đã giả định dùng phông của kiểu mặc định",
            ),
        ] {
            for (is_vi, expected) in [(false, en), (true, vi)] {
                let checked = run_fonts_collector_localized(
                    script,
                    &provider,
                    CollectorAction::CheckOnly,
                    None,
                    None,
                    is_vi,
                )
                .expect("check fonts");
                assert!(
                    checked.log.iter().any(|entry| {
                        entry.severity == CollectorLogSeverity::Warning && entry.message == expected
                    }),
                    "missing {expected:?} in {:?}",
                    checked.log,
                );
            }
        }
    }

    #[test]
    fn collector_zip_cancel_at_publish_never_touches_the_old_archive() {
        let base = temp_collector_dir("zip_cancel_before_publish");
        let archive = base.join("fonts.zip");
        fs::write(&archive, b"prior archive bytes").expect("seed old archive");
        let (mut staged, staged_path) = create_zip_stage(&base)
            .expect("create staging file")
            .into_parts();
        staged
            .write_all(b"fake synced new ZIP bytes")
            .expect("write fake bytes");
        staged.sync_all().expect("sync staging file");
        drop(staged);
        let cancelled = AtomicBool::new(true);
        assert!(matches!(
            publish_staged_zip(staged_path, &archive, Some(&cancelled)),
            Err(FontsCollectorError::Cancelled)
        ));
        assert_eq!(
            fs::read(&archive).expect("read old archive"),
            b"prior archive bytes"
        );
        assert_eq!(
            fs::read_dir(&base)
                .expect("there should be no published or staged copy")
                .count(),
            1
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(windows)]
    #[test]
    fn collector_zip_windows_name_collision_preserves_original_case_and_bytes() {
        let base = temp_collector_dir("zip_case_collision");
        let old = base.join("Phông.ZIP");
        fs::write(&old, b"existing archive bytes").expect("seed old archive");
        let font = base.join("sample.ttf");
        fs::write(&font, b"fake font payload").expect("seed font bytes");
        let preferred = base.join("phông.zip");
        let actual = write_store_zip_streaming(&preferred, &[(font, "sample.ttf".into())], None)
            .expect("publish with the next available Windows filename");
        assert_eq!(actual, base.join("phông (2).zip"));
        assert_eq!(
            fs::read(&old).expect("read old archive"),
            b"existing archive bytes"
        );
        assert!(
            fs::read(&actual)
                .expect("read complete new archive")
                .starts_with(b"PK\x03\x04")
        );
        assert_eq!(fs::read_dir(&base).expect("stage was moved").count(), 3);
        let _ = fs::remove_dir_all(&base);
    }
    #[test]
    fn collector_empty_zip_leaves_existing_archive_unchanged() {
        let base = temp_collector_dir("zip_empty_existing");
        let archive_dir = base.join("archive");
        fs::create_dir(&archive_dir).expect("create archive directory");
        let font = base.join("segoeui.ttf");
        fs::write(&font, [42; 41]).expect("seed font fixture");
        let mut provider = MockFontFileProvider::default();
        provider.add_full_font(FontSpec::new("Segoe UI", WEIGHT_NORMAL, false), vec![font]);
        let script = sample_script();
        let archive = archive_dir.join("fonts.zip");

        // Create a valid, nonempty archive via the same entry point (despite one missing font).
        let seeded = run_fonts_collector(
            &script,
            &provider,
            CollectorAction::CopyToZip,
            Some(&archive_dir),
            None,
        )
        .expect("seed archive");
        assert_eq!(seeded.zip_path.as_deref(), Some(archive.as_path()));
        let before = fs::read(&archive).expect("read seed archive");
        assert_eq!(before.len(), 161);

        let empty = run_fonts_collector(
            &script,
            &MockFontFileProvider::default(),
            CollectorAction::CopyToZip,
            Some(&archive_dir),
            None,
        )
        .expect("inspect fonts with none available");
        let after = fs::read(&archive).expect("read archive after empty collection");
        assert_eq!(
            after.len(),
            before.len(),
            "empty collection replaced the archive"
        );
        assert_eq!(after, before);
        assert_eq!(
            fs::read_dir(&archive_dir)
                .expect("list archive directory")
                .count(),
            1
        );
        assert!(empty.zip_path.is_none());
        assert_eq!(empty.collected_files, [] as [PathBuf; 0]);
        assert_eq!(empty.report.missing_fonts.len(), 2);
        assert!(empty.log.iter().any(|entry| {
            entry.severity == CollectorLogSeverity::Warning
                && entry.message == "No font files to archive. No ZIP was created or changed."
        }));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn collector_empty_zip_does_not_create_destination() {
        let base = temp_collector_dir("zip_empty_new");
        let new_dir = base.join("new");
        let archive = new_dir.join("fonts.zip");
        let mut provider = MockFontFileProvider::default();
        provider.add_full_font(FontSpec::new("Segoe UI", WEIGHT_NORMAL, false), Vec::new());
        provider.add_full_font(FontSpec::new("Roboto", WEIGHT_BOLD, false), Vec::new());

        let result = run_fonts_collector_localized(
            &sample_script(),
            &provider,
            CollectorAction::CopyToZip,
            Some(&archive),
            None,
            true,
        )
        .expect("inspect fonts with no backing files");
        assert!(!archive.exists(), "empty collection created an archive");
        assert!(
            !new_dir.exists(),
            "empty collection created destination directory"
        );
        assert!(result.zip_path.is_none());
        assert_eq!(result.report.missing_fonts, [] as [crate::FontUsage; 0]);
        assert!(result.log.iter().any(|entry| {
            entry.severity == CollectorLogSeverity::Warning
                && entry.message
                    == "Không có tệp phông để đóng gói. Không tạo hay thay đổi tệp ZIP."
        }));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn collector_copy_to_zip_writes_valid_store_zip_and_attach_collects_bytes() {
        let base = temp_collector_dir("zip_attach");
        let font_src_dir = base.join("sys_fonts");
        fs::create_dir_all(&font_src_dir).expect("mkdir sys_fonts");
        let segoe_ttf = font_src_dir.join("segoeui.ttf");
        let roboto_ttf = font_src_dir.join("Roboto-Bold.ttf");
        let segoe_bytes = b"OTTO-SEGOE-FONT-PAYLOAD-1234567890";
        let roboto_bytes = b"TTF-ROBOTO-BOLD-PAYLOAD-ABCDEF";
        fs::write(&segoe_ttf, segoe_bytes).expect("write segoe");
        fs::write(&roboto_ttf, roboto_bytes).expect("write roboto");

        let mut provider = MockFontFileProvider::default();
        provider.add_full_font(
            FontSpec::new("Segoe UI", WEIGHT_NORMAL, false),
            vec![segoe_ttf],
        );
        provider.add_full_font(
            FontSpec::new("Roboto", WEIGHT_BOLD, false),
            vec![roboto_ttf],
        );
        let script = sample_script();

        // CopyToZip produces a valid readable ZIP archive.
        let zip_file = base.join("out").join("episode_fonts.zip");
        let res_zip = run_fonts_collector(
            &script,
            &provider,
            CollectorAction::CopyToZip,
            Some(&zip_file),
            None,
        )
        .expect("copy to zip");
        assert_eq!(res_zip.zip_path.as_deref(), Some(zip_file.as_path()));
        let raw_zip = fs::read(&zip_file).expect("read zip");

        // Parse local file headers and EOCD to validate ZIP structure, CRC32, and payloads.
        assert!(raw_zip.len() >= 22);
        let eocd_pos = raw_zip.len() - 22;
        assert_eq!(&raw_zip[eocd_pos..eocd_pos + 4], &[0x50, 0x4b, 0x05, 0x06]);
        let total_entries = u16::from_le_bytes([raw_zip[eocd_pos + 10], raw_zip[eocd_pos + 11]]);
        assert_eq!(total_entries, 2);

        let mut cursor = 0usize;
        let mut extracted: HashMap<String, Vec<u8>> = HashMap::new();
        for _ in 0..total_entries {
            assert_eq!(&raw_zip[cursor..cursor + 4], &[0x50, 0x4b, 0x03, 0x04]);
            let method = u16::from_le_bytes([raw_zip[cursor + 8], raw_zip[cursor + 9]]);
            assert_eq!(method, 0, "expected STORE method");
            let crc = u32::from_le_bytes([
                raw_zip[cursor + 14],
                raw_zip[cursor + 15],
                raw_zip[cursor + 16],
                raw_zip[cursor + 17],
            ]);
            let size = u32::from_le_bytes([
                raw_zip[cursor + 18],
                raw_zip[cursor + 19],
                raw_zip[cursor + 20],
                raw_zip[cursor + 21],
            ]) as usize;
            let name_len =
                u16::from_le_bytes([raw_zip[cursor + 26], raw_zip[cursor + 27]]) as usize;
            let extra_len =
                u16::from_le_bytes([raw_zip[cursor + 28], raw_zip[cursor + 29]]) as usize;
            let name_start = cursor + 30;
            let name = std::str::from_utf8(&raw_zip[name_start..name_start + name_len])
                .expect("utf8 name")
                .to_owned();
            let data_start = name_start + name_len + extra_len;
            let payload = raw_zip[data_start..data_start + size].to_vec();
            assert_eq!(crc32_ieee(&payload), crc, "CRC32 mismatch for {name}");
            extracted.insert(name, payload);
            cursor = data_start + size;
        }
        assert_eq!(
            extracted.get("segoeui.ttf").map(Vec::as_slice),
            Some(segoe_bytes.as_slice())
        );
        assert_eq!(
            extracted.get("Roboto-Bold.ttf").map(Vec::as_slice),
            Some(roboto_bytes.as_slice())
        );

        // AttachToSubtitles collects raw font bytes for `[Fonts]` embedding.
        let res_attach = run_fonts_collector(
            &script,
            &provider,
            CollectorAction::AttachToSubtitles,
            None,
            None,
        )
        .expect("attach to subtitles");
        assert_eq!(res_attach.attached_fonts.len(), 2);
        let attached_map: HashMap<&str, &[u8]> = res_attach
            .attached_fonts
            .iter()
            .map(|(n, b)| (n.as_str(), b.as_slice()))
            .collect();
        assert_eq!(
            attached_map.get("segoeui.ttf").copied(),
            Some(segoe_bytes.as_slice())
        );
        assert_eq!(
            attached_map.get("Roboto-Bold.ttf").copied(),
            Some(roboto_bytes.as_slice())
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn h03_h24_dedup_basenames_atomic_zip_and_symlink_and_codepoints() {
        let base = temp_collector_dir("h03_h24");
        let dir_a = base.join("a");
        let dir_b = base.join("b");
        fs::create_dir_all(&dir_a).unwrap();
        fs::create_dir_all(&dir_b).unwrap();
        let f1 = dir_a.join("Regular.ttf");
        let f2 = dir_b.join("Regular.ttf");
        fs::write(&f1, b"FONT-A-DATA").unwrap();
        fs::write(&f2, b"FONT-B-DIFFERENT").unwrap();

        let script = parse_ass(
            "[Script Info]\nScriptType: v4.00+\n\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Default,FontOne,48,&H00FFFFFF,&H0000FFFF,&H00000000,&H80000000,0,0,0,0,100,100,0,0,1,2,1,2,10,10,20,1\nStyle: Two,FontTwo,48,&H00FFFFFF,&H0000FFFF,&H00000000,&H80000000,0,0,0,0,100,100,0,0,1,2,1,2,10,10,20,1\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,字\nDialogue: 0,0:00:02.00,0:00:03.00,Two,,0,0,0,,B\n",
        )
        .value;

        let mut provider = MockFontFileProvider::default();
        provider.add_partial_font(
            FontSpec::new("FontOne", WEIGHT_NORMAL, false),
            "A",
            vec![f1],
        );
        provider.add_full_font(FontSpec::new("FontTwo", WEIGHT_NORMAL, false), vec![f2]);

        let folder = base.join("out_folder");
        let res_folder = run_fonts_collector(
            &script,
            &provider,
            CollectorAction::CopyToFolder,
            Some(&folder),
            None,
        )
        .expect("copy folder");
        assert_eq!(res_folder.collected_files.len(), 2);
        assert_eq!(
            fs::read(folder.join("Regular.ttf")).unwrap(),
            b"FONT-A-DATA"
        );
        assert_eq!(
            fs::read(folder.join("Regular_1.ttf")).unwrap(),
            b"FONT-B-DIFFERENT"
        );
        // Codepoint U+5B57 and line number appear in missing-glyph diagnostic.
        assert!(
            res_folder
                .log
                .iter()
                .any(|e| e.message.contains("U+5B57") && e.message.contains('1'))
        );

        let zip_path = base.join("out.zip");
        run_fonts_collector(
            &script,
            &provider,
            CollectorAction::CopyToZip,
            Some(&zip_path),
            None,
        )
        .expect("zip");
        let raw_zip = fs::read(&zip_path).unwrap();
        let eocd_pos = raw_zip.len() - 22;
        let total = u16::from_le_bytes([raw_zip[eocd_pos + 10], raw_zip[eocd_pos + 11]]);
        assert_eq!(total, 2);
        assert!(
            raw_zip
                .windows(b"Regular_1.ttf".len())
                .any(|w| w == b"Regular_1.ttf")
        );

        // SymlinkToFolder produces usable font files (via symlink or copy fallback).
        let link_dir = base.join("sym_folder");
        let res_sym = run_fonts_collector(
            &script,
            &provider,
            CollectorAction::SymlinkToFolder,
            Some(&link_dir),
            None,
        )
        .expect("symlink folder");
        assert_eq!(res_sym.collected_files.len(), 2);
        assert_eq!(
            fs::read(link_dir.join("Regular.ttf")).unwrap(),
            b"FONT-A-DATA"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn w14_p0_copy_and_symlink_into_source_dir_preserve_source_files_and_unicode_dedup() {
        let base = temp_collector_dir("w14_same_file");
        let shared_dir = base.join("project_fonts");
        fs::create_dir_all(&shared_dir).expect("mkdir shared");
        let font_path = shared_dir.join("SourceFont.ttf");
        let payload = b"ORIGINAL-PROJECT-LOCAL-FONT-BYTES";
        fs::write(&font_path, payload).expect("write font");
        let saved_script = shared_dir.join("ep.ass");

        let script = parse_ass(
            "[Script Info]\nScriptType: v4.00+\n\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Default,LocalFont,48,&H00FFFFFF,&H0000FFFF,&H00000000,&H80000000,0,0,0,0,100,100,0,0,1,2,1,2,10,10,20,1\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,Hello\n",
        )
        .value;

        let mut provider = MockFontFileProvider::default();
        provider.add_full_font(
            FontSpec::new("LocalFont", WEIGHT_NORMAL, false),
            vec![font_path.clone()],
        );

        let sym_res = run_fonts_collector(
            &script,
            &provider,
            CollectorAction::SymlinkToFolder,
            Some(&shared_dir),
            None,
        )
        .expect("symlink into source dir must succeed without deleting source");
        assert_eq!(sym_res.collected_files.len(), 1);
        assert_eq!(fs::read(&font_path).expect("source still exists"), payload);

        let copy_res = run_fonts_collector(
            &script,
            &provider,
            CollectorAction::CopyToFolder,
            Some(&shared_dir),
            None,
        )
        .expect("copy into source dir must succeed without sharing violation");
        assert_eq!(copy_res.collected_files.len(), 1);
        assert_eq!(fs::read(&font_path).expect("source still intact"), payload);

        let script_res = run_fonts_collector(
            &script,
            &provider,
            CollectorAction::CopyToScriptFolder,
            None,
            Some(&saved_script),
        )
        .expect("copy to script folder holding source font must succeed");
        assert_eq!(script_res.collected_files.len(), 1);
        assert_eq!(fs::read(&font_path).expect("source still intact"), payload);

        // Non-ASCII Unicode case folding (`Ü` vs `ü`) must deduplicate cleanly on case-insensitive FS.
        let plan = dedup_target_filenames(&[
            base.join("a").join("Ünicode.ttf"),
            base.join("b").join("ünicode.ttf"),
            base.join("c").join("ÜNICODE.ttf"),
        ])
        .expect("dedup unicode");
        assert_eq!(plan[0].1, "Ünicode.ttf");
        assert_eq!(plan[1].1, "ünicode_1.ttf");
        assert_eq!(plan[2].1, "ÜNICODE_2.ttf");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn w14_dest_dir_resident_font_is_never_overwritten_by_earlier_colliding_source() {
        for (tag, action) in [
            ("copy", CollectorAction::CopyToFolder),
            ("symlink", CollectorAction::SymlinkToFolder),
        ] {
            let base = temp_collector_dir(&format!("w14_dest_prio_{tag}"));
            let dir_a = base.join("dir_a");
            let dir_b = base.join("dir_b");
            fs::create_dir_all(&dir_a).expect("mkdir dir_a");
            fs::create_dir_all(&dir_b).expect("mkdir dir_b");

            let in_a = dir_a.join("Test.ttf");
            let in_b = dir_b.join("Test.ttf");
            fs::write(&in_a, b"ORIGINAL-FONT-IN-DEST-DIR").expect("write dir_a/Test.ttf");
            fs::write(&in_b, b"EXTERNAL-COLLIDING-FONT-IN-DIR-B").expect("write dir_b/Test.ttf");

            let script = parse_ass(
                "[Script Info]\nScriptType: v4.00+\n\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: First,FontB,48,&H00FFFFFF,&H0000FFFF,&H00000000,&H80000000,0,0,0,0,100,100,0,0,1,2,1,2,10,10,20,1\nStyle: Second,FontA,48,&H00FFFFFF,&H0000FFFF,&H00000000,&H80000000,0,0,0,0,100,100,0,0,1,2,1,2,10,10,20,1\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:01.00,First,,0,0,0,,B\nDialogue: 0,0:00:01.00,0:00:02.00,Second,,0,0,0,,A\n",
            )
            .value;

            let mut provider = MockFontFileProvider::default();
            // Register FontB first so `resolve_source_font_files` yields `[dir_b/Test.ttf, dir_a/Test.ttf]`.
            provider.add_full_font(FontSpec::new("FontB", WEIGHT_NORMAL, false), vec![in_b]);
            provider.add_full_font(
                FontSpec::new("FontA", WEIGHT_NORMAL, false),
                vec![in_a.clone()],
            );

            let res = run_fonts_collector(&script, &provider, action, Some(&dir_a), None)
                .expect("collect into dir_a");
            assert_eq!(res.collected_files.len(), 2);
            assert_eq!(
                fs::read(dir_a.join("Test.ttf")).expect("read dir_a/Test.ttf"),
                b"ORIGINAL-FONT-IN-DEST-DIR",
                "{tag}: existing font in dest_dir must never be overwritten"
            );
            assert_eq!(
                fs::read(dir_a.join("Test_1.ttf")).expect("read dir_a/Test_1.ttf"),
                b"EXTERNAL-COLLIDING-FONT-IN-DIR-B",
                "{tag}: colliding external font must be renamed to Test_1.ttf"
            );

            let _ = fs::remove_dir_all(&base);
        }
    }

    #[test]
    fn w14_6b_ui_152_fonts_collector_cancellable_stops_cleanly() {
        let base = temp_collector_dir("w14_cancel");
        let font_file = base.join("Font.ttf");
        fs::write(&font_file, b"FONTBYTES").expect("write font");
        let script = parse_ass(
            "[Script Info]\nScriptType: v4.00+\n\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Default,TestFont,48,&H00FFFFFF,&H0000FFFF,&H00000000,&H80000000,0,0,0,0,100,100,0,0,1,2,1,2,10,10,20,1\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,Hi\n",
        )
        .value;
        let mut provider = MockFontFileProvider::default();
        provider.add_full_font(
            FontSpec::new("TestFont", WEIGHT_NORMAL, false),
            vec![font_file],
        );

        let cancel = AtomicBool::new(true);
        let zip_dest = base.join("out.zip");
        let err = run_fonts_collector_localized_cancellable(
            &script,
            &provider,
            CollectorAction::CopyToZip,
            Some(&zip_dest),
            None,
            false,
            Some(&cancel),
        )
        .unwrap_err();
        assert!(matches!(err, FontsCollectorError::Cancelled));
        assert!(!zip_dest.exists());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn file_new09_fonts_collector_error_localizes_all_six_variants_in_vi() {
        let cat_vi = collector_catalog(true);
        let invalid_path = PathBuf::from("fonts/bad_font_leaf/.");
        let variants = [
            FontsCollectorError::ScriptNotSaved,
            FontsCollectorError::MissingDestination,
            FontsCollectorError::InvalidFontPath {
                path: invalid_path.clone(),
            },
            FontsCollectorError::ZipLimitExceeded {
                entry: "GiantFont.ttf".to_owned(),
            },
            FontsCollectorError::Cancelled,
        ];
        for err in &variants {
            let vi = err.localized_message(true);
            assert_ne!(
                vi,
                err.to_string(),
                "Vietnamese localized_message must not leak raw English Display for {err:?}"
            );
        }
        assert_eq!(
            FontsCollectorError::ScriptNotSaved.localized_message(true),
            cat_vi
                .get("err-fonts-script-unsaved")
                .expect("err-fonts-script-unsaved in vi.ftl")
        );
        assert_eq!(
            FontsCollectorError::MissingDestination.localized_message(true),
            cat_vi
                .get("err-fonts-missing-dest")
                .expect("err-fonts-missing-dest in vi.ftl")
        );
        let cat_en = i18n_catalog::Catalog::for_locale(i18n_catalog::Locale::En);
        let mut expected_invalid_vi = String::new();
        assert!(cat_vi.format_into(
            "dlg-fonts-err-invalid-path",
            &[("path", invalid_path.display().to_string().as_str())],
            &mut expected_invalid_vi,
        ));
        assert_eq!(
            FontsCollectorError::InvalidFontPath {
                path: invalid_path.clone()
            }
            .localized_message(true),
            expected_invalid_vi
        );
        let mut expected_invalid_en = String::new();
        assert!(cat_en.format_into(
            "dlg-fonts-err-invalid-path",
            &[("path", invalid_path.display().to_string().as_str())],
            &mut expected_invalid_en,
        ));
        assert_eq!(
            FontsCollectorError::InvalidFontPath { path: invalid_path }.localized_message(false),
            expected_invalid_en
        );

        let mut expected_zip_vi = String::new();
        assert!(cat_vi.format_into(
            "dlg-fonts-err-zip-limit",
            &[("entry", "GiantFont.ttf")],
            &mut expected_zip_vi,
        ));
        assert_eq!(
            FontsCollectorError::ZipLimitExceeded {
                entry: "GiantFont.ttf".to_owned(),
            }
            .localized_message(true),
            expected_zip_vi
        );
        let mut expected_zip_en = String::new();
        assert!(cat_en.format_into(
            "dlg-fonts-err-zip-limit",
            &[("entry", "GiantFont.ttf")],
            &mut expected_zip_en,
        ));
        assert_eq!(
            FontsCollectorError::ZipLimitExceeded {
                entry: "GiantFont.ttf".to_owned(),
            }
            .localized_message(false),
            expected_zip_en
        );
        assert_eq!(
            FontsCollectorError::Cancelled.localized_message(true),
            cat_vi
                .get("status-fonts-collector-cancelled")
                .expect("status-fonts-collector-cancelled in vi.ftl")
        );
    }
}
