//! Unified subtitle format readers and writers matching Aegisub 3.5.1 plus `WebVTT`.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

pub mod ass;
pub mod ebu_stl;
pub mod encore;
pub mod microdvd;
pub mod srt;
pub mod ssa;
pub mod transtation;
pub mod ttxt;
pub mod txt;
pub mod vtt;

use ass_core::{ScriptFile, decode_bytes_cow};
use encoding_rs::{Encoding, UTF_8, UTF_16BE, UTF_16LE};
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
            let trimmed = name.trim();
            if trimmed.len() >= ".encore.txt".len()
                && trimmed[trimmed.len() - ".encore.txt".len()..]
                    .eq_ignore_ascii_case(".encore.txt")
            {
                return Some(Self::Encore);
            }
            if trimmed.len() >= ".transtation.txt".len()
                && trimmed[trimmed.len() - ".transtation.txt".len()..]
                    .eq_ignore_ascii_case(".transtation.txt")
            {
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
    #[error("MicroDVD file has no FPS header; please choose a framerate")]
    MicroDvdFpsRequired,
    #[error("subtitle parse error: {0}")]
    ParseError(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

fn resolve_encoding(label: &str) -> Result<&'static Encoding, SubtitleFormatError> {
    let trimmed = label.trim();
    if trimmed.is_empty() {
        return Err(SubtitleFormatError::InvalidEncoding(label.to_owned()));
    }
    Encoding::for_label(trimmed.as_bytes())
        .ok_or_else(|| SubtitleFormatError::InvalidEncoding(label.to_owned()))
}

fn decode_with_options<'a>(
    bytes: &'a [u8],
    encoding_opt: Option<&str>,
) -> Result<(Cow<'a, str>, String, bool, Option<String>), SubtitleFormatError> {
    if let Some(enc_label) = encoding_opt {
        let enc = resolve_encoding(enc_label)?;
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
        let (cow, had_errors) = enc.decode_without_bom_handling(rest);
        let warn = had_errors.then(|| {
            format!(
                "encoding `{}` contained invalid byte sequences replaced with U+FFFD",
                enc.name()
            )
        });
        Ok((cow, enc.name().to_owned(), has_bom, warn))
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

    let (text, detected_encoding, has_bom, enc_warning) =
        decode_with_options(bytes, opts.encoding.as_deref())?;
    let mut res = open_subtitle_text(&text, format, opts)?;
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

    let (script, warnings) = match format {
        SubtitleFormat::Ass => ass::open_ass(text)?,
        SubtitleFormat::Ssa => ssa::open_ssa(text)?,
        SubtitleFormat::Srt => srt::open_srt(text)?,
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
            txt::open_txt_with_options(text, &txt_opts)?
        }
        SubtitleFormat::Ttxt => ttxt::open_ttxt(text)?,
        SubtitleFormat::WebVtt => {
            let (s, mut w) = vtt::parse_vtt(text);
            if s.events_section().is_none_or(|e| e.event_count() == 0) {
                w.push("WebVTT file contains 0 subtitle cues".to_owned());
            }
            (s, w)
        }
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
        SubtitleFormat::Encore => Ok(encore::write_encore(script)),
        SubtitleFormat::TranStation => Ok(transtation::write_transtation(script)),
        SubtitleFormat::EbuStl => Err(SubtitleFormatError::UnsupportedFormat(
            "EBU STL is a binary format; use write_subtitle_bytes or ebu_stl::write_ebu_stl"
                .to_owned(),
        )),
    }
}

/// Serializes `script` to bytes in the specified [`SubtitleFormat`] and `opts.encoding`.
///
/// Supports UTF-8, UTF-16LE/BE (with BOM), Windows-1258, Windows-1252, `Shift_JIS`, GB18030,
/// Big5, EUC-KR, and all WHATWG encodings supported by `encoding_rs`.
pub fn write_subtitle_bytes(
    script: &ScriptFile,
    format: SubtitleFormat,
    opts: &WriteOptions,
) -> Result<Vec<u8>, SubtitleFormatError> {
    if format == SubtitleFormat::EbuStl {
        return ebu_stl::write_ebu_stl(script, &ebu_stl::EbuStlOptions::default());
    }

    let enc = resolve_encoding(&opts.encoding)?;
    let text = write_subtitle_text(script, format, opts)?;

    if enc == UTF_8 {
        return Ok(text.into_bytes());
    }
    if enc == UTF_16LE {
        let stripped = text.strip_prefix('\u{FEFF}').unwrap_or(&text);
        let mut out = Vec::with_capacity(2 + stripped.len() * 2);
        out.extend_from_slice(&[0xFF, 0xFE]);
        for unit in stripped.encode_utf16() {
            out.extend_from_slice(&unit.to_le_bytes());
        }
        return Ok(out);
    }
    if enc == UTF_16BE {
        let stripped = text.strip_prefix('\u{FEFF}').unwrap_or(&text);
        let mut out = Vec::with_capacity(2 + stripped.len() * 2);
        out.extend_from_slice(&[0xFE, 0xFF]);
        for unit in stripped.encode_utf16() {
            out.extend_from_slice(&unit.to_be_bytes());
        }
        return Ok(out);
    }

    let stripped = text.strip_prefix('\u{FEFF}').unwrap_or(&text);
    let (encoded, _actual_enc, _had_unmappable) = enc.encode(stripped);
    Ok(encoded.into_owned())
}
