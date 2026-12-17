//! Unified subtitle format readers and writers matching Aegisub 3.5.1 plus `WebVTT`.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

pub mod ass;
pub mod ebu_stl;
pub mod encore;
mod ext_encodings;
pub mod microdvd;
mod non_ass;
pub mod srt;
pub mod ssa;
pub mod transtation;
pub mod ttxt;
pub mod txt;
pub mod vtt;

use ass_core::{ScriptFile, decode_bytes_cow};
use encoding_rs::{
    BIG5, EUC_JP, EUC_KR, Encoding, GB18030, GBK, IBM866, ISO_2022_JP, ISO_8859_2, ISO_8859_3,
    ISO_8859_4, ISO_8859_5, ISO_8859_6, ISO_8859_7, ISO_8859_8, ISO_8859_8_I, ISO_8859_10,
    ISO_8859_13, ISO_8859_14, ISO_8859_15, ISO_8859_16, KOI8_R, KOI8_U, MACINTOSH, SHIFT_JIS,
    UTF_8, UTF_16BE, UTF_16LE, WINDOWS_874, WINDOWS_1250, WINDOWS_1251, WINDOWS_1252, WINDOWS_1253,
    WINDOWS_1254, WINDOWS_1255, WINDOWS_1256, WINDOWS_1257, WINDOWS_1258,
};
use std::borrow::Cow;
use thiserror::Error;

/// Supported subtitle file formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SubtitleFormat {
    Ass,
    Ssa,
    Srt,
    MicroDvd,
    PlainText,
    Ttxt,
    WebVtt,
    EbuStl,
    Encore,
    TranStation,
}

impl SubtitleFormat {
    /// Detects a [`SubtitleFormat`] from a file extension (with or without leading `.`, ASCII
    /// case-insensitive), including compound extensions `encore.txt` and `transtation.txt`.
    #[must_use]
    pub fn from_extension(ext: &str) -> Option<Self> {
        let clean = ext.trim().trim_start_matches('.');
        if clean.eq_ignore_ascii_case("ass") {
            Some(Self::Ass)
        } else if clean.eq_ignore_ascii_case("ssa") {
            Some(Self::Ssa)
        } else if clean.eq_ignore_ascii_case("srt") {
            Some(Self::Srt)
        } else if clean.eq_ignore_ascii_case("sub") {
            Some(Self::MicroDvd)
        } else if clean.eq_ignore_ascii_case("encore.txt") {
            Some(Self::Encore)
        } else if clean.eq_ignore_ascii_case("transtation.txt") {
            Some(Self::TranStation)
        } else if clean.eq_ignore_ascii_case("txt") {
            Some(Self::PlainText)
        } else if clean.eq_ignore_ascii_case("ttxt") {
            Some(Self::Ttxt)
        } else if clean.eq_ignore_ascii_case("vtt") {
            Some(Self::WebVtt)
        } else if clean.eq_ignore_ascii_case("stl") {
            Some(Self::EbuStl)
        } else {
            None
        }
    }

    /// Detects a [`SubtitleFormat`] from a filesystem path, recognizing compound suffixes such as
    /// `.encore.txt` and `.transtation.txt` before inspecting the final extension.
    #[must_use]
    pub fn from_path(path: &std::path::Path) -> Option<Self> {
        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            let trimmed = name.trim().as_bytes();
            if ends_with_ascii_ci(trimmed, b".encore.txt") {
                return Some(Self::Encore);
            }
            if ends_with_ascii_ci(trimmed, b".transtation.txt") {
                return Some(Self::TranStation);
            }
        }
        path.extension()
            .and_then(|e| e.to_str())
            .and_then(Self::from_extension)
    }

    /// Returns the canonical lowercase file extension without a leading dot.
    #[must_use]
    pub const fn extension(self) -> &'static str {
        match self {
            Self::Ass => "ass",
            Self::Ssa => "ssa",
            Self::Srt => "srt",
            Self::MicroDvd => "sub",
            Self::PlainText | Self::Encore | Self::TranStation => "txt",
            Self::Ttxt => "ttxt",
            Self::WebVtt => "vtt",
            Self::EbuStl => "stl",
        }
    }

    /// Returns `true` for Matroska container extensions (`.mkv`, `.mks`, `.mka`).
    #[must_use]
    pub fn is_matroska_extension(ext: &str) -> bool {
        let clean = ext.trim().trim_start_matches('.');
        clean.eq_ignore_ascii_case("mkv")
            || clean.eq_ignore_ascii_case("mks")
            || clean.eq_ignore_ascii_case("mka")
    }
}

/// Options controlling subtitle opening and parsing.
#[derive(Debug, Clone, PartialEq)]
pub struct OpenOptions {
    /// Optional forced text encoding label (`None` = auto-detect via BOM / `chardetng`).
    pub encoding: Option<String>,
    /// Optional `MicroDVD` framerate override (`None` = detect from `{1}{1}fps` or return `MicroDvdFpsRequired`).
    pub microdvd_fps: Option<f64>,
    /// Actor delimiter character for plain-text transcripts (default `':'`).
    pub txt_actor_separator: char,
    /// Comment starter character for plain-text transcripts (default `'#'`).
    pub txt_comment_starter: char,
    /// Whether blank lines in plain-text transcripts produce empty dialogue lines (default `false`).
    pub txt_include_blank_lines: bool,
}

impl Default for OpenOptions {
    fn default() -> Self {
        Self {
            encoding: None,
            microdvd_fps: None,
            txt_actor_separator: ':',
            txt_comment_starter: '#',
            txt_include_blank_lines: false,
        }
    }
}

/// Result of opening a subtitle file.
#[derive(Debug, Clone)]
pub struct OpenResult {
    pub script: ScriptFile,
    pub format: SubtitleFormat,
    pub detected_encoding: String,
    pub warnings: Vec<String>,
}

/// Options controlling subtitle serialization and text encoding.
#[derive(Debug, Clone, PartialEq)]
pub struct WriteOptions {
    /// Target text encoding name (default `"UTF-8"`).
    pub encoding: String,
    /// Framerate used when exporting `MicroDVD` `.sub` files (default `23.976`).
    pub microdvd_fps: f64,
}

impl Default for WriteOptions {
    fn default() -> Self {
        Self {
            encoding: "UTF-8".to_owned(),
            microdvd_fps: microdvd::DEFAULT_MICRODVD_FPS,
        }
    }
}

/// Typed, never-silent errors returned by `subtitle-formats`.
#[derive(Debug, Error)]
pub enum SubtitleFormatError {
    #[error("unsupported subtitle format: {0}")]
    UnsupportedFormat(String),
    #[error("subtitle input is empty")]
    EmptyInput,
    #[error("invalid or unsupported text encoding: {0}")]
    InvalidEncoding(String),
    #[error("text contains characters that cannot be represented in `{encoding}`")]
    UnmappableCharacters { encoding: String },
    #[error("MicroDVD file has no FPS header; please choose a framerate")]
    MicroDvdFpsRequired,
    #[error("subtitle parse error: {0}")]
    ParseError(String),
    #[error("subtitle format limit exceeded: {0}")]
    LimitExceeded(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

impl SubtitleFormatError {
    /// Formats this subtitle-format error using localized entries from `catalog`.
    #[must_use]
    pub fn localized_message(&self, catalog: &i18n_catalog::Catalog) -> String {
        let fmt_key = |key: &str, args: &[(&str, &str)], fallback: String| {
            let mut out = String::new();
            if catalog.format_into(key, args, &mut out) {
                out
            } else {
                fallback
            }
        };
        match self {
            Self::UnsupportedFormat(format) => fmt_key(
                "err-sub-unsupported-format",
                &[("format", format.as_str())],
                self.to_string(),
            ),
            Self::EmptyInput => catalog
                .get("err-sub-empty-input")
                .map_or_else(|| self.to_string(), str::to_owned),
            Self::InvalidEncoding(enc) => fmt_key(
                "err-sub-invalid-encoding",
                &[("encoding", enc.as_str())],
                self.to_string(),
            ),
            Self::UnmappableCharacters { encoding } => fmt_key(
                "err-sub-unmappable-chars",
                &[("encoding", encoding.as_str())],
                self.to_string(),
            ),
            Self::MicroDvdFpsRequired => catalog
                .get("err-sub-microdvd-fps-required")
                .map_or_else(|| self.to_string(), str::to_owned),
            Self::LimitExceeded(detail) => {
                if let Some(rest) = detail.strip_prefix("EBU STL supports at most ") {
                    if let Some((max_s, tail)) = rest.split_once(" subtitles (got ")
                        && let Some(count_s) = tail.strip_suffix(')')
                    {
                        return fmt_key(
                            "err-sub-limit-stl-events",
                            &[("max", max_s), ("count", count_s)],
                            self.to_string(),
                        );
                    }
                    if let Some(max_s) = rest.strip_suffix(" TTI blocks") {
                        return fmt_key(
                            "err-sub-limit-stl-tti",
                            &[("max", max_s)],
                            self.to_string(),
                        );
                    }
                }
                fmt_key(
                    "err-sub-limit-exceeded",
                    &[("detail", detail.as_str())],
                    self.to_string(),
                )
            }
            Self::ParseError(detail) => {
                if matches!(
                    detail.as_str(),
                    "binary or control characters are not valid subtitle text"
                        | "binary file cannot be loaded as text subtitles"
                        | "binary data or unrecognized character encoding cannot be loaded as subtitles"
                ) {
                    return catalog
                        .get("err-sub-binary-data")
                        .map_or_else(|| self.to_string(), str::to_owned);
                }
                fmt_key(
                    "err-sub-parse",
                    &[("detail", detail.as_str())],
                    self.to_string(),
                )
            }
            Self::Io(err) => err.to_string(),
        }
    }
}

/// Localizes common open/parse warnings produced by subtitle format readers.
#[must_use]
pub fn localize_warning(warning: &str, catalog: &i18n_catalog::Catalog) -> String {
    let fmt_key = |key: &str, args: &[(&str, &str)]| -> Option<String> {
        let mut out = String::new();
        catalog.format_into(key, args, &mut out).then_some(out)
    };
    let trimmed = warning.trim();
    match trimmed {
        "WebVTT header is missing blank line before first cue" => {
            return catalog
                .get("warn-vtt-header-missing-blank")
                .map_or_else(|| trimmed.to_owned(), str::to_owned);
        }
        "WebVTT file is missing the WEBVTT header" => {
            return catalog
                .get("warn-vtt-missing-header")
                .map_or_else(|| trimmed.to_owned(), str::to_owned);
        }
        "WebVTT cue ends earlier than start, clamped" => {
            return catalog
                .get("warn-vtt-cue-clamped")
                .map_or_else(|| trimmed.to_owned(), str::to_owned);
        }
        "WebVTT file contains 0 subtitle cues" => {
            return fmt_key("warn-sub-zero-cues", &[("format", "WebVTT")])
                .unwrap_or_else(|| trimmed.to_owned());
        }
        "SRT file contains 0 subtitle cues" => {
            return fmt_key("warn-sub-zero-cues", &[("format", "SRT")])
                .unwrap_or_else(|| trimmed.to_owned());
        }
        "SSA file contains 0 subtitle events" => {
            return fmt_key("warn-sub-zero-events", &[("format", "SSA")])
                .unwrap_or_else(|| trimmed.to_owned());
        }
        "MicroDVD file contains 0 subtitle events" => {
            return fmt_key("warn-sub-zero-events", &[("format", "MicroDVD")])
                .unwrap_or_else(|| trimmed.to_owned());
        }
        "EBU STL file contains 0 subtitle events" => {
            return fmt_key("warn-sub-zero-events", &[("format", "EBU STL")])
                .unwrap_or_else(|| trimmed.to_owned());
        }
        _ => {}
    }
    if let Some(rest) = trimmed.strip_prefix("line ")
        && let Some((line_no, msg)) = rest.split_once(": ")
    {
        let loc_msg = match msg {
            "malformed WebVTT timing line" => catalog
                .get("warn-vtt-malformed-timing")
                .unwrap_or(msg)
                .to_owned(),
            "invalid WebVTT timestamp" => catalog
                .get("warn-vtt-invalid-timestamp")
                .unwrap_or(msg)
                .to_owned(),
            _ => msg.to_owned(),
        };
        if let Some(formatted) = fmt_key(
            "warn-sub-line-detail",
            &[("line", line_no), ("detail", loc_msg.as_str())],
        ) {
            return formatted;
        }
    }
    trimmed.to_owned()
}

/// RFC 1456 VISCII mapping table for byte values `0x80..=0xFF`.
const VISCII_HIGH_TABLE: [char; 128] = [
    '\u{1EA0}', '\u{1EAE}', '\u{1EB0}', '\u{1EB6}', '\u{1EA4}', '\u{1EA6}', '\u{1EA8}', '\u{1EAC}',
    '\u{1EBC}', '\u{1EB8}', '\u{1EBE}', '\u{1EC0}', '\u{1EC2}', '\u{1EC4}', '\u{1EC6}', '\u{1ED0}',
    '\u{1ED2}', '\u{1ED4}', '\u{1ED6}', '\u{1ED8}', '\u{1EE2}', '\u{1EDA}', '\u{1EDC}', '\u{1EDE}',
    '\u{1ECA}', '\u{1ECE}', '\u{1ECC}', '\u{1EC8}', '\u{1EE6}', '\u{0168}', '\u{1EE4}', '\u{1EF2}',
    '\u{00D5}', '\u{1EAF}', '\u{1EB1}', '\u{1EB7}', '\u{1EA5}', '\u{1EA7}', '\u{1EA9}', '\u{1EAD}',
    '\u{1EBD}', '\u{1EB9}', '\u{1EBF}', '\u{1EC1}', '\u{1EC3}', '\u{1EC5}', '\u{1EC7}', '\u{1ED1}',
    '\u{1ED3}', '\u{1ED5}', '\u{1ED7}', '\u{1EE0}', '\u{01A0}', '\u{1ED9}', '\u{1EDD}', '\u{1EDF}',
    '\u{1ECB}', '\u{1EF0}', '\u{1EE8}', '\u{1EEA}', '\u{1EEC}', '\u{01A1}', '\u{1EDB}', '\u{01AF}',
    '\u{00C0}', '\u{00C1}', '\u{00C2}', '\u{00C3}', '\u{1EA2}', '\u{0102}', '\u{1EB3}', '\u{1EB5}',
    '\u{00C8}', '\u{00C9}', '\u{00CA}', '\u{1EBA}', '\u{00CC}', '\u{00CD}', '\u{0128}', '\u{1EF3}',
    '\u{0110}', '\u{1EE9}', '\u{00D2}', '\u{00D3}', '\u{00D4}', '\u{1EA1}', '\u{1EF7}', '\u{1EEB}',
    '\u{1EED}', '\u{00D9}', '\u{00DA}', '\u{1EF9}', '\u{1EF5}', '\u{00DD}', '\u{1EE1}', '\u{01B0}',
    '\u{00E0}', '\u{00E1}', '\u{00E2}', '\u{00E3}', '\u{1EA3}', '\u{0103}', '\u{1EEF}', '\u{1EAB}',
    '\u{00E8}', '\u{00E9}', '\u{00EA}', '\u{1EBB}', '\u{00EC}', '\u{00ED}', '\u{0129}', '\u{1EC9}',
    '\u{0111}', '\u{1EF1}', '\u{00F2}', '\u{00F3}', '\u{00F4}', '\u{00F5}', '\u{1ECF}', '\u{1ECD}',
    '\u{1EE5}', '\u{00F9}', '\u{00FA}', '\u{0169}', '\u{1EE7}', '\u{00FD}', '\u{1EE3}', '\u{1EEE}',
];

/// Decodes raw bytes as RFC 1456 VISCII (including the 6 Vietnamese C0 code points).
#[must_use]
pub fn decode_viscii(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    for &b in bytes {
        let ch = match b {
            0x02 => '\u{1EB2}',
            0x05 => '\u{1EB4}',
            0x06 => '\u{1EAA}',
            0x14 => '\u{1EF6}',
            0x19 => '\u{1EF8}',
            0x1E => '\u{1EF4}',
            0x00..=0x7F => char::from(b),
            0x80..=0xFF => VISCII_HIGH_TABLE[usize::from(b - 0x80)],
        };
        out.push(ch);
    }
    out
}

/// Maps a Windows ANSI code page ID (`GetACP()`) to an `encoding_rs::Encoding`.
#[must_use]
pub const fn windows_codepage_to_encoding(codepage: u32) -> Option<&'static Encoding> {
    match codepage {
        65001 => Some(UTF_8),
        1200 => Some(UTF_16LE),
        1201 => Some(UTF_16BE),
        1250 => Some(WINDOWS_1250),
        1251 => Some(WINDOWS_1251),
        1252 | 28591 => Some(WINDOWS_1252),
        1253 => Some(WINDOWS_1253),
        1254 => Some(WINDOWS_1254),
        1255 => Some(WINDOWS_1255),
        1256 => Some(WINDOWS_1256),
        1257 => Some(WINDOWS_1257),
        1258 => Some(WINDOWS_1258),
        874 => Some(WINDOWS_874),
        932 => Some(SHIFT_JIS),
        936 => Some(GBK),
        54936 => Some(GB18030),
        949 => Some(EUC_KR),
        950 => Some(BIG5),
        866 => Some(IBM866),
        10000 => Some(MACINTOSH),
        20866 => Some(KOI8_R),
        21866 => Some(KOI8_U),
        20932 | 51932 => Some(EUC_JP),
        50220..=50222 => Some(ISO_2022_JP),
        28592 => Some(ISO_8859_2),
        28593 => Some(ISO_8859_3),
        28594 => Some(ISO_8859_4),
        28595 => Some(ISO_8859_5),
        28596 => Some(ISO_8859_6),
        28597 => Some(ISO_8859_7),
        28598 => Some(ISO_8859_8),
        38598 => Some(ISO_8859_8_I),
        28600 => Some(ISO_8859_10),
        28603 => Some(ISO_8859_13),
        28604 => Some(ISO_8859_14),
        28605 => Some(ISO_8859_15),
        28606 => Some(ISO_8859_16),
        _ => None,
    }
}

/// Resolves `"Local"` to the OS active ANSI code page on Windows (`GetACP()`), falling back cleanly
/// to `WINDOWS_1252` on Windows or `UTF_8` on Unix-like systems.
#[must_use]
pub fn resolve_local_encoding() -> &'static Encoding {
    if cfg!(windows) {
        autosave::active_windows_ansi_codepage()
            .and_then(windows_codepage_to_encoding)
            .unwrap_or(WINDOWS_1252)
    } else {
        UTF_8
    }
}

fn decode_utf32(bytes: &[u8], be: bool) -> (String, bool) {
    let mut out = String::with_capacity(bytes.len() / 4);
    let mut had_errors = !bytes.len().is_multiple_of(4);
    for &chunk in bytes.as_chunks::<4>().0 {
        let code = if be {
            u32::from_be_bytes(chunk)
        } else {
            u32::from_le_bytes(chunk)
        };
        if let Some(ch) = char::from_u32(code) {
            if ch != '\u{FEFF}' || !out.is_empty() {
                out.push(ch);
            }
        } else {
            out.push('\u{FFFD}');
            had_errors = true;
        }
    }
    (out, had_errors)
}

fn has_bom_prefix(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0xEF, 0xBB, 0xBF])
        || bytes.starts_with(&[0xFF, 0xFE])
        || bytes.starts_with(&[0xFE, 0xFF])
        || bytes.starts_with(&[0x00, 0x00, 0xFE, 0xFF])
}

fn normalize_encoding_alias(trimmed: &str) -> &str {
    if trimmed.len() > 10
        && trimmed[..9].eq_ignore_ascii_case("unicode (")
        && trimmed.ends_with(')')
    {
        trimmed[9..trimmed.len() - 1].trim()
    } else {
        trimmed
    }
}

fn map_iconv_alias(trimmed: &str) -> &str {
    let trimmed = normalize_encoding_alias(trimmed);
    if trimmed.eq_ignore_ascii_case("UHC") {
        "EUC-KR"
    } else if trimmed.eq_ignore_ascii_case("ISO-8859-11") || trimmed.eq_ignore_ascii_case("TIS-620")
    {
        "windows-874"
    } else if trimmed.eq_ignore_ascii_case("GB2312") {
        "GBK"
    } else {
        trimmed
    }
}

fn resolve_encoding(label: &str) -> Result<&'static Encoding, SubtitleFormatError> {
    let trimmed = normalize_encoding_alias(label.trim());
    if trimmed.is_empty() {
        return Err(SubtitleFormatError::InvalidEncoding(label.to_owned()));
    }
    if trimmed.eq_ignore_ascii_case("Local") {
        return Ok(resolve_local_encoding());
    }
    let mapped = map_iconv_alias(trimmed);
    Encoding::for_label(mapped.as_bytes())
        .ok_or_else(|| SubtitleFormatError::InvalidEncoding(label.to_owned()))
}

fn replacement_warning(name: &str, had_errors: bool) -> Option<String> {
    had_errors
        .then(|| format!("encoding `{name}` contained invalid byte sequences replaced with U+FFFD"))
}

fn decode_local_encoding(bytes: &[u8]) -> (Cow<'_, str>, String, bool, Option<String>) {
    // Matching Aegisub's "Local" semantics: honor explicit BOMs and clean UTF-8 files,
    // and otherwise decode with the OS active ANSI code page (`GetACP()` on Windows) or
    // auto-detect when unmapped / CP65001 on non-UTF-8 inputs.
    let explicit_unicode = if has_bom_prefix(bytes) {
        Some(decode_bytes_cow(bytes))
    } else {
        ass_core::charset::decode_bomless_wide(bytes)
    };
    if let Some((cow, detected)) = explicit_unicode {
        let warn = replacement_warning(detected.name, detected.had_errors);
        return (cow, detected.name.to_owned(), detected.has_bom, warn);
    }
    if let Ok(valid_utf8) = std::str::from_utf8(bytes) {
        return (Cow::Borrowed(valid_utf8), "UTF-8".to_owned(), false, None);
    }
    let os_local = if cfg!(windows) {
        autosave::active_windows_ansi_codepage().and_then(windows_codepage_to_encoding)
    } else {
        None
    };
    if let Some(enc) = os_local.filter(|&e| e != UTF_8) {
        let (cow, had_errors) = enc.decode_without_bom_handling(bytes);
        let warn = replacement_warning(enc.name(), had_errors);
        return (cow, enc.name().to_owned(), false, warn);
    }
    let (cow, detected) = decode_bytes_cow(bytes);
    let warn = replacement_warning(detected.name, detected.had_errors);
    (cow, detected.name.to_owned(), detected.has_bom, warn)
}

fn try_decode_unicode_family<'a>(
    bytes: &'a [u8],
    trimmed: &str,
) -> Option<(Cow<'a, str>, String, bool, Option<String>)> {
    if trimmed.eq_ignore_ascii_case("UTF-32BE") {
        let (rest, has_bom) = bytes
            .strip_prefix(&[0x00, 0x00, 0xFE, 0xFF])
            .map_or((bytes, false), |r| (r, true));
        let (text, had_errors) = decode_utf32(rest, true);
        return Some((
            Cow::Owned(text),
            "UTF-32BE".to_owned(),
            has_bom,
            replacement_warning("UTF-32BE", had_errors),
        ));
    }
    if trimmed.eq_ignore_ascii_case("UTF-32LE") {
        let (rest, has_bom) = bytes
            .strip_prefix(&[0xFF, 0xFE, 0x00, 0x00])
            .map_or((bytes, false), |r| (r, true));
        let (text, had_errors) = decode_utf32(rest, false);
        return Some((
            Cow::Owned(text),
            "UTF-32LE".to_owned(),
            has_bom,
            replacement_warning("UTF-32LE", had_errors),
        ));
    }
    if trimmed.eq_ignore_ascii_case("UTF-32") {
        if let Some(rest) = bytes.strip_prefix(&[0x00, 0x00, 0xFE, 0xFF]) {
            let (text, had_errors) = decode_utf32(rest, true);
            return Some((
                Cow::Owned(text),
                "UTF-32BE".to_owned(),
                true,
                replacement_warning("UTF-32BE", had_errors),
            ));
        }
        let (rest, has_bom) = bytes
            .strip_prefix(&[0xFF, 0xFE, 0x00, 0x00])
            .map_or((bytes, false), |r| (r, true));
        let (text, had_errors) = decode_utf32(rest, false);
        return Some((
            Cow::Owned(text),
            "UTF-32LE".to_owned(),
            has_bom,
            replacement_warning("UTF-32LE", had_errors),
        ));
    }
    if trimmed.eq_ignore_ascii_case("UTF-16") {
        let (rest, enc, has_bom) = if let Some(r) = bytes.strip_prefix(&[0xFE, 0xFF]) {
            (r, UTF_16BE, true)
        } else if let Some(r) = bytes.strip_prefix(&[0xFF, 0xFE]) {
            (r, UTF_16LE, true)
        } else {
            (bytes, UTF_16LE, false)
        };
        let (cow, had_errors) = enc.decode_without_bom_handling(rest);
        return Some((
            cow,
            enc.name().to_owned(),
            has_bom,
            replacement_warning(enc.name(), had_errors),
        ));
    }
    None
}

/// Decodes `bytes` according to an explicit Aegisub/WHATWG encoding `label` (`"Local"`, `"VISCII"`,
/// `"UTF-16"`, `"UTF-32"`, etc.), returning `(decoded_text, canonical_encoding_name, has_bom, warning)`.
pub fn decode_subtitle_with_label<'a>(
    bytes: &'a [u8],
    enc_label: &str,
) -> Result<(Cow<'a, str>, String, bool, Option<String>), SubtitleFormatError> {
    let trimmed = normalize_encoding_alias(enc_label.trim());
    if trimmed.is_empty() {
        return Err(SubtitleFormatError::InvalidEncoding(enc_label.to_owned()));
    }
    if trimmed.eq_ignore_ascii_case("VISCII") {
        return Ok((
            Cow::Owned(decode_viscii(bytes)),
            "VISCII".to_owned(),
            false,
            None,
        ));
    }
    if trimmed.eq_ignore_ascii_case("Local") {
        return Ok(decode_local_encoding(bytes));
    }
    if let Some(decoded) = try_decode_unicode_family(bytes, trimmed) {
        return Ok(decoded);
    }
    if let Some(extra) = ext_encodings::ExtraEncoding::from_label(trimmed) {
        return Ok(ext_encodings::decode_extra(bytes, extra));
    }

    let enc = resolve_encoding(trimmed)?;
    let (rest, has_bom) = if enc == UTF_8 {
        bytes
            .strip_prefix(&[0xEF, 0xBB, 0xBF])
            .map_or((bytes, false), |r| (r, true))
    } else if enc == UTF_16LE {
        bytes
            .strip_prefix(&[0xFF, 0xFE])
            .map_or((bytes, false), |r| (r, true))
    } else if enc == UTF_16BE {
        bytes
            .strip_prefix(&[0xFE, 0xFF])
            .map_or((bytes, false), |r| (r, true))
    } else {
        (bytes, false)
    };
    let (mut cow, had_errors) = enc.decode_without_bom_handling(rest);
    if enc == WINDOWS_1258
        && rest
            .iter()
            .any(|&b| matches!(b, 0xCC | 0xD2 | 0xDE | 0xEC | 0xF2))
    {
        cow = Cow::Owned(compose_vn_tones(&cow));
    }
    Ok((
        cow,
        enc.name().to_owned(),
        has_bom,
        replacement_warning(enc.name(), had_errors),
    ))
}

fn decode_with_options<'a>(
    bytes: &'a [u8],
    encoding_opt: Option<&str>,
) -> Result<(Cow<'a, str>, String, bool, Option<String>), SubtitleFormatError> {
    if let Some(enc_label) = encoding_opt {
        decode_subtitle_with_label(bytes, enc_label)
    } else {
        let (cow, detected) = decode_bytes_cow(bytes);
        let warn = detected.had_errors.then(|| {
            format!(
                "encoding `{}` contained invalid byte sequences replaced with U+FFFD",
                detected.name
            )
        });
        Ok((cow, detected.name.to_owned(), detected.has_bom, warn))
    }
}

fn has_unambiguous_binary_magic(bytes: &[u8]) -> bool {
    let Some(&first) = bytes.first() else {
        return false;
    };
    match first {
        0x00 | 0x1A | 0x1F | 0x25 | 0x28 | 0x37 | 0x42 | 0x47 | 0x49 | 0x4D | 0x4F | 0x50
        | 0x52 | 0x53 | 0x66 | 0x7F | 0x89 | 0xFD | 0xFF => {
            has_unambiguous_binary_magic_slow(bytes)
        }
        _ => false,
    }
}

#[cold]
fn has_unambiguous_binary_magic_slow(bytes: &[u8]) -> bool {
    if bytes.starts_with(b"\x7FELF")
        || bytes.starts_with(b"\x89PNG\r\n\x1A\n")
        || bytes.starts_with(b"PK\x03\x04")
        || bytes.starts_with(b"PK\x05\x06")
        || bytes.starts_with(b"PK\x07\x08")
        || bytes.starts_with(b"7z\xBC\xAF\x27\x1C")
        || bytes.starts_with(b"Rar!\x1A\x07")
        || bytes.starts_with(b"\x1F\x8B\x08")
        || bytes.starts_with(b"\xFD7zXZ\x00")
        || bytes.starts_with(b"\x28\xB5\x2F\xFD")
        || bytes.starts_with(&[0x1A, 0x45, 0xDF, 0xA3])
        || bytes.starts_with(b"OggS\x00")
        || bytes.starts_with(b"SQLite format 3\0")
        || bytes.starts_with(b"\x00asm")
        || bytes.starts_with(b"%PDF-1.")
        || bytes.starts_with(b"%PDF-2.")
    {
        return true;
    }
    if bytes.len() >= 4
        && bytes.starts_with(&[0xFF, 0xD8, 0xFF])
        && matches!(bytes[3], 0xDB | 0xE0..=0xEF | 0xC0..=0xC4 | 0xFE)
    {
        return true;
    }
    if (bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a"))
        && bytes[6..bytes.len().min(64)]
            .iter()
            .any(|&b| b == 0 || (b < 0x20 && !matches!(b, b'\t' | b'\n' | b'\r')))
    {
        return true;
    }
    if bytes.starts_with(b"BZh")
        && bytes.get(3).is_some_and(u8::is_ascii_digit)
        && bytes.get(4..10) == Some(b"\x31\x41\x59\x26\x53\x59")
    {
        return true;
    }
    if bytes.starts_with(b"fLaC")
        && bytes.len() >= 16
        && bytes.get(4).is_some_and(|&b| matches!(b, 0x00 | 0x80))
    {
        return true;
    }
    if bytes.len() >= 12
        && &bytes[0..4] == b"RIFF"
        && matches!(&bytes[8..12], b"WEBP" | b"WAVE" | b"AVI ")
    {
        return true;
    }
    if bytes.len() >= 12 && bytes[0..3] == [0, 0, 0] && bytes[3] >= 12 && &bytes[4..8] == b"ftyp" {
        return true;
    }
    if bytes.starts_with(b"ID3")
        && bytes.len() >= 10
        && matches!(bytes[3], 2..=4)
        && bytes[4] < 0xFF
        && (bytes[6] | bytes[7] | bytes[8] | bytes[9]) < 0x80
        && bytes[..bytes.len().min(64)].contains(&0)
    {
        return true;
    }
    if bytes.starts_with(b"MZ") {
        if bytes.len() >= 64 {
            let pe_off = u32::from_le_bytes([bytes[60], bytes[61], bytes[62], bytes[63]]) as usize;
            if pe_off.checked_add(4).and_then(|end| bytes.get(pe_off..end)) == Some(b"PE\x00\x00") {
                return true;
            }
        }
        if bytes[..bytes.len().min(64)]
            .iter()
            .any(|&b| b == 0 || (b < 0x20 && !matches!(b, b'\t' | b'\n' | b'\r')))
        {
            return true;
        }
    }
    false
}

#[inline]
fn classify_utf8_byte(b: u8) -> (u8, u8) {
    let low = u8::from((b & 0xE0) == 0);
    let is_cr = u8::from(b == b'\r');
    let allowed_ws = u8::from(b == b'\t') | u8::from(b == b'\n') | is_cr;
    let bad =
        (low & (allowed_ws ^ 1)) | u8::from(b == 0x7F) | u8::from(b == 0xC2) | u8::from(b == 0xEF);
    (bad, is_cr)
}

#[inline]
fn validate_utf8_fast_with_cr(bytes: &[u8]) -> (bool, bool) {
    let mut v_bad = [0u8; 32];
    let mut v_cr = [0u8; 32];
    let (chunks, remainder) = bytes.as_chunks::<32>();
    for chunk in chunks {
        for j in 0..32 {
            let (bad, is_cr) = classify_utf8_byte(chunk[j]);
            v_bad[j] |= bad;
            v_cr[j] |= is_cr;
        }
    }
    let mut acc_bad = 0u8;
    let mut acc_cr = 0u8;
    for j in 0..32 {
        acc_bad |= v_bad[j];
        acc_cr |= v_cr[j];
    }
    for &b in remainder {
        let (bad, is_cr) = classify_utf8_byte(b);
        acc_bad |= bad;
        acc_cr |= is_cr;
    }
    (acc_bad != 0, acc_cr != 0)
}

#[inline]
fn scan_utf8_chunk32(chunk: &[u8; 32]) -> (bool, bool) {
    let mut acc_bad = 0u8;
    let mut acc_cr = 0u8;
    for &b in chunk {
        let (bad, is_cr) = classify_utf8_byte(b);
        acc_bad |= bad;
        acc_cr |= is_cr;
    }
    (acc_bad != 0, acc_cr != 0)
}

#[inline]
pub(crate) fn validate_decoded_subtitle_text(
    text: &str,
    check_fffd: bool,
) -> Result<(), SubtitleFormatError> {
    validate_decoded_subtitle_text_with_cr(text, check_fffd).map(|_| ())
}

pub(crate) fn validate_decoded_subtitle_text_with_cr(
    text: &str,
    check_fffd: bool,
) -> Result<bool, SubtitleFormatError> {
    if !check_fffd {
        let scan_bytes = text.strip_prefix('\u{FEFF}').unwrap_or(text).as_bytes();
        let (has_bad, has_cr) = validate_utf8_fast_with_cr(scan_bytes);
        if !has_bad {
            return Ok(has_cr);
        }
    }
    validate_decoded_subtitle_text_slow(text, check_fffd)
}

#[cold]
fn validate_decoded_subtitle_text_slow(
    text: &str,
    check_fffd: bool,
) -> Result<bool, SubtitleFormatError> {
    let bytes = text.as_bytes();
    let mut i = 0usize;
    let mut has_cr = false;
    let mut fffd_count = 0usize;
    let mut non_ws_chars = 0usize;
    while i < bytes.len() {
        if !check_fffd {
            let (chunks, _) = bytes[i..].as_chunks::<32>();
            for chunk in chunks {
                let (bad, cr) = scan_utf8_chunk32(chunk);
                if bad {
                    break;
                }
                has_cr |= cr;
                i += 32;
            }
            if i >= bytes.len() {
                break;
            }
        }
        let b = bytes[i];
        if b < 0x80 {
            if matches!(b, 0x00..=0x08 | 0x0B..=0x0C | 0x0E..=0x1F | 0x7F) {
                return Err(SubtitleFormatError::ParseError(
                    "binary or control characters are not valid subtitle text".to_owned(),
                ));
            }
            if b == b'\r' {
                has_cr = true;
            }
            if check_fffd && !matches!(b, b' ' | b'\t' | b'\n' | b'\r') {
                non_ws_chars += 1;
            }
            i += 1;
        } else if b == 0xC2
            && bytes
                .get(i + 1)
                .is_some_and(|&b1| (0x80..=0x9F).contains(&b1))
        {
            return Err(SubtitleFormatError::ParseError(
                "binary or control characters are not valid subtitle text".to_owned(),
            ));
        } else if b == 0xEF && bytes.get(i + 1) == Some(&0xBF) {
            match bytes.get(i + 2).copied() {
                Some(0xBE | 0xBF) => {
                    return Err(SubtitleFormatError::ParseError(
                        "binary or control characters are not valid subtitle text".to_owned(),
                    ));
                }
                Some(0xBD) if check_fffd => {
                    fffd_count += 1;
                    non_ws_chars += 1;
                }
                _ if check_fffd => {
                    non_ws_chars += 1;
                }
                _ => {}
            }
            i = (i + 3).min(bytes.len());
        } else {
            let step = match b {
                0xC2..=0xDF => 2,
                0xE0..=0xEF => 3,
                0xF0..=0xF4 => 4,
                _ => 1,
            };
            if check_fffd {
                non_ws_chars += 1;
            }
            i = (i + step).min(bytes.len());
        }
    }

    if check_fffd
        && fffd_count > 0
        && (fffd_count == non_ws_chars
            || (non_ws_chars <= 32 && fffd_count * 4 >= non_ws_chars)
            || (fffd_count >= 4 && fffd_count * 8 >= non_ws_chars))
    {
        return Err(SubtitleFormatError::ParseError(
            "binary data or unrecognized character encoding cannot be loaded as subtitles"
                .to_owned(),
        ));
    }
    Ok(has_cr)
}

/// Returns `true` when `bytes` looks like a binary container or decodes into
/// NUL/control binary payload rather than valid subtitle text.
///
/// Valid UTF-16 LE/BE and UTF-32 LE/BE streams (both with and without a BOM)
/// are decoded before checking for NUL/control bytes so they are never falsely
/// flagged as binary.
#[must_use]
pub fn is_invalid_binary_subtitle(bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return false;
    }
    if has_unambiguous_binary_magic(bytes) {
        return true;
    }
    let Ok((text, _, _, warn)) = decode_with_options(bytes, None) else {
        return true;
    };
    validate_decoded_subtitle_text(&text, warn.is_some()).is_err()
}

/// Decodes raw bytes using auto-detection or `opts.encoding` and parses the subtitle file.
pub fn open_subtitle_bytes(
    bytes: &[u8],
    ext: &str,
    opts: &OpenOptions,
) -> Result<OpenResult, SubtitleFormatError> {
    let format = SubtitleFormat::from_extension(ext)
        .ok_or_else(|| SubtitleFormatError::UnsupportedFormat(ext.to_owned()))?;
    if bytes.is_empty() {
        return Err(SubtitleFormatError::EmptyInput);
    }
    if format == SubtitleFormat::EbuStl {
        let (script, warnings) = ebu_stl::open_ebu_stl(bytes)?;
        return Ok(OpenResult {
            script,
            format,
            detected_encoding: "ISO-6937".to_owned(),
            warnings,
        });
    }
    if has_unambiguous_binary_magic(bytes) {
        return Err(SubtitleFormatError::ParseError(
            "binary file cannot be loaded as text subtitles".to_owned(),
        ));
    }

    let (text, detected_encoding, has_bom, enc_warning) =
        if format == SubtitleFormat::WebVtt && opts.encoding.is_none() {
            let (cow, enc_name, bom, warn) = vtt::decode_vtt_bytes(bytes);
            (cow, enc_name.to_owned(), bom, warn)
        } else {
            let label = opts.encoding.as_deref().or_else(|| {
                if format == SubtitleFormat::Ttxt {
                    ttxt::declared_encoding(bytes)
                } else {
                    None
                }
            });
            decode_with_options(bytes, label)?
        };
    let has_cr = validate_decoded_subtitle_text_with_cr(&text, enc_warning.is_some())?;
    let mut res = open_subtitle_text_unchecked(&text, Some(has_cr), format, opts)?;
    res.detected_encoding = detected_encoding;
    res.script.has_bom = has_bom;
    if let Some(w) = enc_warning {
        res.warnings.push(w);
    }
    Ok(res)
}

/// Parses subtitle text in the specified [`SubtitleFormat`].
pub fn open_subtitle_text(
    text: &str,
    format: SubtitleFormat,
    opts: &OpenOptions,
) -> Result<OpenResult, SubtitleFormatError> {
    if text.is_empty() {
        return Err(SubtitleFormatError::EmptyInput);
    }
    let has_cr = validate_decoded_subtitle_text_with_cr(text, false)?;
    open_subtitle_text_unchecked(text, Some(has_cr), format, opts)
}

fn open_ass_with_known_cr(
    text: &str,
    known_has_cr: Option<bool>,
) -> Result<(ScriptFile, Vec<String>), SubtitleFormatError> {
    if text.is_empty() {
        return Err(SubtitleFormatError::EmptyInput);
    }
    let outcome = match known_has_cr {
        Some(has_cr) => ass_core::parser::parse_ass_with_known_cr(text, has_cr),
        None => ass_core::parse_ass(text),
    };
    let warnings = outcome
        .warnings
        .into_iter()
        .map(|w| format!("line {}: {}", w.line, w.message))
        .collect();
    Ok((outcome.value, warnings))
}

fn open_subtitle_text_unchecked(
    text: &str,
    known_has_cr: Option<bool>,
    format: SubtitleFormat,
    opts: &OpenOptions,
) -> Result<OpenResult, SubtitleFormatError> {
    if text.is_empty() {
        return Err(SubtitleFormatError::EmptyInput);
    }

    let (script, warnings) = match format {
        SubtitleFormat::Ass => open_ass_with_known_cr(text, known_has_cr)?,
        SubtitleFormat::Ssa => ssa::open_ssa_with_known_cr(text, known_has_cr)?,
        SubtitleFormat::Srt => srt::open_srt_with_known_cr(text, known_has_cr)?,
        SubtitleFormat::MicroDvd => microdvd::open_microdvd(text, opts.microdvd_fps)?,
        SubtitleFormat::PlainText => {
            let mut actor_buf = [0u8; 4];
            let mut comment_buf = [0u8; 4];
            let txt_opts = txt::TxtImportOptions {
                actor_separator: opts
                    .txt_actor_separator
                    .encode_utf8(&mut actor_buf)
                    .to_owned(),
                comment_starter: opts
                    .txt_comment_starter
                    .encode_utf8(&mut comment_buf)
                    .to_owned(),
                include_blank_lines: opts.txt_include_blank_lines,
            };
            txt::open_txt_with_options_unchecked(text, &txt_opts, known_has_cr)?
        }
        SubtitleFormat::Ttxt => ttxt::open_ttxt_with_known_cr(text, known_has_cr)?,
        SubtitleFormat::WebVtt => vtt::parse_vtt_known_cr(text, known_has_cr),
        SubtitleFormat::EbuStl | SubtitleFormat::Encore | SubtitleFormat::TranStation => {
            return Err(SubtitleFormatError::UnsupportedFormat(
                format.extension().to_owned(),
            ));
        }
    };

    Ok(OpenResult {
        script,
        format,
        detected_encoding: "UTF-8".to_owned(),
        warnings,
    })
}

/// Serializes `script` to text in the specified [`SubtitleFormat`].
pub fn write_subtitle_text(
    script: &ScriptFile,
    format: SubtitleFormat,
    opts: &WriteOptions,
) -> Result<String, SubtitleFormatError> {
    match format {
        SubtitleFormat::Ass => Ok(ass::write_ass(script)),
        SubtitleFormat::Ssa => Ok(ssa::write_ssa(script)),
        SubtitleFormat::Srt => Ok(srt::write_srt(script)),
        SubtitleFormat::MicroDvd => microdvd::write_microdvd(script, opts.microdvd_fps),
        SubtitleFormat::PlainText => Ok(txt::write_txt(script)),
        SubtitleFormat::Ttxt => Ok(ttxt::write_ttxt(script)),
        SubtitleFormat::WebVtt => Ok(vtt::write_vtt(script)),
        SubtitleFormat::Encore => encore::write_encore_with_fps(script, opts.microdvd_fps),
        SubtitleFormat::TranStation => {
            transtation::write_transtation_with_fps(script, opts.microdvd_fps)
        }
        SubtitleFormat::EbuStl => Err(SubtitleFormatError::UnsupportedFormat(
            "EBU STL is a binary format; use write_subtitle_bytes or ebu_stl::write_ebu_stl"
                .to_owned(),
        )),
    }
}

#[derive(Clone, Copy)]
enum TargetWriteEncoding {
    Whatwg(&'static Encoding),
    Utf32Le,
    Utf32Be,
    Viscii,
    Extra(ext_encodings::ExtraEncoding),
}

impl TargetWriteEncoding {
    fn name(self) -> &'static str {
        match self {
            Self::Whatwg(enc) => enc.name(),
            Self::Utf32Le => "UTF-32LE",
            Self::Utf32Be => "UTF-32BE",
            Self::Viscii => "VISCII",
            Self::Extra(extra) => extra.canonical_name(),
        }
    }
}

fn resolve_write_encoding(label: &str) -> Result<TargetWriteEncoding, SubtitleFormatError> {
    let trimmed = normalize_encoding_alias(label.trim());
    if trimmed.is_empty() {
        return Err(SubtitleFormatError::InvalidEncoding(label.to_owned()));
    }
    if trimmed.eq_ignore_ascii_case("UTF-32LE") || trimmed.eq_ignore_ascii_case("UTF-32") {
        return Ok(TargetWriteEncoding::Utf32Le);
    }
    if trimmed.eq_ignore_ascii_case("UTF-32BE") {
        return Ok(TargetWriteEncoding::Utf32Be);
    }
    if trimmed.eq_ignore_ascii_case("VISCII") {
        return Ok(TargetWriteEncoding::Viscii);
    }
    if let Some(extra) = ext_encodings::ExtraEncoding::from_label(trimmed) {
        return Ok(TargetWriteEncoding::Extra(extra));
    }
    resolve_encoding(trimmed).map(TargetWriteEncoding::Whatwg)
}

/// Returns `true` when `label` can be resolved by both [`decode_subtitle_with_label`] and
/// [`write_subtitle_bytes`].
#[must_use]
pub fn is_encoding_supported(label: &str) -> bool {
    let trimmed = normalize_encoding_alias(label.trim());
    if trimmed.eq_ignore_ascii_case("UTF-16") || trimmed.eq_ignore_ascii_case("UTF-32") {
        return true;
    }
    resolve_write_encoding(trimmed).is_ok()
}

fn encode_viscii(text: &str, allow_lossy: bool) -> Result<Vec<u8>, SubtitleFormatError> {
    let mut out = Vec::with_capacity(text.len());
    for ch in text.chars() {
        if ch.is_ascii() {
            out.push(ch as u8);
            continue;
        }
        let mapped = match ch {
            '\u{1EB2}' => Some(0x02),
            '\u{1EB4}' => Some(0x05),
            '\u{1EAA}' => Some(0x06),
            '\u{1EF6}' => Some(0x14),
            '\u{1EF8}' => Some(0x19),
            '\u{1EF4}' => Some(0x1E),
            _ => VISCII_HIGH_TABLE
                .iter()
                .position(|&c| c == ch)
                .and_then(|idx| u8::try_from(idx + 0x80).ok()),
        };
        if let Some(byte) = mapped {
            out.push(byte);
        } else if allow_lossy {
            out.push(b'?');
        } else {
            return Err(SubtitleFormatError::UnmappableCharacters {
                encoding: "VISCII".to_owned(),
            });
        }
    }
    Ok(out)
}

fn encode_text_with_target(
    text: &str,
    target: TargetWriteEncoding,
    has_bom: bool,
    allow_lossy: bool,
) -> Result<(Vec<u8>, bool), SubtitleFormatError> {
    let stripped = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    match target {
        TargetWriteEncoding::Utf32Le => {
            let bom_len = usize::from(has_bom) * 4;
            let mut out = Vec::with_capacity(bom_len + stripped.len() * 4);
            if has_bom {
                out.extend_from_slice(&[0xFF, 0xFE, 0x00, 0x00]);
            }
            for ch in stripped.chars() {
                out.extend_from_slice(&(ch as u32).to_le_bytes());
            }
            Ok((out, false))
        }
        TargetWriteEncoding::Utf32Be => {
            let bom_len = usize::from(has_bom) * 4;
            let mut out = Vec::with_capacity(bom_len + stripped.len() * 4);
            if has_bom {
                out.extend_from_slice(&[0x00, 0x00, 0xFE, 0xFF]);
            }
            for ch in stripped.chars() {
                out.extend_from_slice(&(ch as u32).to_be_bytes());
            }
            Ok((out, false))
        }
        TargetWriteEncoding::Viscii => match encode_viscii(stripped, false) {
            Ok(bytes) => Ok((bytes, false)),
            Err(SubtitleFormatError::UnmappableCharacters { .. }) if allow_lossy => {
                Ok((encode_viscii(stripped, true)?, true))
            }
            Err(e) => Err(e),
        },
        TargetWriteEncoding::Extra(extra) => {
            match ext_encodings::encode_extra(stripped, extra, false) {
                Ok(bytes) => Ok((bytes, false)),
                Err(SubtitleFormatError::UnmappableCharacters { .. }) if allow_lossy => {
                    Ok((ext_encodings::encode_extra(stripped, extra, true)?, true))
                }
                Err(e) => Err(e),
            }
        }
        TargetWriteEncoding::Whatwg(enc) => {
            if enc == UTF_8 {
                if has_bom {
                    let mut out = Vec::with_capacity(3 + stripped.len());
                    out.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
                    out.extend_from_slice(stripped.as_bytes());
                    return Ok((out, false));
                }
                return Ok((stripped.as_bytes().to_vec(), false));
            }
            if enc == UTF_16LE {
                let bom_len = usize::from(has_bom) * 2;
                let mut out = Vec::with_capacity(bom_len + stripped.len() * 2);
                if has_bom {
                    out.extend_from_slice(&[0xFF, 0xFE]);
                }
                for unit in stripped.encode_utf16() {
                    out.extend_from_slice(&unit.to_le_bytes());
                }
                return Ok((out, false));
            }
            if enc == UTF_16BE {
                let bom_len = usize::from(has_bom) * 2;
                let mut out = Vec::with_capacity(bom_len + stripped.len() * 2);
                if has_bom {
                    out.extend_from_slice(&[0xFE, 0xFF]);
                }
                for unit in stripped.encode_utf16() {
                    out.extend_from_slice(&unit.to_be_bytes());
                }
                return Ok((out, false));
            }

            let (encoded, actual_enc, had_unmappable) = enc.encode(stripped);
            if had_unmappable {
                if enc == WINDOWS_1258 {
                    let decomposed = decompose_vn_for_windows_1258(stripped);
                    let (re_encoded, re_enc, still_unmappable) = enc.encode(&decomposed);
                    if still_unmappable && !allow_lossy {
                        return Err(SubtitleFormatError::UnmappableCharacters {
                            encoding: re_enc.name().to_owned(),
                        });
                    }
                    return Ok((re_encoded.into_owned(), still_unmappable));
                }
                if !allow_lossy {
                    return Err(SubtitleFormatError::UnmappableCharacters {
                        encoding: actual_enc.name().to_owned(),
                    });
                }
            }
            Ok((encoded.into_owned(), had_unmappable))
        }
    }
}

/// Encodes plain subtitle text for saving while preserving the caller's BOM preference.
///
/// Falls back to UTF-8 if `encoding_label` cannot be resolved, returning
/// `(encoded_bytes, had_unmappable_characters)`.
#[must_use]
pub fn encode_text_for_save(text: &str, encoding_label: &str, has_bom: bool) -> (Vec<u8>, bool) {
    let target =
        resolve_write_encoding(encoding_label).unwrap_or(TargetWriteEncoding::Whatwg(UTF_8));
    encode_text_with_target(text, target, has_bom, true).unwrap_or_else(|_| {
        let stripped = text.strip_prefix('\u{FEFF}').unwrap_or(text);
        if has_bom {
            let mut out = Vec::with_capacity(3 + stripped.len());
            out.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
            out.extend_from_slice(stripped.as_bytes());
            (out, true)
        } else {
            (stripped.as_bytes().to_vec(), true)
        }
    })
}

/// Encodes subtitle text strictly with `encoding_label` and `has_bom`, returning
/// [`SubtitleFormatError::UnmappableCharacters`] if any character cannot be represented losslessly.
pub fn encode_text_strict(
    text: &str,
    encoding_label: &str,
    has_bom: bool,
) -> Result<Vec<u8>, SubtitleFormatError> {
    let target = resolve_write_encoding(encoding_label)?;
    encode_text_with_target(text, target, has_bom, false).map(|(bytes, _)| bytes)
}

/// Checks whether `text` can be encoded cleanly in `encoding_label` without data loss.
///
/// Returns [`SubtitleFormatError::UnmappableCharacters`] if characters would be lost or substituted,
/// or [`SubtitleFormatError::InvalidEncoding`] if the encoding label is unknown.
pub fn check_text_encoding_lossless(
    text: &str,
    encoding_label: &str,
) -> Result<(), SubtitleFormatError> {
    let target = resolve_write_encoding(encoding_label)?;
    match target {
        TargetWriteEncoding::Utf32Le | TargetWriteEncoding::Utf32Be => Ok(()),
        TargetWriteEncoding::Whatwg(enc) if enc == UTF_8 || enc == UTF_16LE || enc == UTF_16BE => {
            Ok(())
        }
        _ => encode_text_with_target(text, target, false, false).map(|_| ()),
    }
}

fn write_subtitle_bytes_inner(
    script: &ScriptFile,
    format: SubtitleFormat,
    opts: &WriteOptions,
    allow_lossy: bool,
    bom_override: Option<bool>,
) -> Result<Vec<u8>, SubtitleFormatError> {
    if format == SubtitleFormat::EbuStl {
        let stl_fps = if opts.microdvd_fps.is_finite() && opts.microdvd_fps >= 27.5 {
            30.0
        } else {
            25.0
        };
        let stl_opts = ebu_stl::EbuStlOptions {
            fps: stl_fps,
            ..ebu_stl::EbuStlOptions::default()
        };
        return ebu_stl::write_ebu_stl_inner(script, &stl_opts, allow_lossy);
    }

    let requested = resolve_write_encoding(&opts.encoding)?;
    // WebVTT has only one wire encoding, even when the saved dialog choice was legacy.
    let target = if format == SubtitleFormat::WebVtt {
        TargetWriteEncoding::Whatwg(UTF_8)
    } else {
        requested
    };
    let text = if format == SubtitleFormat::Ttxt {
        ttxt::write_ttxt_with_encoding(script, target.name())
    } else {
        write_subtitle_text(script, format, opts)?
    };
    let has_bom = bom_override.unwrap_or_else(|| {
        matches!(
            target,
            TargetWriteEncoding::Utf32Le | TargetWriteEncoding::Utf32Be
        ) || matches!(
            target,
            TargetWriteEncoding::Whatwg(enc) if enc == UTF_16LE || enc == UTF_16BE
        )
    });
    if !has_bom && matches!(target, TargetWriteEncoding::Whatwg(enc) if enc == UTF_8) {
        let mut bytes = text.into_bytes();
        if bom_override == Some(false) && bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
            bytes.drain(..3);
        }
        return Ok(bytes);
    }
    encode_text_with_target(&text, target, has_bom, allow_lossy).map(|(bytes, _)| bytes)
}

/// Serializes `script` to bytes in the specified [`SubtitleFormat`] and `opts.encoding`.
///
/// Supports UTF-8, UTF-16LE/BE, UTF-32LE/BE (with BOM), VISCII, Windows-1258, Windows-1252,
/// `Shift_JIS`, GB18030, Big5, EUC-KR, and all WHATWG encodings supported by `encoding_rs`.
/// Returns [`SubtitleFormatError::UnmappableCharacters`] rather than silently corrupting characters
/// into HTML numeric entities when `opts.encoding` cannot represent all characters in `script`.
pub fn write_subtitle_bytes(
    script: &ScriptFile,
    format: SubtitleFormat,
    opts: &WriteOptions,
) -> Result<Vec<u8>, SubtitleFormatError> {
    write_subtitle_bytes_inner(script, format, opts, false, None)
}

/// Serializes `script` strictly with an explicit BOM preference (`has_bom`).
pub fn write_subtitle_bytes_with_bom(
    script: &ScriptFile,
    format: SubtitleFormat,
    opts: &WriteOptions,
    has_bom: bool,
) -> Result<Vec<u8>, SubtitleFormatError> {
    write_subtitle_bytes_inner(script, format, opts, false, Some(has_bom))
}

/// Lossy variant of [`write_subtitle_bytes`] that substitutes unmappable characters rather than
/// failing with [`SubtitleFormatError::UnmappableCharacters`].
pub fn write_subtitle_bytes_lossy(
    script: &ScriptFile,
    format: SubtitleFormat,
    opts: &WriteOptions,
) -> Result<Vec<u8>, SubtitleFormatError> {
    write_subtitle_bytes_inner(script, format, opts, true, None)
}

/// Lossy variant of [`write_subtitle_bytes_with_bom`] with explicit `has_bom`.
pub fn write_subtitle_bytes_lossy_with_bom(
    script: &ScriptFile,
    format: SubtitleFormat,
    opts: &WriteOptions,
    has_bom: bool,
) -> Result<Vec<u8>, SubtitleFormatError> {
    write_subtitle_bytes_inner(script, format, opts, true, Some(has_bom))
}

// `[Acute, Grave, Hook Above, Tilde, Dot Below]` per Vietnamese base vowel.
const VN_VOWEL_TONES: [(char, [char; 5]); 24] = [
    (
        'A',
        ['\u{00C1}', '\u{00C0}', '\u{1EA2}', '\u{00C3}', '\u{1EA0}'],
    ),
    (
        'a',
        ['\u{00E1}', '\u{00E0}', '\u{1EA3}', '\u{00E3}', '\u{1EA1}'],
    ),
    (
        '\u{0102}',
        ['\u{1EAE}', '\u{1EB0}', '\u{1EB2}', '\u{1EB4}', '\u{1EB6}'],
    ),
    (
        '\u{0103}',
        ['\u{1EAF}', '\u{1EB1}', '\u{1EB3}', '\u{1EB5}', '\u{1EB7}'],
    ),
    (
        '\u{00C2}',
        ['\u{1EA4}', '\u{1EA6}', '\u{1EA8}', '\u{1EAA}', '\u{1EAC}'],
    ),
    (
        '\u{00E2}',
        ['\u{1EA5}', '\u{1EA7}', '\u{1EA9}', '\u{1EAB}', '\u{1EAD}'],
    ),
    (
        'E',
        ['\u{00C9}', '\u{00C8}', '\u{1EBA}', '\u{1EBC}', '\u{1EB8}'],
    ),
    (
        'e',
        ['\u{00E9}', '\u{00E8}', '\u{1EBB}', '\u{1EBD}', '\u{1EB9}'],
    ),
    (
        '\u{00CA}',
        ['\u{1EBE}', '\u{1EC0}', '\u{1EC2}', '\u{1EC4}', '\u{1EC6}'],
    ),
    (
        '\u{00EA}',
        ['\u{1EBF}', '\u{1EC1}', '\u{1EC3}', '\u{1EC5}', '\u{1EC7}'],
    ),
    (
        'I',
        ['\u{00CD}', '\u{00CC}', '\u{1EC8}', '\u{0128}', '\u{1ECA}'],
    ),
    (
        'i',
        ['\u{00ED}', '\u{00EC}', '\u{1EC9}', '\u{0129}', '\u{1ECB}'],
    ),
    (
        'O',
        ['\u{00D3}', '\u{00D2}', '\u{1ECE}', '\u{00D5}', '\u{1ECC}'],
    ),
    (
        'o',
        ['\u{00F3}', '\u{00F2}', '\u{1ECF}', '\u{00F5}', '\u{1ECD}'],
    ),
    (
        '\u{00D4}',
        ['\u{1ED0}', '\u{1ED2}', '\u{1ED4}', '\u{1ED6}', '\u{1ED8}'],
    ),
    (
        '\u{00F4}',
        ['\u{1ED1}', '\u{1ED3}', '\u{1ED5}', '\u{1ED7}', '\u{1ED9}'],
    ),
    (
        '\u{01A0}',
        ['\u{1EDA}', '\u{1EDC}', '\u{1EDE}', '\u{1EE0}', '\u{1EE2}'],
    ),
    (
        '\u{01A1}',
        ['\u{1EDB}', '\u{1EDD}', '\u{1EDF}', '\u{1EE1}', '\u{1EE3}'],
    ),
    (
        'U',
        ['\u{00DA}', '\u{00D9}', '\u{1EE6}', '\u{0168}', '\u{1EE4}'],
    ),
    (
        'u',
        ['\u{00FA}', '\u{00F9}', '\u{1EE7}', '\u{0169}', '\u{1EE5}'],
    ),
    (
        '\u{01AF}',
        ['\u{1EE8}', '\u{1EEA}', '\u{1EEC}', '\u{1EEE}', '\u{1EF0}'],
    ),
    (
        '\u{01B0}',
        ['\u{1EE9}', '\u{1EEB}', '\u{1EED}', '\u{1EEF}', '\u{1EF1}'],
    ),
    (
        'Y',
        ['\u{00DD}', '\u{1EF2}', '\u{1EF6}', '\u{1EF8}', '\u{1EF4}'],
    ),
    (
        'y',
        ['\u{00FD}', '\u{1EF3}', '\u{1EF7}', '\u{1EF9}', '\u{1EF5}'],
    ),
];

const VN_COMBINING_TONES: [char; 5] = [
    '\u{0301}', // Acute
    '\u{0300}', // Grave
    '\u{0309}', // Hook above
    '\u{0303}', // Tilde
    '\u{0323}', // Dot below
];

fn decompose_vn_tone(c: char) -> Option<(char, char)> {
    for &(base, variants) in &VN_VOWEL_TONES {
        for (idx, &variant) in variants.iter().enumerate() {
            if c == variant {
                return Some((base, VN_COMBINING_TONES[idx]));
            }
        }
    }
    None
}

fn compose_vn_tone(base: char, tone: char) -> Option<char> {
    let tone_idx = VN_COMBINING_TONES.iter().position(|&t| t == tone)?;
    for &(b, variants) in &VN_VOWEL_TONES {
        if b == base {
            return Some(variants[tone_idx]);
        }
    }
    None
}

fn decompose_vn_for_windows_1258(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut buf = [0u8; 4];
    for c in text.chars() {
        if !c.is_ascii()
            && WINDOWS_1258.encode(c.encode_utf8(&mut buf)).2
            && let Some((base, tone)) = decompose_vn_tone(c)
        {
            out.push(base);
            out.push(tone);
            continue;
        }
        out.push(c);
    }
    out
}

fn compose_vn_tones(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut prev: Option<char> = None;
    for c in text.chars() {
        if let Some(p) = prev {
            if let Some(composed) = compose_vn_tone(p, c) {
                prev = Some(composed);
                continue;
            }
            out.push(p);
        }
        prev = Some(c);
    }
    if let Some(p) = prev {
        out.push(p);
    }
    out
}

#[inline]
pub(crate) fn strip_bom_and_detect_line_ending(text: &str) -> (bool, ass_core::LineEnding, &str) {
    strip_bom_and_detect_line_ending_known_cr(text, None)
}

#[inline]
pub(crate) fn strip_bom_and_detect_line_ending_known_cr(
    text: &str,
    known_has_cr: Option<bool>,
) -> (bool, ass_core::LineEnding, &str) {
    let (has_bom, body) = match text.strip_prefix('\u{FEFF}') {
        Some(rest) => (true, rest),
        None => (false, text),
    };
    let line_ending = if known_has_cr == Some(false) {
        ass_core::LineEnding::Lf
    } else {
        match body.find('\n') {
            Some(pos) if pos > 0 && body.as_bytes()[pos - 1] == b'\r' => ass_core::LineEnding::CrLf,
            _ => ass_core::LineEnding::Lf,
        }
    };
    (has_bom, line_ending, body)
}

/// Zero-allocation line iterator splitting on `\r\n`, `\n`, and standalone Mac `\r`.
///
/// Fast-paths LF-only inputs directly to `str::lines()` (SIMD `memchr`) and falls back to
/// `\r`-aware scanning only when `\r` is present in the text.
pub(crate) fn split_lines_any(text: &str) -> impl Iterator<Item = &str> {
    split_lines_any_known_cr(text, text.contains('\r'))
}

pub(crate) fn split_lines_any_known_cr(text: &str, has_cr: bool) -> impl Iterator<Item = &str> {
    enum SplitLinesAny<'a> {
        Lf(std::str::Lines<'a>),
        WithCr(&'a str),
    }
    impl<'a> Iterator for SplitLinesAny<'a> {
        type Item = &'a str;

        #[inline]
        fn next(&mut self) -> Option<Self::Item> {
            match self {
                Self::Lf(it) => it.next(),
                Self::WithCr(rest) => {
                    if rest.is_empty() {
                        return None;
                    }
                    let bytes = rest.as_bytes();
                    let mut i = 0usize;
                    while i < bytes.len() {
                        match bytes[i] {
                            b'\r' => {
                                let line = &rest[..i];
                                let mut end = i + 1;
                                let mut cr_end = end;
                                while cr_end < bytes.len() && bytes[cr_end] == b'\r' {
                                    cr_end += 1;
                                }
                                // Treat `\r+\n` (including legacy double-CR `\r\r\n`) as a single newline,
                                // while preserving `\r\r` without trailing `\n` as two Mac CR breaks.
                                if cr_end < bytes.len() && bytes[cr_end] == b'\n' {
                                    end = cr_end + 1;
                                }
                                *rest = &rest[end..];
                                return Some(line);
                            }
                            b'\n' => {
                                let line = &rest[..i];
                                *rest = &rest[i + 1..];
                                return Some(line);
                            }
                            _ => i += 1,
                        }
                    }
                    let line = *rest;
                    *rest = "";
                    Some(line)
                }
            }
        }
    }
    if has_cr {
        SplitLinesAny::WithCr(text)
    } else {
        SplitLinesAny::Lf(text.lines())
    }
}

#[inline]
fn ends_with_ascii_ci(bytes: &[u8], suffix: &[u8]) -> bool {
    bytes.len() >= suffix.len() && bytes[bytes.len() - suffix.len()..].eq_ignore_ascii_case(suffix)
}

#[cfg(test)]
mod tests {
    use super::SubtitleFormat;
    use crate::microdvd::open_microdvd;
    use crate::ttxt::open_ttxt;
    use crate::txt::{TxtImportOptions, open_txt_with_options};
    use crate::vtt::{parse_vtt, parse_vtt_bytes};
    use ass_core::LineEnding;
    use std::path::Path;

    #[test]
    fn direct_parsers_detect_bom_and_line_ending_and_vtt_warnings() {
        let (vtt_lf, vtt_warn) = parse_vtt("WEBVTT\n\n00:05.000 --> 00:02.000\nInverted\n");
        assert!(!vtt_lf.has_bom);
        assert_eq!(vtt_lf.line_ending, LineEnding::Lf);
        assert!(vtt_warn.iter().any(|w| w.contains("earlier than start")));

        let (vtt_empty, empty_warn) = parse_vtt("WEBVTT\n\n");
        assert!(!vtt_empty.has_bom);
        assert_eq!(vtt_empty.line_ending, LineEnding::Lf);
        assert!(empty_warn.iter().any(|w| w.contains("0 subtitle cues")));

        let (vtt_bom, _) =
            parse_vtt_bytes(b"\xEF\xBB\xBFWEBVTT\r\n\r\n00:01.000 --> 00:02.000\r\nHi\r\n");
        assert!(vtt_bom.has_bom);
        assert_eq!(vtt_bom.line_ending, LineEnding::CrLf);

        let (mdvd_lf, _) = open_microdvd("{0}{25}Hello\n", Some(25.0)).expect("microdvd lf");
        assert!(!mdvd_lf.has_bom);
        assert_eq!(mdvd_lf.line_ending, LineEnding::Lf);
        let (mdvd_bom, _) =
            open_microdvd("\u{FEFF}{0}{25}Hello\r\n", Some(25.0)).expect("microdvd bom");
        assert!(mdvd_bom.has_bom);
        assert_eq!(mdvd_bom.line_ending, LineEnding::CrLf);

        let ttxt_xml = "<TextStream version=\"1.1\"><TextSample sampleTime=\"00:00:01.000\">Hi</TextSample></TextStream>\n";
        let (ttxt_lf, _) = open_ttxt(ttxt_xml).expect("ttxt lf");
        assert!(!ttxt_lf.has_bom);
        assert_eq!(ttxt_lf.line_ending, LineEnding::Lf);
        let (ttxt_bom, _) =
            open_ttxt(&format!("\u{FEFF}{}", ttxt_xml.replace('\n', "\r\n"))).expect("ttxt bom");
        assert!(ttxt_bom.has_bom);
        assert_eq!(ttxt_bom.line_ending, LineEnding::CrLf);

        let (plain_lf, _) =
            open_txt_with_options("Line one\n", &TxtImportOptions::default()).expect("txt lf");
        assert!(!plain_lf.has_bom);
        assert_eq!(plain_lf.line_ending, LineEnding::Lf);
        let (plain_bom, _) =
            open_txt_with_options("\u{FEFF}Line one\r\n", &TxtImportOptions::default())
                .expect("txt bom");
        assert!(plain_bom.has_bom);
        assert_eq!(plain_bom.line_ending, LineEnding::CrLf);
    }

    #[test]
    fn from_path_handles_multibyte_utf8_and_compound_suffixes() {
        assert_eq!(
            SubtitleFormat::from_path(Path::new("Tiếng Việt.txt")),
            Some(SubtitleFormat::PlainText)
        );
        assert_eq!(
            SubtitleFormat::from_path(Path::new("TiếngNhật.txt")),
            Some(SubtitleFormat::PlainText)
        );
        assert_eq!(
            SubtitleFormat::from_path(Path::new("A.ENCORE.TXT")),
            Some(SubtitleFormat::Encore)
        );
        assert_eq!(
            SubtitleFormat::from_path(Path::new("B.TRANSTATION.TXT")),
            Some(SubtitleFormat::TranStation)
        );
        assert_eq!(
            SubtitleFormat::from_path(Path::new("Tiếng Việt.encore.txt")),
            Some(SubtitleFormat::Encore)
        );
        assert_eq!(
            SubtitleFormat::from_path(Path::new("Tiếng Việt.transtation.txt")),
            Some(SubtitleFormat::TranStation)
        );
    }

    #[test]
    fn mac_cr_only_line_endings_parse_across_all_five_text_readers() {
        let srt = "1\r00:00:01,000 --> 00:00:02,000\rLine A\rLine B\r\r2\r00:00:03,000 --> 00:00:04,000\rSecond\r";
        let (srt_s, _) = crate::srt::open_srt(srt).expect("srt mac cr");
        assert_eq!(srt_s.events().count(), 2);

        let vtt =
            "WEBVTT\r\r00:01.000 --> 00:02.000\rFirst VTT\r\r00:03.000 --> 00:04.000\rSecond VTT\r";
        let (vtt_s, vtt_w) = parse_vtt(vtt);
        assert!(vtt_w.is_empty(), "{vtt_w:?}");
        assert_eq!(vtt_s.events().count(), 2);

        let ssa = "[Script Info]\rScriptType: v4.00\r\r[V4 Styles]\rFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, TertiaryColour, BackColour, Bold, Italic, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, AlphaLevel, Encoding\rStyle: Default,Arial,20,65535,65535,0,0,0,0,1,2,0,2,10,10,10,0,1\r\r[Events]\rFormat: Marked, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\rDialogue: Marked=0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Hello CR\rDialogue: Marked=0,0:00:02.00,0:00:03.00,Default,,0,0,0,,Second CR\r";
        let (ssa_s, ssa_w) = crate::ssa::open_ssa(ssa).expect("ssa mac cr");
        assert!(ssa_w.is_empty(), "{ssa_w:?}");
        assert_eq!(ssa_s.events().count(), 2);

        let mdvd = "{1}{1}25.000\r{0}{25}One\r{25}{50}Two\r";
        let (mdvd_s, mdvd_w) = open_microdvd(mdvd, None).expect("microdvd mac cr");
        assert!(mdvd_w.is_empty(), "{mdvd_w:?}");
        assert_eq!(mdvd_s.events().count(), 2);

        let txt = "Alice: Hello\rBob: World\r";
        let (txt_s, _) = open_txt_with_options(txt, &TxtImportOptions::default()).expect("txt cr");
        assert_eq!(txt_s.events().count(), 2);
    }

    const ALL_58_ENCODINGS: [&str; 58] = [
        "Local",
        "UTF-8",
        "UTF-16",
        "UTF-16BE",
        "UTF-16LE",
        "UTF-32",
        "UTF-32BE",
        "UTF-32LE",
        "UTF-7",
        "IBM864",
        "ISO-8859-6",
        "windows-1256",
        "ISO-8859-13",
        "ISO-8859-4",
        "windows-1257",
        "ISO-8859-14",
        "IBM852",
        "ISO-8859-2",
        "windows-1250",
        "GB18030",
        "GB2312",
        "GBK",
        "ISO-2022-CN",
        "Big5",
        "Big5-HKSCS",
        "IBM866",
        "IBM855",
        "ISO-8859-5",
        "KOI8-R",
        "KOI8-U",
        "windows-1251",
        "ISO-8859-7",
        "windows-1253",
        "IBM862",
        "ISO-8859-8-I",
        "windows-1255",
        "EUC-JP",
        "ISO-2022-JP",
        "Shift_JIS",
        "EUC-KR",
        "ISO-2022-KR",
        "JOHAB",
        "UHC",
        "ISO-8859-10",
        "ISO-8859-16",
        "ISO-8859-3",
        "ISO-8859-11",
        "TIS-620",
        "windows-874",
        "IBM857",
        "ISO-8859-9",
        "windows-1254",
        "VISCII",
        "windows-1258",
        "IBM850",
        "ISO-8859-1",
        "ISO-8859-15",
        "windows-1252",
    ];

    #[test]
    fn all_aegisub_58_encoding_labels_decode_and_encode_cleanly() {
        let mut script = crate::ScriptFile::new_default();
        script
            .ensure_events_section_mut()
            .push_event(ass_core::AssEvent::dialogue(
                ass_core::AssTime::ZERO,
                ass_core::AssTime::from_cs(100),
                "Hello Subtitle",
            ));

        for label in ALL_58_ENCODINGS {
            assert!(
                super::is_encoding_supported(label),
                "missing support for {label}"
            );
            let hello_bytes: &[u8] = if label.eq_ignore_ascii_case("UTF-16")
                || label.eq_ignore_ascii_case("UTF-16LE")
            {
                b"H\0e\0l\0l\0o\0"
            } else if label.eq_ignore_ascii_case("UTF-16BE") {
                b"\0H\0e\0l\0l\0o"
            } else if label.eq_ignore_ascii_case("UTF-32") || label.eq_ignore_ascii_case("UTF-32LE")
            {
                b"H\0\0\0e\0\0\0l\0\0\0l\0\0\0o\0\0\0"
            } else if label.eq_ignore_ascii_case("UTF-32BE") {
                b"\0\0\0H\0\0\0e\0\0\0l\0\0\0l\0\0\0o"
            } else {
                b"Hello"
            };
            let (dec, _, _, warn) =
                crate::decode_subtitle_with_label(hello_bytes, label).expect(label);
            assert_eq!(dec, "Hello", "label={label}");
            assert!(warn.is_none(), "label={label}, warn={warn:?}");
            let bytes = crate::write_subtitle_bytes(
                &script,
                SubtitleFormat::Srt,
                &crate::WriteOptions {
                    encoding: label.to_owned(),
                    ..Default::default()
                },
            )
            .expect(label);
            let (rt, _, _, _) = crate::decode_subtitle_with_label(&bytes, label).expect(label);
            assert!(rt.contains("Hello Subtitle"), "label={label}");
        }

        // Roundtrip representative native scripts for the 10 extended encodings.
        for (label, text) in [
            ("UTF-7", "Tiếng Việt + Hello"),
            ("IBM850", "Café naïve"),
            ("IBM852", "Žluťoučký kůň"),
            ("IBM855", "Привет мир"),
            ("IBM857", "İstanbul Türkçe"),
            ("IBM862", "שלום עולם"),
            ("ISO-2022-KR", "안녕하세요"),
            ("ISO-2022-CN", "你好世界"),
            ("JOHAB", "한글 테스트"),
        ] {
            let mut s = crate::ScriptFile::new_default();
            s.ensure_events_section_mut()
                .push_event(ass_core::AssEvent::dialogue(
                    ass_core::AssTime::ZERO,
                    ass_core::AssTime::from_cs(100),
                    text,
                ));
            let encoded = crate::write_subtitle_bytes(
                &s,
                SubtitleFormat::Srt,
                &crate::WriteOptions {
                    encoding: label.to_owned(),
                    ..Default::default()
                },
            )
            .expect(label);
            let (decoded, _, _, warn) =
                crate::decode_subtitle_with_label(&encoded, label).expect(label);
            assert!(warn.is_none(), "label={label} warn={warn:?}");
            assert!(decoded.contains(text), "label={label} decoded={decoded}");
        }
    }

    #[test]
    fn w14_6b_ui_57_encode_text_for_save_honors_bom_and_reports_unmappable() {
        let sample = "\u{FEFF}Dialogue: Hello 世界";
        let (utf8_no_bom, u1) = crate::encode_text_for_save(sample, "UTF-8", false);
        assert!(!u1);
        assert!(!utf8_no_bom.starts_with(&[0xEF, 0xBB, 0xBF]));
        assert_eq!(
            std::str::from_utf8(&utf8_no_bom).expect("valid utf8"),
            "Dialogue: Hello 世界"
        );

        let (utf8_bom, u2) = crate::encode_text_for_save("Dialogue: Hello", "UTF-8", true);
        assert!(!u2);
        assert!(utf8_bom.starts_with(&[0xEF, 0xBB, 0xBF]));

        let (u16_no_bom, u3) = crate::encode_text_for_save("Hi", "UTF-16LE", false);
        assert!(!u3);
        assert_eq!(u16_no_bom, b"H\0i\0");

        let (u16_bom, u4) = crate::encode_text_for_save("Hi", "UTF-16BE", true);
        assert!(!u4);
        assert_eq!(u16_bom, b"\xFE\xFF\0H\0i");

        let (_bytes, had_unmappable) =
            crate::encode_text_for_save("Hello 日本語", "windows-1252", false);
        assert!(had_unmappable);
    }

    #[test]
    fn unicode_utf8_alias_bom_control_and_lossless_precheck() {
        assert!(super::is_encoding_supported("Unicode (UTF-8)"));
        assert!(super::is_encoding_supported("unicode (utf-8)"));
        let mut script = crate::ScriptFile::new_default();
        script
            .ensure_events_section_mut()
            .push_event(ass_core::AssEvent::dialogue(
                ass_core::AssTime::from_cs(100),
                ass_core::AssTime::from_cs(200),
                "Xin chào 世界",
            ));
        let opts = crate::WriteOptions {
            encoding: "Unicode (UTF-8)".to_owned(),
            ..Default::default()
        };
        let with_bom =
            crate::write_subtitle_bytes_with_bom(&script, SubtitleFormat::Srt, &opts, true)
                .expect("write unicode alias with bom");
        assert!(with_bom.starts_with(&[0xEF, 0xBB, 0xBF]));
        let no_bom =
            crate::write_subtitle_bytes_with_bom(&script, SubtitleFormat::Srt, &opts, false)
                .expect("write unicode alias without bom");
        assert!(!no_bom.starts_with(&[0xEF, 0xBB, 0xBF]));

        let (dec, name, bom, warn) =
            crate::decode_subtitle_with_label(&with_bom, "Unicode (UTF-8)").expect("decode");
        assert_eq!(name, "UTF-8");
        assert!(bom);
        assert!(warn.is_none());
        assert!(dec.contains("Xin chào 世界"));

        assert!(crate::check_text_encoding_lossless("Xin chào", "Unicode (UTF-8)").is_ok());
        assert!(matches!(
            crate::check_text_encoding_lossless("Hello 日本語", "windows-1252"),
            Err(crate::SubtitleFormatError::UnmappableCharacters { .. })
        ));
    }
}
