//! Charset detection on open and "Choose Encoding" dialog when detection confidence is low
//! or decoding produces replacement errors. Offers Aegisub's supported charset list
//! (defaulting to `Local` / system ANSI), with Enter = OK and Esc closing an open combo popup
//! before cancelling the dialog.

use ass_core::charset::{DetectedEncoding, decode_bytes};
use egui::{Align, Key, Modifiers, RichText, ScrollArea, Ui};
use i18n_catalog::Catalog;
use std::path::PathBuf;
use std::sync::Arc;

/// Supported charset list (`(code, display_label)`), defaulting to `Local`.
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
    ("IBM864", "Arabic (IBM864)"),
    ("ISO-8859-6", "Arabic (ISO-8859-6)"),
    ("windows-1256", "Arabic (Windows-1256)"),
    ("ISO-8859-13", "Baltic (ISO-8859-13)"),
    ("ISO-8859-4", "Baltic (ISO-8859-4)"),
    ("windows-1257", "Baltic (Windows-1257)"),
    ("ISO-8859-14", "Celtic (ISO-8859-14)"),
    ("IBM852", "Central European (IBM852)"),
    ("ISO-8859-2", "Central European (ISO-8859-2)"),
    ("windows-1250", "Central European (Windows-1250)"),
    ("GB18030", "Chinese Simplified (GB18030)"),
    ("GB2312", "Chinese Simplified (GB2312)"),
    ("GBK", "Chinese Simplified (GBK)"),
    ("ISO-2022-CN", "Chinese Simplified (ISO-2022-CN)"),
    ("Big5", "Chinese Traditional (Big5)"),
    ("Big5-HKSCS", "Chinese Traditional (Big5-HKSCS)"),
    ("IBM866", "Cyrillic (CP-866)"),
    ("IBM855", "Cyrillic (IBM855)"),
    ("ISO-8859-5", "Cyrillic (ISO-8859-5)"),
    ("KOI8-R", "Cyrillic (KOI8-R)"),
    ("KOI8-U", "Cyrillic (KOI8-U)"),
    ("windows-1251", "Cyrillic (Windows-1251)"),
    ("ISO-8859-7", "Greek (ISO-8859-7)"),
    ("windows-1253", "Greek (Windows-1253)"),
    ("IBM862", "Hebrew (IBM862)"),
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
    ("IBM857", "Turkish (IBM857)"),
    ("ISO-8859-9", "Turkish (ISO-8859-9)"),
    ("windows-1254", "Turkish (Windows-1254)"),
    ("VISCII", "Vietnamese (VISCII)"),
    ("windows-1258", "Vietnamese (Windows-1258)"),
    ("IBM850", "Western (IBM850)"),
    ("ISO-8859-1", "Western (ISO-8859-1)"),
    ("ISO-8859-15", "Western (ISO-8859-15)"),
    ("windows-1252", "Western (Windows-1252)"),
];

/// Decodes raw bytes as RFC 1456 VISCII (including the 6 Vietnamese C0 code points).
#[must_use]
pub fn decode_viscii(bytes: &[u8]) -> String {
    subtitle_formats::decode_viscii(bytes)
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

/// Decodes `bytes` with the named encoding (`"Local"`, `"VISCII"`, UTF-16/32, or any WHATWG
/// `encoding_rs` label) via [`subtitle_formats::decode_subtitle_with_label`].
#[must_use]
pub fn decode_with_encoding(bytes: &[u8], label: &str) -> (String, bool) {
    if let Ok((cow, _, _, warn)) = subtitle_formats::decode_subtitle_with_label(bytes, label) {
        (cow.into_owned(), warn.is_some())
    } else {
        let (cow, _, had_errors) = encoding_rs::UTF_8.decode(bytes);
        (cow.into_owned(), had_errors)
    }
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
        || encoding.eq_ignore_ascii_case("UTF-16BE")
        || (encoding.eq_ignore_ascii_case("Local")
            && (bytes.starts_with(&[0xFF, 0xFE]) || bytes.starts_with(&[0xFE, 0xFF])));
    if is_utf16 {
        let aligned = max_len & !1;
        let is_be = encoding.eq_ignore_ascii_case("UTF-16BE")
            || ((encoding.eq_ignore_ascii_case("UTF-16")
                || encoding.eq_ignore_ascii_case("Local"))
                && bytes.starts_with(&[0xFE, 0xFF]));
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
        || (encoding.eq_ignore_ascii_case("Local")
            && (bytes.starts_with(&[0xEF, 0xBB, 0xBF])
                || !cfg!(windows)
                || subtitle_formats::resolve_local_encoding() == encoding_rs::UTF_8
                || std::str::from_utf8(&bytes[..max_len.saturating_sub(4)]).is_ok()))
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
        return max_len;
    }
    // DBCS / variable-width legacy encodings (Shift_JIS, GB18030, GBK, Big5, EUC-KR, EUC-JP,
    // etc.): if slicing at `max_len` splits a trailing multibyte character, back up 1..=3 bytes
    // so valid lines up to byte 4096 don't report false replacement errors.
    if decode_with_encoding(&bytes[..max_len], encoding).1 {
        for back in 1..=3 {
            let Some(pos) = max_len.checked_sub(back) else {
                break;
            };
            if pos > 0 && !decode_with_encoding(&bytes[..pos], encoding).1 {
                return pos;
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
    pub raw_bytes: Arc<Vec<u8>>,
    pub detected_name: String,
    pub selected_encoding: String,
    pub preview_lines: Vec<String>,
    pub preview_had_errors: bool,
}

impl Default for ChooseEncodingState {
    fn default() -> Self {
        Self {
            file_path: PathBuf::new(),
            raw_bytes: Arc::default(),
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
    pub fn from_bytes(
        path: PathBuf,
        raw_bytes: impl Into<Arc<Vec<u8>>>,
        detected_name: &str,
    ) -> Self {
        let mut state = Self {
            file_path: path,
            raw_bytes: raw_bytes.into(),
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

    /// Decodes the full buffer using `self.selected_encoding`, returning `(action, had_errors)`.
    #[must_use]
    pub fn confirm_checked(&self) -> (ChooseEncodingAction, bool) {
        let (decoded_text, had_errors) =
            decode_with_encoding(&self.raw_bytes, &self.selected_encoding);
        (
            ChooseEncodingAction::Confirm {
                path: self.file_path.clone(),
                encoding: self.selected_encoding.clone(),
                decoded_text,
            },
            had_errors,
        )
    }

    /// Decodes the full buffer using `self.selected_encoding` and returns the confirm action.
    #[must_use]
    pub fn confirm(&self) -> ChooseEncodingAction {
        self.confirm_checked().0
    }
}

fn encoding_list_key_step(ui: &Ui, cur_idx: usize, count: usize) -> Option<usize> {
    if count == 0 || !ui.is_enabled() || egui::Popup::is_any_open(ui.ctx()) {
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
    list_h: f32,
    preview_h: f32,
) -> bool {
    let mut double_clicked = false;
    let enc_hdr = catalog
        .get("dlg-encoding-label")
        .unwrap_or("Character encoding:");
    let colors = crate::hud::hud_colors_from_visuals(ui.visuals());
    crate::hud::paint_visuals_section_header(ui, &colors, enc_hdr);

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

    // Virtualise the 58-entry list with `show_rows` so only visible rows are laid out and
    // off-screen rows never poke past the dialog edge in AccessKit (W22 G2).
    let row_h = ui
        .text_style_height(&egui::TextStyle::Button)
        .max(ui.spacing().interact_size.y);
    let step_y = row_h + ui.spacing().item_spacing.y;

    crate::hud::cyber_well_visuals(ui, |ui| {
        let mut scroll = ScrollArea::vertical()
            .id_salt("hlouis_choose_encoding_list")
            .animated(false)
            .min_scrolled_height(list_h)
            .max_height(list_h);
        if moved_by_key || just_opened {
            #[allow(clippy::cast_precision_loss)]
            let target = (next_idx as f32 * step_y - (list_h - row_h) * 0.5).max(0.0);
            scroll = scroll.vertical_scroll_offset(target);
        }
        scroll.show_rows(ui, row_h, count, |ui, row_range| {
            ui.set_min_width(ui.available_width());
            for idx in row_range {
                let Some(&(code, label)) = ENCODING_CHOICES.get(idx) else {
                    continue;
                };
                let disp = if code.eq_ignore_ascii_case("Local") {
                    catalog.get("dlg-encoding-local").unwrap_or(label)
                } else {
                    label
                };
                let selected = idx == next_idx;
                let resp = ui.add(
                    egui::Button::selectable(selected, disp).min_size(egui::Vec2::new(0.0, row_h)),
                );
                if ui.is_enabled() && (just_opened || moved_by_key) && selected {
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
    crate::hud::paint_visuals_section_header(
        ui,
        &colors,
        catalog.get("dlg-encoding-preview").unwrap_or("Preview"),
    );
    crate::hud::cyber_well_visuals(ui, |ui| {
        ScrollArea::both()
            .id_salt("hlouis_choose_encoding_preview")
            .min_scrolled_height(preview_h)
            .max_height(preview_h)
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                for line in &state.preview_lines {
                    ui.monospace(line);
                }
            });
    });
    double_clicked
}

fn show_encoding_warning_slot(
    ui: &mut Ui,
    lossy_pending: bool,
    preview_had_errors: bool,
    catalog: &Catalog,
) {
    ui.allocate_ui(egui::Vec2::new(ui.available_width(), 18.0), |ui| {
        if lossy_pending {
            ui.colored_label(
                ui.visuals().warn_fg_color,
                catalog.get("dlg-encoding-confirm-lossy").unwrap_or(
                    "Decoding produced replacement characters — click OK again to open anyway.",
                ),
            );
        } else if preview_had_errors {
            ui.colored_label(
                ui.visuals().warn_fg_color,
                catalog
                    .get("dlg-encoding-warn-replacement")
                    .unwrap_or("Warning: replacement characters appeared with this encoding."),
            );
        }
    });
}

fn encoding_scroll_heights(ui: &Ui, body_top: f32) -> (f32, f32) {
    // W22 G2: inside a modal window, adapt the encoding list and preview heights to the
    // available client height so the dialog and its OK / Cancel footer always fit inside small
    // windows (725x485 / 840x520) without overflowing or forcing outer dialog scroll.
    let header_used = (ui.cursor().top() - body_top).max(0.0);
    let area = ui.ctx().memory(|m| m.area_rect(ui.layer_id().id));
    if let Some(area) = area
        && ui.layer_id().order == egui::Order::Foreground
    {
        let chrome_above = (body_top - area.top()).clamp(30.0, 60.0);
        let max_win_h =
            ui_theme::modal::clamped_modal_max_size(ui_theme::modal::client_rect(ui.ctx())).y;
        // 2 section headers & well chrome (~68) + warning slot (18) + footer (~44) + spacing (~42).
        let avail_scroll = (max_win_h - (chrome_above + 12.0) - header_used - 172.0).max(112.0);
        let lh = (avail_scroll * 0.70).clamp(72.0, 190.0);
        let ph = (avail_scroll - lh).clamp(40.0, 84.0);
        (lh, ph)
    } else {
        (190.0, 84.0)
    }
}

/// Renders the "Choose Encoding" dialog into `ui`.
pub fn show_choose_encoding(
    ui: &mut Ui,
    state: &mut ChooseEncodingState,
    catalog: &Catalog,
) -> ChooseEncodingAction {
    let popup_was_open = egui::Popup::is_any_open(ui.ctx());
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
    let body_top = ui.cursor().top();
    crate::hud::cyber_card_visuals(ui, "", |ui| {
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
    });
    ui.add_space(4.0);

    let (list_h, preview_h) = encoding_scroll_heights(ui, body_top);

    let lossy_id = ui.make_persistent_id("hlouis_choose_encoding_lossy_confirm");
    if just_opened {
        ui.ctx().data_mut(|d| d.remove::<String>(lossy_id));
    }

    let double_clicked =
        show_encoding_list_and_preview(ui, state, catalog, just_opened, list_h, preview_h);
    let lossy_pending = ui
        .ctx()
        .data(|d| d.get_temp::<String>(lossy_id))
        .is_some_and(|enc| enc.eq_ignore_ascii_case(&state.selected_encoding));
    if !lossy_pending {
        ui.ctx().data_mut(|d| {
            let prev = d.get_temp::<String>(lossy_id);
            if prev.is_some_and(|p| !p.eq_ignore_ascii_case(&state.selected_encoding)) {
                d.remove::<String>(lossy_id);
            }
        });
    }
    show_encoding_warning_slot(ui, lossy_pending, state.preview_had_errors, catalog);

    let ok_lbl = catalog.get("btn-ok").unwrap_or("OK");
    let cancel_lbl = catalog.get("btn-cancel").unwrap_or("Cancel");
    let [ok_clicked, cancel_clicked] =
        ui_theme::dialog_footer_buttons(ui, [(ok_lbl, true, true), (cancel_lbl, true, false)]);

    let try_confirm = |ui: &Ui, st: &mut ChooseEncodingState| -> ChooseEncodingAction {
        let (act, had_errors) = st.confirm_checked();
        if had_errors && !lossy_pending {
            st.preview_had_errors = true;
            ui.ctx()
                .data_mut(|d| d.insert_temp(lossy_id, st.selected_encoding.clone()));
            ChooseEncodingAction::None
        } else {
            ui.ctx().data_mut(|d| d.remove::<String>(lossy_id));
            act
        }
    };

    if double_clicked || ok_clicked {
        action = try_confirm(ui, state);
    } else if cancel_clicked {
        ui.ctx().data_mut(|d| d.remove::<String>(lossy_id));
        action = ChooseEncodingAction::Cancel;
    }

    if action == ChooseEncodingAction::None {
        if !cancel_clicked && ui_theme::modal::consume_dialog_key(ui, popup_was_open, Key::Enter) {
            action = try_confirm(ui, state);
        } else if ui_theme::modal::consume_dialog_key(ui, popup_was_open, Key::Escape) {
            ui.ctx().data_mut(|d| d.remove::<String>(lossy_id));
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
    fn encoding_choices_has_58_supported_entries_defaulting_to_local() {
        assert_eq!(ENCODING_CHOICES.len(), 58);
        assert_eq!(ENCODING_CHOICES[0], ("Local", "Local"));
        for &(code, label) in ENCODING_CHOICES {
            assert!(
                subtitle_formats::decode_subtitle_with_label(b"hello", code).is_ok(),
                "ENCODING_CHOICES entry ({code}, {label}) must resolve cleanly in subtitle_formats"
            );
        }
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

        for _ in 0..4 {
            harness.key_press(Key::PageDown);
            harness.run();
        }
        harness.key_press(Key::ArrowDown);
        harness.run();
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

    #[test]
    fn local_encoding_honors_bom_utf8_and_os_ansi_bytes() {
        let (bom_text, bom_err) = decode_with_encoding(b"\xEF\xBB\xBFXin ch\xC3\xA0o", "Local");
        assert_eq!(bom_text, "Xin chào");
        assert!(!bom_err);

        let (utf8_text, utf8_err) = decode_with_encoding("Tiếng Việt".as_bytes(), "local");
        assert_eq!(utf8_text, "Tiếng Việt");
        assert!(!utf8_err);

        let cp1258 = b"1\n00:00:01,000 --> 00:00:02,000\nXin ch\xE0o Vi\xEA\xF2t\n";
        let (decoded, _) = decode_with_encoding(cp1258, "Local");
        assert!(decoded.contains("00:00:01,000 --> 00:00:02,000"));
    }

    #[test]
    fn dbcs_preview_boundary_avoids_splitting_4096th_byte_and_warns_before_lossy_confirm() {
        use std::cell::RefCell;
        use std::rc::Rc;

        // 2047 full-width 'あ' (2047*2 = 4094 bytes) + 'a' (1 byte -> 4095) + 'あ' (2 bytes -> 4097 bytes)
        // places the trailing 2-byte Shift_JIS kanji across byte index 4095..4097!
        let mut s = "あ".repeat(2047);
        s.push('a');
        s.push('あ');
        let (sjis, _, enc_err) = encoding_rs::SHIFT_JIS.encode(&s);
        assert!(!enc_err);
        assert!(sjis.len() > 4096);
        let mut st = ChooseEncodingState::from_bytes(
            PathBuf::from("dbcs.ass"),
            sjis.into_owned(),
            "Shift_JIS",
        );
        "Shift_JIS".clone_into(&mut st.selected_encoding);
        st.refresh_preview();
        assert!(
            !st.preview_had_errors,
            "Shift_JIS preview must back up before split 2-byte kanji at byte 4096"
        );

        // Lossy UTF-8 open on invalid raw bytes requires second OK/Enter confirmation.
        let bad_utf8 = b"\xFF\xFE\x80\x81invalid".to_vec();
        let state = Rc::new(RefCell::new((
            ChooseEncodingState::from_bytes(PathBuf::from("bad.srt"), bad_utf8, "UTF-8"),
            ChooseEncodingAction::None,
        )));
        {
            let mut g = state.borrow_mut();
            "UTF-8".clone_into(&mut g.0.selected_encoding);
            g.0.refresh_preview();
        }
        let state_ui = Rc::clone(&state);
        let cat = Catalog::for_locale(Locale::En);
        let mut harness = Harness::builder()
            .with_size(egui::Vec2::new(440.0, 440.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                ui.ctx()
                    .set_missing_glyph_policy(egui::MissingGlyphPolicy::Tofu);
                let mut g = state_ui.borrow_mut();
                let (ref mut st, ref mut last) = *g;
                let act = show_choose_encoding(ui, st, &cat);
                if act != ChooseEncodingAction::None {
                    *last = act;
                }
            });
        harness.run();
        harness.get_by_label("OK").click();
        harness.run();
        assert_eq!(
            state.borrow().1,
            ChooseEncodingAction::None,
            "first OK click on lossy decode must warn and request confirmation"
        );
        harness.get_by_label("OK").click();
        harness.run();
        assert!(matches!(
            state.borrow().1,
            ChooseEncodingAction::Confirm { .. }
        ));
    }
}
