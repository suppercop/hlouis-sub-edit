//! Aegisub 3.5.1 Fonts Collector backend: checks font availability and per-character glyph
//! coverage (reporting missing fonts and missing glyphs with [`CollectorLogSeverity::Error`]),
//! and collects font files to a folder, script folder, standard uncompressed ZIP archive, or
//! in-memory byte buffers ready for `[Fonts]` attachment.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use ass_core::ScriptFile;
use thiserror::Error;

use crate::{FontCheckReport, FontProvider, FontSpec, MockFontProvider, check_fonts};

/// Action to execute in the Fonts Collector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CollectorAction {
    /// Only check font availability and glyph coverage without copying or attaching files.
    CheckOnly,
    /// Copy all required font files into the specified destination folder.
    CopyToFolder,
    /// Copy all required font files into the saved subtitle script's parent directory.
    CopyToScriptFolder,
    /// Package all required font files into a standard uncompressed (STORE) ZIP archive.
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
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// Result of running [`run_fonts_collector`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollectorResult {
    pub report: FontCheckReport,
    pub log: Vec<CollectorLogEntry>,
    pub collected_files: Vec<PathBuf>,
    pub attached_fonts: Vec<(String, Vec<u8>)>,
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

fn build_collector_diagnostics(report: &FontCheckReport, vi: bool) -> Vec<CollectorLogEntry> {
    let mut log = Vec::new();

    for warning in &report.warnings {
        push_log(&mut log, CollectorLogSeverity::Warning, warning.to_string());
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
            let chars_str: String = missing_chars.iter().collect();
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

fn copy_font_files_to_dir(
    source_files: &[PathBuf],
    dest_dir: &Path,
    log: &mut Vec<CollectorLogEntry>,
    vi: bool,
) -> Result<Vec<PathBuf>, FontsCollectorError> {
    fs::create_dir_all(dest_dir).map_err(|source| FontsCollectorError::Io {
        path: dest_dir.to_path_buf(),
        source,
    })?;
    let mut copied = Vec::with_capacity(source_files.len());
    for src in source_files {
        let file_name = src
            .file_name()
            .ok_or_else(|| FontsCollectorError::InvalidFontPath { path: src.clone() })?;
        let target = dest_dir.join(file_name);
        fs::copy(src, &target).map_err(|source| FontsCollectorError::Io {
            path: target.clone(),
            source,
        })?;
        let fname = file_name.to_string_lossy();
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

/// Computes standard IEEE 802.3 CRC-32 used by ZIP archives.
fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

/// Writes a standard uncompressed (STORE, method 0) ZIP archive with UTF-8 filenames and valid
/// IEEE 802.3 CRC-32 checksums using zero external dependencies.
fn write_store_zip(
    zip_dest: &Path,
    entries: &[(String, Vec<u8>)],
) -> Result<(), FontsCollectorError> {
    // Fixed DOS timestamp: 2026-01-01 00:00:00 (deterministic output).
    const DOS_TIME: u16 = 0;
    const DOS_DATE: u16 = (46 << 9) | (1 << 5) | 1;
    const UTF8_FLAG: u16 = 0x0800;

    if let Some(parent) = zip_dest.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|source| FontsCollectorError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }

    let mut archive = Vec::new();
    let mut central_dir = Vec::new();
    let entry_count =
        u16::try_from(entries.len()).map_err(|_| FontsCollectorError::ZipLimitExceeded {
            entry: "archive entry count".to_owned(),
        })?;

    for (name, data) in entries {
        let name_bytes = name.as_bytes();
        let name_len =
            u16::try_from(name_bytes.len()).map_err(|_| FontsCollectorError::ZipLimitExceeded {
                entry: name.clone(),
            })?;
        let data_len =
            u32::try_from(data.len()).map_err(|_| FontsCollectorError::ZipLimitExceeded {
                entry: name.clone(),
            })?;
        let local_offset =
            u32::try_from(archive.len()).map_err(|_| FontsCollectorError::ZipLimitExceeded {
                entry: name.clone(),
            })?;
        let crc = crc32_ieee(data);

        // Local file header (30 bytes + filename + data).
        archive.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        archive.extend_from_slice(&20u16.to_le_bytes()); // version needed to extract (2.0)
        archive.extend_from_slice(&UTF8_FLAG.to_le_bytes());
        archive.extend_from_slice(&0u16.to_le_bytes()); // compression method: 0 (STORE)
        archive.extend_from_slice(&DOS_TIME.to_le_bytes());
        archive.extend_from_slice(&DOS_DATE.to_le_bytes());
        archive.extend_from_slice(&crc.to_le_bytes());
        archive.extend_from_slice(&data_len.to_le_bytes()); // compressed size
        archive.extend_from_slice(&data_len.to_le_bytes()); // uncompressed size
        archive.extend_from_slice(&name_len.to_le_bytes());
        archive.extend_from_slice(&0u16.to_le_bytes()); // extra field length
        archive.extend_from_slice(name_bytes);
        archive.extend_from_slice(data);

        // Central directory file header (46 bytes + filename).
        central_dir.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central_dir.extend_from_slice(&20u16.to_le_bytes()); // version made by
        central_dir.extend_from_slice(&20u16.to_le_bytes()); // version needed
        central_dir.extend_from_slice(&UTF8_FLAG.to_le_bytes());
        central_dir.extend_from_slice(&0u16.to_le_bytes()); // compression method: 0 (STORE)
        central_dir.extend_from_slice(&DOS_TIME.to_le_bytes());
        central_dir.extend_from_slice(&DOS_DATE.to_le_bytes());
        central_dir.extend_from_slice(&crc.to_le_bytes());
        central_dir.extend_from_slice(&data_len.to_le_bytes());
        central_dir.extend_from_slice(&data_len.to_le_bytes());
        central_dir.extend_from_slice(&name_len.to_le_bytes());
        central_dir.extend_from_slice(&0u16.to_le_bytes()); // extra field length
        central_dir.extend_from_slice(&0u16.to_le_bytes()); // file comment length
        central_dir.extend_from_slice(&0u16.to_le_bytes()); // disk number start
        central_dir.extend_from_slice(&0u16.to_le_bytes()); // internal file attributes
        central_dir.extend_from_slice(&0u32.to_le_bytes()); // external file attributes
        central_dir.extend_from_slice(&local_offset.to_le_bytes());
        central_dir.extend_from_slice(name_bytes);
    }

    let cd_offset =
        u32::try_from(archive.len()).map_err(|_| FontsCollectorError::ZipLimitExceeded {
            entry: "central directory offset".to_owned(),
        })?;
    let cd_size =
        u32::try_from(central_dir.len()).map_err(|_| FontsCollectorError::ZipLimitExceeded {
            entry: "central directory size".to_owned(),
        })?;
    archive.extend_from_slice(&central_dir);

    // End of central directory record (22 bytes).
    archive.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    archive.extend_from_slice(&0u16.to_le_bytes()); // number of this disk
    archive.extend_from_slice(&0u16.to_le_bytes()); // disk with start of central directory
    archive.extend_from_slice(&entry_count.to_le_bytes());
    archive.extend_from_slice(&entry_count.to_le_bytes());
    archive.extend_from_slice(&cd_size.to_le_bytes());
    archive.extend_from_slice(&cd_offset.to_le_bytes());
    archive.extend_from_slice(&0u16.to_le_bytes()); // comment length

    fs::write(zip_dest, &archive).map_err(|source| FontsCollectorError::Io {
        path: zip_dest.to_path_buf(),
        source,
    })?;
    Ok(())
}

fn read_font_entries(
    source_files: &[PathBuf],
) -> Result<Vec<(String, Vec<u8>)>, FontsCollectorError> {
    let mut entries = Vec::with_capacity(source_files.len());
    for src in source_files {
        let name = src
            .file_name()
            .ok_or_else(|| FontsCollectorError::InvalidFontPath { path: src.clone() })?
            .to_string_lossy()
            .into_owned();
        let bytes = fs::read(src).map_err(|source| FontsCollectorError::Io {
            path: src.clone(),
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
///   (or `destination/fonts.zip` if `destination` is an existing directory).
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
    match action {
        CollectorAction::CheckOnly | CollectorAction::AttachToSubtitles => {}
        CollectorAction::CopyToFolder | CollectorAction::CopyToZip => {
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

    let report = check_fonts(script, provider);
    let mut log = build_collector_diagnostics(&report, vi);
    let source_files = resolve_source_font_files(&report, provider, action, &mut log, vi);
    let mut collected_files = Vec::new();
    let mut attached_fonts = Vec::new();
    let mut zip_path = None;

    match action {
        CollectorAction::CheckOnly => {}
        CollectorAction::CopyToFolder => {
            let dest_dir = destination.ok_or(FontsCollectorError::MissingDestination)?;
            collected_files = copy_font_files_to_dir(&source_files, dest_dir, &mut log, vi)?;
        }
        CollectorAction::CopyToScriptFolder => {
            let sp = script_path.ok_or(FontsCollectorError::ScriptNotSaved)?;
            let dest_dir = sp
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            collected_files = copy_font_files_to_dir(&source_files, dest_dir, &mut log, vi)?;
        }
        CollectorAction::CopyToZip => {
            let dest = destination.ok_or(FontsCollectorError::MissingDestination)?;
            let archive_path = if dest.is_dir() {
                dest.join("fonts.zip")
            } else {
                dest.to_path_buf()
            };
            let entries = read_font_entries(&source_files)?;
            write_store_zip(&archive_path, &entries)?;
            for (name, _) in &entries {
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
            let entries = read_font_entries(&source_files)?;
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
    use std::sync::atomic::{AtomicU64, Ordering};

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
}
