//! Cross-platform Win32 long-path, Shell parsing-path, filter-spec, and filename helpers.

use std::borrow::Cow;
use std::path::PathBuf;

/// Length threshold (in UTF-16 code units) at which Win32 paths should carry the `\\?\`
/// extended-length prefix so standard `CreateFileW` / `std::fs` APIs work even when registry
/// `LongPathsEnabled` is disabled (`MAX_PATH - 12` safety margin).
pub(crate) const WIN32_EXTENDED_THRESHOLD: usize = 248;

/// Extracts a safe leaf file name for `IFileDialog::SetFileName`, discarding directory prefixes
/// and rejecting interior NUL bytes or `.` / `..` traversals.
#[must_use]
pub(crate) fn sanitize_suggested_file_name(name: &str) -> &str {
    if name.as_bytes().contains(&0) {
        return "";
    }
    let leaf = name
        .rsplit(['/', '\\'])
        .map(str::trim)
        .find(|seg| !seg.is_empty())
        .unwrap_or("");
    if matches!(leaf, "." | "..") { "" } else { leaf }
}

/// Formats a Win32 `COMDLG_FILTERSPEC::pszSpec` semicolon-delimited wildcard pattern (e.g.
/// `"*.ass;*.ssa"`), falling back to `"*.*"` when no valid extension is supplied.
#[must_use]
pub(crate) fn build_filter_pattern(extensions: &[&str]) -> String {
    let mut pattern = String::new();
    for raw in extensions {
        let cleaned = raw.trim().trim_start_matches('*').trim_start_matches('.');
        if cleaned.is_empty() || cleaned.as_bytes().contains(&0) {
            continue;
        }
        if !pattern.is_empty() {
            pattern.push(';');
        }
        pattern.push_str("*.");
        pattern.push_str(cleaned);
    }
    if pattern.is_empty() {
        pattern.push_str("*.*");
    }
    pattern
}

/// Returns the first non-wildcard extension from `filters` suitable for `SetDefaultExtension`.
#[must_use]
pub(crate) fn first_default_extension<'a>(filters: &[(&str, &[&'a str])]) -> Option<&'a str> {
    filters
        .iter()
        .flat_map(|(_, exts)| exts.iter().copied())
        .map(|ext| ext.trim().trim_start_matches('*').trim_start_matches('.'))
        .find(|ext| {
            !ext.is_empty()
                && !ext.as_bytes().contains(&0)
                && !ext.contains(['*', '?', ';', '/', '\\'])
        })
}

/// Strips a safe Win32 extended-length prefix (`\\?\C:\...` -> `C:\...`,
/// `\\?\UNC\server\share\...` -> `\\server\share\...`) while preserving device/volume paths.
#[must_use]
pub(crate) fn strip_win32_verbatim_prefix_str(raw: &str) -> Cow<'_, str> {
    let Some(after_prefix) = raw.strip_prefix(r"\\?\") else {
        return Cow::Borrowed(raw);
    };
    if after_prefix.len() >= 4 && after_prefix.as_bytes()[..4].eq_ignore_ascii_case(b"unc\\") {
        let unc_tail = &after_prefix[4..];
        let mut out = String::with_capacity(2 + unc_tail.len());
        out.push_str(r"\\");
        out.push_str(unc_tail);
        return Cow::Owned(out);
    }
    let bytes = after_prefix.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Cow::Borrowed(after_prefix);
    }
    Cow::Borrowed(raw)
}

fn clean_segments<'a>(rest: &'a str, root_sep: bool, base: &str) -> String {
    let mut stack: Vec<&'a str> = Vec::new();
    for seg in rest.split('\\') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            stack.pop();
        } else {
            stack.push(seg);
        }
    }
    let mut out = String::with_capacity(base.len() + rest.len() + 2);
    out.push_str(base);
    if !stack.is_empty() {
        if !root_sep && !out.ends_with('\\') {
            out.push('\\');
        }
        for (idx, seg) in stack.iter().enumerate() {
            if idx > 0 {
                out.push('\\');
            }
            out.push_str(seg);
        }
    }
    out
}

/// Lexically normalizes an absolute Win32 path (`C:\...` or `\\server\share\...`, with or
/// without `\\?\` / forward slashes) into standard Win32 syntax without `\\?\`.
#[must_use]
pub(crate) fn normalize_win32_abs_str(raw: &str) -> Option<String> {
    if raw.is_empty() || raw.as_bytes().contains(&0) {
        return None;
    }
    let unprefixed = strip_win32_verbatim_prefix_str(raw);
    if unprefixed.starts_with(r"\\.\")
        || unprefixed.starts_with(r"\\?\")
        || unprefixed.starts_with("//./")
        || unprefixed.starts_with("//?/")
    {
        return None;
    }
    let slash_fixed: Cow<'_, str> = if unprefixed.contains('/') {
        Cow::Owned(unprefixed.replace('/', r"\"))
    } else {
        unprefixed
    };
    let s = slash_fixed.as_ref();
    if let Some(unc_body) = s.strip_prefix(r"\\") {
        let mut parts = unc_body.split('\\').filter(|seg| !seg.is_empty());
        let server = parts.next()?;
        let share = parts.next()?;
        if matches!(server, "." | "..") || matches!(share, "." | "..") {
            return None;
        }
        let consumed = 2 + server.len() + 1 + share.len();
        let rest = s.get(consumed..).unwrap_or("");
        let root = format!(r"\\{server}\{share}");
        return Some(clean_segments(rest, false, &root));
    }
    let b = s.as_bytes();
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        // Reject drive-relative syntax like `C:foo.ass`.
        if b.len() > 2 && b[2] != b'\\' {
            return None;
        }
        let drive_byte = char::from(b[0]);
        let root = format!("{drive_byte}:\\");
        let rest = s.get(3..).unwrap_or("");
        return Some(clean_segments(rest, true, &root));
    }
    None
}

/// Converts a directory path string into standard Shell parsing form (`C:\...` or
/// `\\server\share\...`, stripping `\\?\` and resolving `.` / `..`) for
/// `SHCreateItemFromParsingName`.
#[must_use]
pub(crate) fn to_shell_parsing_path_str(raw: &str) -> Option<String> {
    normalize_win32_abs_str(raw)
}

/// Converts a clean or verbatim Win32 path string into extended-length form (`\\?\C:\...` or
/// `\\?\UNC\server\share\...`) when its normalized UTF-16 length meets or exceeds
/// [`WIN32_EXTENDED_THRESHOLD`].
#[must_use]
pub(crate) fn to_win32_extended_path_str(raw: &str) -> Cow<'_, str> {
    if raw.starts_with(r"\\?\") || raw.starts_with(r"\\.\") {
        return Cow::Borrowed(raw);
    }
    let Some(clean) = normalize_win32_abs_str(raw) else {
        return Cow::Borrowed(raw);
    };
    if clean.encode_utf16().count() < WIN32_EXTENDED_THRESHOLD {
        return Cow::Borrowed(raw);
    }
    if let Some(unc_tail) = clean.strip_prefix(r"\\") {
        return Cow::Owned(format!(r"\\?\UNC\{unc_tail}"));
    }
    Cow::Owned(format!(r"\\?\{clean}"))
}

/// Normalizes a path returned by a Windows COM file dialog:
/// - short paths (`< 248` UTF-16 units) strip safe `\\?\` / `\\?\UNC\` prefixes so UI display
///   and external C/C++ tools see standard paths;
/// - long paths (`>= 248` UTF-16 units) carry `\\?\` / `\\?\UNC\` so `std::fs` succeeds even
///   when Windows `LongPathsEnabled` is disabled in the registry.
#[must_use]
pub(crate) fn normalize_dialog_result_path(raw: PathBuf) -> PathBuf {
    let Some(raw_str) = raw.to_str() else {
        return raw;
    };
    let unprefixed = strip_win32_verbatim_prefix_str(raw_str);
    if unprefixed.encode_utf16().count() < WIN32_EXTENDED_THRESHOLD {
        return match unprefixed {
            Cow::Borrowed(s) if s.len() == raw_str.len() => raw,
            Cow::Borrowed(s) => PathBuf::from(s),
            Cow::Owned(s) => PathBuf::from(s),
        };
    }
    match to_win32_extended_path_str(&unprefixed) {
        Cow::Borrowed(s) => {
            if s.len() == raw_str.len() && s == raw_str {
                raw
            } else {
                PathBuf::from(s)
            }
        }
        Cow::Owned(s) => PathBuf::from(s),
    }
}

/// Converts a directory [`Path`] into Shell parsing form (`C:\...` or `\\server\share\...`),
/// resolving relative paths first when possible.
#[cfg(windows)]
#[must_use]
pub(crate) fn path_to_shell_parsing_string(dir: &std::path::Path) -> Option<String> {
    let abs: Cow<'_, std::path::Path> = if dir.is_absolute() {
        Cow::Borrowed(dir)
    } else {
        std::path::absolute(dir)
            .map(Cow::Owned)
            .unwrap_or(Cow::Borrowed(dir))
    };
    abs.to_str().and_then(to_shell_parsing_path_str)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn item_b_long_local_and_unc_paths_normalize_cleanly() {
        let deep_folder = "segment_0123456789/".repeat(18);
        let deep_local = format!("C:/subs/{deep_folder}./long-copy.ass");
        assert!(deep_local.len() > 300);

        let shell_local = to_shell_parsing_path_str(&deep_local).expect("shell path");
        assert!(!shell_local.starts_with(r"\\?\"));
        assert!(!shell_local.contains('/'));
        assert!(!shell_local.contains(r"\.\"));
        assert!(shell_local.starts_with(r"C:\subs\"));
        assert!(shell_local.ends_with(r"\long-copy.ass"));

        let extended = to_win32_extended_path_str(&deep_local);
        assert!(extended.starts_with(r"\\?\C:\subs\"), "{extended}");
        assert!(extended.ends_with(r"\long-copy.ass"), "{extended}");
        assert_eq!(
            to_shell_parsing_path_str(&extended),
            Some(shell_local.clone())
        );

        let norm_long = normalize_dialog_result_path(PathBuf::from(&shell_local));
        assert_eq!(norm_long, PathBuf::from(extended.as_ref()));
        assert_eq!(normalize_dialog_result_path(norm_long.clone()), norm_long);

        let unc_deep = format!(r"\\?\unc\media-nas\anime\{}ep01.mkv", "sub/".repeat(75));
        assert!(unc_deep.len() > 300);
        let shell_unc = to_shell_parsing_path_str(&unc_deep).expect("unc shell path");
        assert!(shell_unc.starts_with(r"\\media-nas\anime\"), "{shell_unc}");
        let ext_unc = to_win32_extended_path_str(&shell_unc);
        assert!(
            ext_unc.starts_with(r"\\?\UNC\media-nas\anime\"),
            "{ext_unc}"
        );

        // Short paths keep clean standard form without `\\?\`.
        let short_prefixed = PathBuf::from(r"\\?\C:\subs\short.ass");
        assert_eq!(
            normalize_dialog_result_path(short_prefixed),
            PathBuf::from(r"C:\subs\short.ass")
        );

        // Device/volume namespaces are never stripped by accident.
        assert_eq!(
            strip_win32_verbatim_prefix_str(r"\\?\Volume{1234}\file.ass"),
            r"\\?\Volume{1234}\file.ass"
        );
        assert!(to_shell_parsing_path_str(r"\\.\pipe\sub").is_none());
        assert!(to_shell_parsing_path_str(r"C:relative.ass").is_none());
    }

    #[test]
    fn item_b_filter_patterns_default_ext_and_filename_sanitization() {
        assert_eq!(
            build_filter_pattern(&["ass", ".ssa", "*.srt", "", "encore.txt"]),
            "*.ass;*.ssa;*.srt;*.encore.txt"
        );
        assert_eq!(build_filter_pattern(&[]), "*.*");
        assert_eq!(
            first_default_extension(&[("All", &["*", "ass", "srt"])]),
            Some("ass")
        );
        assert_eq!(first_default_extension(&[("All", &[])]), None);
        assert_eq!(
            sanitize_suggested_file_name(r"dir/sub\script.ass"),
            "script.ass"
        );
        assert_eq!(sanitize_suggested_file_name(".."), "");
        assert_eq!(sanitize_suggested_file_name("bad\0name.ass"), "");
    }
}
