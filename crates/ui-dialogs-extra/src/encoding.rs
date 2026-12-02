//! Charset detection on open and "Choose Encoding" dialog when detection confidence is low
//! or decoding produces replacement errors. Supports Windows-1258 and VISCII (RFC 1456).

use ass_core::charset::{DetectedEncoding, decode_bytes};
use egui::{RichText, ScrollArea, Ui};
use encoding_rs::Encoding;
use i18n_catalog::Catalog;
use std::borrow::Cow;
use std::path::PathBuf;

/// Common subtitle encodings shown in the "Choose Encoding" dialog (including Windows-1258 & VISCII).
pub const ENCODING_CHOICES: &[(&str, &str)] = &[
    ("UTF-8", "UTF-8"),
    ("windows-1258", "Windows-1258 (Vietnamese)"),
    ("VISCII", "VISCII (Vietnamese RFC 1456)"),
    ("windows-1252", "Windows-1252 (Western European)"),
    ("Shift_JIS", "Shift_JIS (Japanese)"),
    ("GB18030", "GB18030 (Simplified Chinese)"),
    ("Big5", "Big5 (Traditional Chinese)"),
    ("EUC-KR", "EUC-KR (Korean)"),
    ("windows-1251", "Windows-1251 (Cyrillic)"),
    ("windows-1250", "Windows-1250 (Central European)"),
    ("ISO-8859-1", "ISO-8859-1 (Latin-1)"),
    ("UTF-16LE", "UTF-16LE"),
    ("UTF-16BE", "UTF-16BE"),
];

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
            0x02 => '\u{1EB2}', // Ẳ
            0x05 => '\u{1EB4}', // Ẵ
            0x06 => '\u{1EAA}', // Ẫ
            0x14 => '\u{1EF6}', // Ỷ
            0x19 => '\u{1EF8}', // Ỹ
            0x1E => '\u{1EF4}', // Ỵ
            0x00..=0x7F => char::from(b),
            0x80..=0xFF => VISCII_HIGH_TABLE[usize::from(b - 0x80)],
        };
        out.push(ch);
    }
    out
}

/// Result of inspecting raw subtitle file bytes on open.
#[derive(Debug, Clone)]
pub struct CharsetInspection {
    pub detected: DetectedEncoding,
    /// `true` when detection is high-confidence (BOM, valid UTF-8, clear Windows-1258, or clean
    /// multi-byte CJK with zero decode errors), so the file can open directly without prompting.
    pub is_certain: bool,
    pub decoded_text: String,
}

/// Inspects raw bytes from a subtitle file to decide whether charset detection is confident
/// or requires prompting the user with the "Choose Encoding" dialog.
#[must_use]
pub fn inspect_charset(bytes: &[u8]) -> CharsetInspection {
    let (decoded_text, detected) = decode_bytes(bytes);
    let non_ascii_count = bytes.iter().filter(|&&b| b >= 0x80).count();
    let is_confident_multibyte = matches!(
        detected.name,
        "Shift_JIS" | "GB18030" | "GBK" | "Big5" | "EUC-KR" | "EUC-JP"
    ) && non_ascii_count >= 4;
    let is_confident_vietnamese = detected.name == "windows-1258";
    let is_certain = !detected.had_errors
        && (detected.has_bom
            || detected.name == "UTF-8"
            || is_confident_vietnamese
            || is_confident_multibyte);
    CharsetInspection {
        detected,
        is_certain,
        decoded_text,
    }
}

/// Decodes `bytes` with the named encoding (`"VISCII"` or any WHATWG `encoding_rs` label).
#[must_use]
pub fn decode_with_encoding(bytes: &[u8], label: &str) -> (String, bool) {
    if label.eq_ignore_ascii_case("VISCII") {
        return (decode_viscii(bytes), false);
    }
    let enc = Encoding::for_label(label.as_bytes()).unwrap_or(encoding_rs::UTF_8);
    let (cow, _, had_errors) = enc.decode(bytes);
    (cow.into_owned(), had_errors)
}

/// Computes a safe preview byte prefix length (`<= max_len`) that avoids slicing in the middle
/// of a multi-byte UTF-8, Shift-JIS, GB18030, or UTF-16 code unit when `bytes.len() > max_len`.
fn preview_sample_len(bytes: &[u8], max_len: usize, encoding: &str) -> usize {
    if bytes.len() <= max_len {
        return bytes.len();
    }
    let is_utf16 =
        encoding.eq_ignore_ascii_case("UTF-16LE") || encoding.eq_ignore_ascii_case("UTF-16BE");
    if is_utf16 {
        // Align to an even byte boundary; prefer a UTF-16 newline if present.
        let aligned = max_len & !1;
        let pat = if encoding.eq_ignore_ascii_case("UTF-16BE") {
            [0x00u8, b'\n']
        } else {
            [b'\n', 0x00u8]
        };
        let mut pos = aligned;
        while pos >= 2 {
            if bytes[pos - 2] == pat[0] && bytes[pos - 1] == pat[1] {
                return pos;
            }
            pos -= 2;
        }
        return aligned;
    }
    // For ASCII-superset encodings (UTF-8, Shift_JIS, GB18030, Big5, EUC-KR, Windows-125x, VISCII),
    // `0x0A` (`\n`) never appears as a trail byte, so truncating at the last `\n` guarantees
    // a clean multi-byte character boundary.
    if let Some(nl) = bytes[..max_len].iter().rposition(|&b| b == b'\n') {
        return nl + 1;
    }
    // Single line longer than `max_len`: for UTF-8, walk back past any trailing incomplete
    // multi-byte sequence so preview decoding does not report a spurious replacement error.
    if encoding.eq_ignore_ascii_case("UTF-8") || encoding.eq_ignore_ascii_case("UTF8") {
        let mut start = max_len;
        let floor = max_len.saturating_sub(4);
        while start > floor && (bytes[start - 1] & 0xC0) == 0x80 {
            start -= 1;
        }
        if start > floor {
            let lead = bytes[start - 1];
            let expected = match lead {
                0x00..=0x7F => 1,
                0xC2..=0xDF => 2,
                0xE0..=0xEF => 3,
                0xF0..=0xF4 => 4,
                _ => 0,
            };
            if expected > 1 && (start - 1) + expected > max_len {
                return start - 1;
            }
        }
    }
    max_len
}

/// Outcome emitted by [`show_choose_encoding`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChooseEncodingAction {
    None,
    Confirm {
        path: PathBuf,
        encoding: String,
        decoded_text: String,
    },
    Cancel,
}

/// Persistent UI state for the "Choose Encoding" dialog.
#[derive(Debug, Clone, Default)]
pub struct ChooseEncodingState {
    pub file_path: PathBuf,
    pub raw_bytes: Vec<u8>,
    pub detected_name: String,
    pub selected_encoding: String,
    pub preview_lines: Vec<String>,
    pub preview_had_errors: bool,
}

impl ChooseEncodingState {
    /// Initializes the dialog state from a pending file's raw bytes and heuristic detection.
    #[must_use]
    pub fn from_bytes(path: PathBuf, raw_bytes: Vec<u8>, detected_name: &str) -> Self {
        let mut state = Self {
            file_path: path,
            raw_bytes,
            detected_name: detected_name.to_owned(),
            selected_encoding: detected_name.to_owned(),
            preview_lines: Vec::new(),
            preview_had_errors: false,
        };
        state.refresh_preview();
        state
    }

    /// Re-decodes a short preview snippet using `self.selected_encoding`.
    pub fn refresh_preview(&mut self) {
        let sample_len = preview_sample_len(&self.raw_bytes, 4096, &self.selected_encoding);
        let (decoded, had_errors) =
            decode_with_encoding(&self.raw_bytes[..sample_len], &self.selected_encoding);
        self.preview_had_errors = had_errors;
        self.preview_lines = decoded
            .lines()
            .filter(|l| !l.trim().is_empty())
            .take(8)
            .map(ToOwned::to_owned)
            .collect();
    }

    /// Decodes the full buffer using `self.selected_encoding` and returns the confirm action.
    #[must_use]
    pub fn confirm(&self) -> ChooseEncodingAction {
        let (decoded_text, _) = decode_with_encoding(&self.raw_bytes, &self.selected_encoding);
        ChooseEncodingAction::Confirm {
            path: self.file_path.clone(),
            encoding: self.selected_encoding.clone(),
            decoded_text,
        }
    }
}

fn choice_label(code: &str) -> Cow<'_, str> {
    for &(id, label) in ENCODING_CHOICES {
        if id.eq_ignore_ascii_case(code) {
            return Cow::Borrowed(label);
        }
    }
    Cow::Borrowed(code)
}

/// Renders the "Choose Encoding" dialog into `ui`.
pub fn show_choose_encoding(
    ui: &mut Ui,
    state: &mut ChooseEncodingState,
    catalog: &Catalog,
) -> ChooseEncodingAction {
    let mut action = ChooseEncodingAction::None;
    if state.selected_encoding.trim().is_empty() {
        if state.detected_name.trim().is_empty() {
            "UTF-8".clone_into(&mut state.selected_encoding);
        } else {
            state.selected_encoding.clone_from(&state.detected_name);
        }
        if !state.raw_bytes.is_empty() {
            state.refresh_preview();
        }
    }

    ui.label(
        RichText::new(format!(
            "Uncertain character encoding for '{}'.",
            state
                .file_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("subtitle file")
        ))
        .strong(),
    );
    ui.small(format!("Auto-detected guess: {}", state.detected_name));
    ui.separator();

    let mut changed = false;
    ui.horizontal(|ui| {
        let enc_lbl = ui.label("Character encoding:");
        egui::ComboBox::from_id_salt("hlouis_choose_encoding_combo")
            .selected_text(choice_label(&state.selected_encoding).as_ref())
            .width(240.0)
            .show_ui(ui, |ui| {
                for &(code, label) in ENCODING_CHOICES {
                    if ui
                        .selectable_value(&mut state.selected_encoding, code.to_owned(), label)
                        .clicked()
                    {
                        changed = true;
                    }
                }
            })
            .response
            .labelled_by(enc_lbl.id);
    });
    if changed {
        state.refresh_preview();
    }

    ui.group(|ui| {
        ui.label(RichText::new("Preview").strong());
        ScrollArea::vertical()
            .id_salt("hlouis_choose_encoding_preview")
            .max_height(140.0)
            .show(ui, |ui| {
                for line in &state.preview_lines {
                    ui.monospace(line);
                }
            });
        if state.preview_had_errors {
            ui.colored_label(
                ui.visuals().warn_fg_color,
                "Warning: replacement characters appeared with this encoding.",
            );
        }
    });

    ui.separator();
    ui.horizontal(|ui| {
        if ui.button(catalog.get("btn-ok").unwrap_or("OK")).clicked() {
            action = state.confirm();
        }
        if ui
            .button(catalog.get("btn-cancel").unwrap_or("Cancel"))
            .clicked()
        {
            action = ChooseEncodingAction::Cancel;
        }
    });

    action
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_sample_len_does_not_split_long_utf8_line() {
        // 3-byte Vietnamese character 'ệ' (0xE1 0xBB 0x87) repeated > 4096 bytes with no newline.
        let long_line = "ệ".repeat(1500);
        assert!(long_line.len() > 4096);
        let state = ChooseEncodingState::from_bytes(
            PathBuf::from("long.srt"),
            long_line.into_bytes(),
            "UTF-8",
        );
        assert!(
            !state.preview_had_errors,
            "UTF-8 preview must not slice mid-codepoint on a long single line"
        );
    }
}
