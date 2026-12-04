//! Charset detection on open and "Choose Encoding" dialog when detection confidence is low
//! or decoding produces replacement errors. Offers Aegisub's full 58-entry iconv charset list
//! (defaulting to `Local` / system ANSI), with Enter = OK and Esc closing an open combo popup
//! before cancelling the dialog.

use ass_core::charset::{DetectedEncoding, decode_bytes};
use egui::{Align, Key, Modifiers, RichText, ScrollArea, Ui};
use encoding_rs::Encoding;
use i18n_catalog::Catalog;
use std::path::PathBuf;

/// Aegisub's full 58-entry iconv charset list (`(code, display_label)`), defaulting to `Local`.
pub const ENCODING_CHOICES: &[(&str, &str)] = &[
    ("Local", "Local"),
    ("UTF-8", "Unicode (UTF-8)"),
    ("UTF-16", "Unicode (UTF-16)"),
    ("UTF-16BE", "Unicode (UTF-16BE)"),
    ("UTF-16LE", "Unicode (UTF-16LE)"),
    ("UTF-32", "Unicode (UTF-32)"),
    ("UTF-32BE", "Unicode (UTF-32BE)"),
    ("UTF-32LE", "Unicode (UTF-32LE)"),
    ("UTF-7", "Unicode (UTF-7)"),
    ("IBM864", "Arabic (IBM-864)"),
    ("ISO-8859-6", "Arabic (ISO-8859-6)"),
    ("windows-1256", "Arabic (Windows-1256)"),
    ("ISO-8859-13", "Baltic (ISO-8859-13)"),
    ("ISO-8859-4", "Baltic (ISO-8859-4)"),
    ("windows-1257", "Baltic (Windows-1257)"),
    ("ISO-8859-14", "Celtic (ISO-8859-14)"),
    ("IBM852", "Central European (IBM-852)"),
    ("ISO-8859-2", "Central European (ISO-8859-2)"),
    ("windows-1250", "Central European (Windows-1250)"),
    ("GB18030", "Chinese Simplified (GB18030)"),
    ("GB2312", "Chinese Simplified (GB2312)"),
    ("GBK", "Chinese Simplified (GBK)"),
    ("ISO-2022-CN", "Chinese Simplified (ISO-2022-CN)"),
    ("Big5", "Chinese Traditional (Big5)"),
    ("Big5-HKSCS", "Chinese Traditional (Big5-HKSCS)"),
    ("IBM866", "Cyrillic (CP-866)"),
    ("IBM855", "Cyrillic (IBM-855)"),
    ("ISO-8859-5", "Cyrillic (ISO-8859-5)"),
    ("KOI8-R", "Cyrillic (KOI8-R)"),
    ("KOI8-U", "Cyrillic (KOI8-U)"),
    ("windows-1251", "Cyrillic (Windows-1251)"),
    ("ISO-8859-7", "Greek (ISO-8859-7)"),
    ("windows-1253", "Greek (Windows-1253)"),
    ("IBM862", "Hebrew (IBM-862)"),
    ("ISO-8859-8-I", "Hebrew (ISO-8859-8-I)"),
    ("windows-1255", "Hebrew (Windows-1255)"),
    ("EUC-JP", "Japanese (EUC-JP)"),
    ("ISO-2022-JP", "Japanese (ISO-2022-JP)"),
    ("Shift_JIS", "Japanese (Shift_JIS)"),
    ("EUC-KR", "Korean (EUC-KR)"),
    ("ISO-2022-KR", "Korean (ISO-2022-KR)"),
    ("JOHAB", "Korean (JOHAB)"),
    ("UHC", "Korean (UHC)"),
    ("ISO-8859-10", "Nordic (ISO-8859-10)"),
    ("ISO-8859-16", "Romanian (ISO-8859-16)"),
    ("ISO-8859-3", "South European (ISO-8859-3)"),
    ("ISO-8859-11", "Thai (ISO-8859-11)"),
    ("TIS-620", "Thai (TIS-620)"),
    ("windows-874", "Thai (Windows-874)"),
    ("IBM857", "Turkish (IBM-857)"),
    ("ISO-8859-9", "Turkish (ISO-8859-9)"),
    ("windows-1254", "Turkish (Windows-1254)"),
    ("VISCII", "Vietnamese (VISCII)"),
    ("windows-1258", "Vietnamese (Windows-1258)"),
    ("IBM850", "Western (IBM-850)"),
    ("ISO-8859-1", "Western (ISO-8859-1)"),
    ("ISO-8859-15", "Western (ISO-8859-15)"),
    ("windows-1252", "Western (Windows-1252)"),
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

/// Decodes `bytes` with the named encoding (`"Local"`, `"VISCII"`, UTF-16/32, or any WHATWG
/// `encoding_rs` label).
#[must_use]
pub fn decode_with_encoding(bytes: &[u8], label: &str) -> (String, bool) {
    if label.eq_ignore_ascii_case("VISCII") {
        return (decode_viscii(bytes), false);
    }
    if label.eq_ignore_ascii_case("Local") {
        // System ANSI fallback: windows-1252 on Windows, UTF-8 on Unix-like systems.
        let enc = if cfg!(windows) {
            encoding_rs::WINDOWS_1252
        } else {
            encoding_rs::UTF_8
        };
        let (cow, _, had_errors) = enc.decode(bytes);
        return (cow.into_owned(), had_errors);
    }
    if label.eq_ignore_ascii_case("UTF-16") {
        let enc = if bytes.starts_with(&[0xFE, 0xFF]) {
            encoding_rs::UTF_16BE
        } else {
            encoding_rs::UTF_16LE
        };
        let (cow, _, had_errors) = enc.decode(bytes);
        return (cow.into_owned(), had_errors);
    }
    if label.eq_ignore_ascii_case("UTF-32BE") {
        return decode_utf32(bytes, true);
    }
    if label.eq_ignore_ascii_case("UTF-32LE") {
        return decode_utf32(bytes, false);
    }
    if label.eq_ignore_ascii_case("UTF-32") {
        let be = bytes.starts_with(&[0x00, 0x00, 0xFE, 0xFF]);
        return decode_utf32(bytes, be);
    }
    let mapped = match label.to_ascii_uppercase().as_str() {
        "UHC" => "EUC-KR",
        "ISO-8859-11" | "TIS-620" => "windows-874",
        "GB2312" => "GBK",
        _ => label,
    };
    let enc = Encoding::for_label(mapped.as_bytes()).unwrap_or(encoding_rs::UTF_8);
    let (cow, _, had_errors) = enc.decode(bytes);
    (cow.into_owned(), had_errors)
}

/// Computes a safe preview byte prefix length (`<= max_len`) that avoids slicing in the middle
/// of a multi-byte UTF-8, Shift-JIS, GB18030, UTF-16, or UTF-32 code unit when `bytes.len() > max_len`.
fn preview_sample_len(bytes: &[u8], max_len: usize, encoding: &str) -> usize {
    if bytes.len() <= max_len {
        return bytes.len();
    }
    if encoding.eq_ignore_ascii_case("UTF-32")
        || encoding.eq_ignore_ascii_case("UTF-32LE")
        || encoding.eq_ignore_ascii_case("UTF-32BE")
    {
        return max_len & !3;
    }
    let is_utf16 = encoding.eq_ignore_ascii_case("UTF-16")
        || encoding.eq_ignore_ascii_case("UTF-16LE")
        || encoding.eq_ignore_ascii_case("UTF-16BE");
    if is_utf16 {
        let aligned = max_len & !1;
        let is_be = encoding.eq_ignore_ascii_case("UTF-16BE")
            || (encoding.eq_ignore_ascii_case("UTF-16") && bytes.starts_with(&[0xFE, 0xFF]));
        let pat = if is_be {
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
    if let Some(nl) = bytes[..max_len].iter().rposition(|&b| b == b'\n') {
        return nl + 1;
    }
    if encoding.eq_ignore_ascii_case("UTF-8")
        || encoding.eq_ignore_ascii_case("UTF8")
        || (encoding.eq_ignore_ascii_case("Local") && !cfg!(windows))
    {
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
#[derive(Debug, Clone)]
pub struct ChooseEncodingState {
    pub file_path: PathBuf,
    pub raw_bytes: Vec<u8>,
    pub detected_name: String,
    pub selected_encoding: String,
    pub preview_lines: Vec<String>,
    pub preview_had_errors: bool,
}

impl Default for ChooseEncodingState {
    fn default() -> Self {
        Self {
            file_path: PathBuf::new(),
            raw_bytes: Vec::new(),
            detected_name: String::new(),
            selected_encoding: "Local".to_owned(),
            preview_lines: Vec::new(),
            preview_had_errors: false,
        }
    }
}

impl ChooseEncodingState {
    /// Initializes the dialog state from a pending file's raw bytes and heuristic detection
    /// (always defaulting the listbox selection to `"Local"`, matching Aegisub 3.5.1, while
    /// preserving `detected_name` for informational display).
    #[must_use]
    pub fn from_bytes(path: PathBuf, raw_bytes: Vec<u8>, detected_name: &str) -> Self {
        let mut state = Self {
            file_path: path,
            raw_bytes,
            detected_name: detected_name.to_owned(),
            selected_encoding: "Local".to_owned(),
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

fn encoding_list_key_step(ui: &Ui, cur_idx: usize, count: usize) -> Option<usize> {
    if count == 0 {
        return None;
    }
    let last = count - 1;
    let next = if ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowDown)) {
        (cur_idx + 1).min(last)
    } else if ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowUp)) {
        cur_idx.saturating_sub(1)
    } else if ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::PageDown)) {
        (cur_idx + 10).min(last)
    } else if ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::PageUp)) {
        cur_idx.saturating_sub(10)
    } else if ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Home)) {
        0
    } else if ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::End)) {
        last
    } else {
        return None;
    };
    (next != cur_idx).then_some(next)
}

fn show_encoding_list_and_preview(
    ui: &mut Ui,
    state: &mut ChooseEncodingState,
    catalog: &Catalog,
    just_opened: bool,
) -> bool {
    let mut double_clicked = false;
    ui.label(
        catalog
            .get("dlg-encoding-label")
            .unwrap_or("Character encoding:"),
    );

    let count = ENCODING_CHOICES.len();
    let cur_idx = ENCODING_CHOICES
        .iter()
        .position(|&(code, _)| code.eq_ignore_ascii_case(&state.selected_encoding))
        .unwrap_or(0);
    let next_idx = encoding_list_key_step(ui, cur_idx, count).unwrap_or(cur_idx);
    let moved_by_key = next_idx != cur_idx;

    let mut changed = false;
    if moved_by_key && let Some(&(code, _)) = ENCODING_CHOICES.get(next_idx) {
        code.clone_into(&mut state.selected_encoding);
        changed = true;
    }

    ui_theme::sunken_list_frame(ui).show(ui, |ui| {
        ScrollArea::vertical()
            .id_salt("hlouis_choose_encoding_list")
            .animated(false)
            .min_scrolled_height(185.0)
            .max_height(195.0)
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                for (idx, &(code, label)) in ENCODING_CHOICES.iter().enumerate() {
                    let disp = if code.eq_ignore_ascii_case("Local") {
                        catalog.get("dlg-encoding-local").unwrap_or(label)
                    } else {
                        label
                    };
                    let selected = idx == next_idx;
                    let resp = ui.selectable_label(selected, disp);
                    if (just_opened || moved_by_key) && selected {
                        resp.request_focus();
                    }
                    if resp.gained_focus() || (moved_by_key && selected) {
                        resp.scroll_to_me(Some(Align::Center));
                    }
                    if resp.clicked() && !ui.input(|i| i.key_pressed(Key::Enter)) {
                        resp.request_focus();
                        if !selected {
                            code.clone_into(&mut state.selected_encoding);
                            changed = true;
                        }
                    }
                    if resp.double_clicked() {
                        code.clone_into(&mut state.selected_encoding);
                        changed = true;
                        double_clicked = true;
                    }
                }
            });
    });

    if changed {
        state.refresh_preview();
    }

    ui.add_space(4.0);
    ui.label(RichText::new(catalog.get("dlg-encoding-preview").unwrap_or("Preview")).strong());
    ui_theme::sunken_list_frame(ui).show(ui, |ui| {
        ScrollArea::vertical()
            .id_salt("hlouis_choose_encoding_preview")
            .min_scrolled_height(72.0)
            .max_height(96.0)
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                for line in &state.preview_lines {
                    ui.monospace(line);
                }
            });
    });
    ui.allocate_ui(egui::Vec2::new(ui.available_width(), 18.0), |ui| {
        if state.preview_had_errors {
            ui.colored_label(
                ui.visuals().warn_fg_color,
                catalog
                    .get("dlg-encoding-warn-replacement")
                    .unwrap_or("Warning: replacement characters appeared with this encoding."),
            );
        }
    });

    double_clicked
}

/// Renders the "Choose Encoding" dialog into `ui`.
pub fn show_choose_encoding(
    ui: &mut Ui,
    state: &mut ChooseEncodingState,
    catalog: &Catalog,
) -> ChooseEncodingAction {
    let mut action = ChooseEncodingAction::None;

    if state.selected_encoding.trim().is_empty() {
        "Local".clone_into(&mut state.selected_encoding);
        if !state.raw_bytes.is_empty() {
            state.refresh_preview();
        }
    }

    let cur_pass = ui.ctx().cumulative_pass_nr();
    let pass_id = ui.make_persistent_id("hlouis_choose_encoding_last_pass");
    let prev_pass = ui.ctx().data(|d| d.get_temp::<u64>(pass_id)).unwrap_or(0);
    let just_opened = cur_pass.saturating_sub(prev_pass) > 1;
    ui.ctx().data_mut(|d| d.insert_temp(pass_id, cur_pass));

    let default_file_name = catalog
        .get("dlg-encoding-default-file")
        .unwrap_or("subtitle file");
    let file_name = state
        .file_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(default_file_name);
    let mut header = String::new();
    if !catalog.format_into(
        "dlg-encoding-uncertain",
        &[("file", file_name)],
        &mut header,
    ) {
        header = format!("Uncertain character encoding for '{file_name}'.");
    }
    ui.label(RichText::new(header).strong());
    let mut guess = String::new();
    if !catalog.format_into(
        "dlg-encoding-guess",
        &[("encoding", &state.detected_name)],
        &mut guess,
    ) {
        guess = format!("Auto-detected guess: {}", state.detected_name);
    }
    ui.small(guess);
    ui.separator();

    let double_clicked = show_encoding_list_and_preview(ui, state, catalog, just_opened);

    let ok_lbl = catalog.get("btn-ok").unwrap_or("OK");
    let cancel_lbl = catalog.get("btn-cancel").unwrap_or("Cancel");
    let [ok_clicked, cancel_clicked] =
        ui_theme::dialog_footer_buttons(ui, [(ok_lbl, true, true), (cancel_lbl, true, false)]);

    if double_clicked || ok_clicked {
        action = state.confirm();
    } else if cancel_clicked {
        action = ChooseEncodingAction::Cancel;
    }

    if action == ChooseEncodingAction::None {
        if ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter)) {
            action = state.confirm();
        } else if ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
            action = ChooseEncodingAction::Cancel;
        }
    }

    action
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable;
    use i18n_catalog::Locale;

    #[test]
    fn encoding_choices_has_58_aegisub_entries_defaulting_to_local() {
        assert_eq!(ENCODING_CHOICES.len(), 58);
        assert_eq!(ENCODING_CHOICES[0], ("Local", "Local"));
        let st = ChooseEncodingState::default();
        assert_eq!(st.selected_encoding, "Local");
        let st_empty = ChooseEncodingState::from_bytes(PathBuf::from("a.srt"), b"hi".to_vec(), "");
        assert_eq!(st_empty.selected_encoding, "Local");
        let st_guess =
            ChooseEncodingState::from_bytes(PathBuf::from("a.ass"), b"hi".to_vec(), "Shift_JIS");
        assert_eq!(st_guess.selected_encoding, "Local");
        assert_eq!(st_guess.detected_name, "Shift_JIS");
    }

    #[test]
    fn preview_sample_len_does_not_split_long_utf8_line() {
        let long_line = "ệ".repeat(1500);
        assert!(long_line.len() > 4096);
        let mut state = ChooseEncodingState::from_bytes(
            PathBuf::from("long.srt"),
            long_line.into_bytes(),
            "UTF-8",
        );
        "UTF-8".clone_into(&mut state.selected_encoding);
        state.refresh_preview();
        assert!(
            !state.preview_had_errors,
            "UTF-8 preview must not slice mid-codepoint on a long single line"
        );
    }

    #[test]
    fn listbox_selects_encoding_updates_preview_and_confirms_with_enter() {
        use std::cell::RefCell;
        use std::rc::Rc;

        let cat = Catalog::for_locale(Locale::En);
        let (sjis_bytes, _, _) = encoding_rs::SHIFT_JIS.encode("こんにちは");
        let state = Rc::new(RefCell::new((
            ChooseEncodingState::from_bytes(
                PathBuf::from("test.ass"),
                sjis_bytes.into_owned(),
                "windows-1252",
            ),
            ChooseEncodingAction::None,
        )));
        let state_ui = Rc::clone(&state);
        let cat_c = cat.clone();
        let mut harness = Harness::builder()
            .with_size(egui::Vec2::new(420.0, 440.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                ui.ctx()
                    .set_missing_glyph_policy(egui::MissingGlyphPolicy::Tofu);
                let mut g = state_ui.borrow_mut();
                let (ref mut st, ref mut last) = *g;
                let act = show_choose_encoding(ui, st, &cat_c);
                if act != ChooseEncodingAction::None {
                    *last = act;
                }
            });
        harness.run();

        // Always defaults to "Local" regardless of detected guess.
        assert_eq!(state.borrow().0.selected_encoding, "Local");
        assert!(harness.query_by_label("Character encoding:").is_some());

        // Click a visible top row, then scroll via PageDown/ArrowDown into the 195px viewport and click Shift_JIS.
        harness.get_by_label("Unicode (UTF-8)").click();
        harness.run();
        assert_eq!(state.borrow().0.selected_encoding, "UTF-8");

        for _ in 0..3 {
            harness.key_press(Key::PageDown);
            harness.run();
        }
        for _ in 0..6 {
            harness.key_press(Key::ArrowDown);
            harness.run();
        }
        harness.get_by_label("Japanese (Shift_JIS)").click();
        harness.run();
        assert_eq!(state.borrow().0.selected_encoding, "Shift_JIS");
        assert_eq!(
            state.borrow().0.preview_lines.first().map(String::as_str),
            Some("こんにちは")
        );

        harness.key_press(Key::ArrowUp);
        harness.run();
        assert_eq!(state.borrow().0.selected_encoding, "ISO-2022-JP");

        harness.key_press(Key::ArrowDown);
        harness.run();
        assert_eq!(state.borrow().0.selected_encoding, "Shift_JIS");

        harness.key_press(Key::Enter);
        harness.run();
        assert_eq!(
            state.borrow().1,
            ChooseEncodingAction::Confirm {
                path: PathBuf::from("test.ass"),
                encoding: "Shift_JIS".to_owned(),
                decoded_text: "こんにちは".to_owned(),
            }
        );

        // Escape cancels cleanly.
        state.borrow_mut().1 = ChooseEncodingAction::None;
        harness.key_press(Key::Escape);
        harness.run();
        assert_eq!(state.borrow().1, ChooseEncodingAction::Cancel);
    }
}
