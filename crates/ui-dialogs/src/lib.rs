//! Complete suite of Aegisub 3.2.2 / 3.5.1 + `HLouis` + Template Doctor + Audio Equalizer
//! modal dialogs (`egui 0.37`), wired to [`dialogs_model`], [`settings`], [`commands`],
//! [`mkv_import`], [`hlouis_tools`], [`template_doctor`], [`i18n_catalog`], and
//! [`theme::Palette`].
//!
//! Includes all dialog variants:
//! Shift Times, Timing Post-Processor, Find & Replace, Select Lines, Resample Resolution,
//! Style Manager (catalog + script lists, copy left/right, new/edit/copy/delete/sort/import),
//! Style Editor (font, 4 colours + alpha, margins, outline/shadow, 3×3 alignment grid, preview),
//! Script Properties, Fonts Collector / Check, Jump To, Preferences, Hotkeys Editor (with
//! conflict highlighting), Open Subtitles from Video (`mkv-import`), Crash Recovery,
//! Resolution / YCbCr Mismatch, About, Log Window, `HLouis` Select by Style / Clean Whitespace,
//! Karaoke Templater, Automation > Template Doctor, Attachment Manager, Choose Encoding,
//! Paste Lines Over, Sort Lines, Video Details, Export Subtitles, Audio Equalizer,
//! Open Autosave, Contextual Help, and Unsaved Changes Prompt.

#![forbid(unsafe_code)]
#![allow(clippy::cast_precision_loss)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

pub mod assistants;
pub mod audio_eq;
pub mod automation;
pub mod automation_tools;
pub(crate) mod hud;
pub mod kanji_timer;
pub mod properties_help;
pub mod tools_dialogs;

pub use assistants::{
    OriginalDisplaySource, ResampleExtraState, StylingAssistantState, TranslationAssistantState,
    split_leading_override_tags, split_translation_segments,
};
pub use audio_eq::{
    AudioEqUiState, CURVE_SAMPLES, curve_frequency_hz, evaluate_response_curve,
    show_audio_eq_dialog,
};
pub use automation::{AutomationManagerUiState, LuaDialogUiState};
pub use automation_tools::{
    AutoMacroProgress, MotionApplyUiOptions, MotionTrackerUiState, SvgImportUiState,
    TrackedPoseRow, TrackerConfidenceTier, TrackerMaskUiConfig, TrackerMotionMode,
    TrackerProfileKind, TrackerTab, show_auto_macro_progress_modal,
};
pub use dialogs_model::{LossyEncodingPromptState, LossyEncodingTarget};
pub use kanji_timer::{
    KanjiTimerInputLine, KanjiTimerLineEdit, KanjiTimerState, KanjiTimerUiResult, KaraokeSyllable,
};
pub use properties_help::{
    HelpTopic, PropertiesExtraState, show_help_dialog, show_lossy_encoding_prompt,
    show_properties_dialog, show_unsaved_changes_prompt,
};
pub use tools_dialogs::{
    FrameCheckDialogState, FrameCheckRow, TransformFramerateDialogState, UpdateCheckerUiState,
};

use commands::CommandRegistry;
use dialogs_model::{
    DialogsState, JumpToMode, ShiftAffectKind, ShiftDirectionKind, ShiftModeKind, ShiftTargetKind,
    StyleManagerAction,
};
use egui::{
    Color32, Galley, RichText, Role, ScrollArea, Sense, Stroke, TextStyle, Ui, Vec2, WidgetInfo,
};
use hlouis_tools::{
    BlurGlowConfig, CleanOptions, CleanPreview, ClipShapeConfig, FadeWorksConfig, StyleCountEntry,
};
use i18n_catalog::{Catalog, Locale};
use keyframes::{TimeType, Timecodes};
use mkv_import::{MultiTrackMode, TrackPickerModel};
use settings::AppSettings;
use std::cell::RefCell;
use std::sync::Arc;
use template_doctor::{Diagnostic, Severity};
use theme::Palette;
use ui_theme::{GalleyEpoch, exact_color_edit_button_srgb_localized, rgba};

/// Product identity shared by the window title, dialogs, reports and CLI.
pub const APP_NAME: &str = "HLouisSub";
/// Human release label. Cargo package versions are internal build metadata.
pub const APP_VERSION_LABEL: &str = "Beta 18";

#[inline]
pub(crate) fn labeled_drag_info(enabled: bool, value: f64, label: &str) -> WidgetInfo {
    let mut info = WidgetInfo::drag_value(enabled, value);
    info.label = Some(label.to_owned());
    info
}

/// Reserves a fixed-height inline slot for warnings, hints, or validation errors so dialogs
/// never resize or shift buttons under the cursor.
#[inline]
pub(crate) fn reserved_status_slot(ui: &mut Ui, height: f32, add_contents: impl FnOnce(&mut Ui)) {
    ui.allocate_ui(Vec2::new(ui.available_width(), height), |ui| {
        ui.set_min_height(height);
        add_contents(ui);
    });
}

/// Focuses `resp` on the first frame `active` is opened (or re-opened after closing),
/// returning `true` when focus was requested on this frame.
const DIALOG_LAST_OPEN_KEY: &str = "hlouis_dialog_last_open";

/// Stable egui temp-data ID tracking the last opened dialog for focus-on-open logic.
#[must_use]
pub fn dialog_last_open_id() -> egui::Id {
    egui::Id::NULL.with(DIALOG_LAST_OPEN_KEY)
}

pub(crate) fn focus_first_on_open(
    ui: &mut Ui,
    active: ActiveDialog,
    resp: &egui::Response,
) -> bool {
    let id = dialog_last_open_id();
    let cur_pass = ui.ctx().cumulative_pass_nr();
    let prev = ui.data(|d| d.get_temp::<(ActiveDialog, u64)>(id));
    let should_focus = match prev {
        Some((prev_dlg, prev_pass)) => prev_dlg != active || cur_pass.saturating_sub(prev_pass) > 1,
        None => true,
    };
    if should_focus {
        resp.request_focus();
    }
    ui.data_mut(|d| d.insert_temp(id, (active, cur_pass)));
    should_focus
}

#[inline]
const fn is_time_mask_sep(idx: usize, colon1: usize, colon2: usize, dot: usize) -> bool {
    idx == colon1 || idx == colon2 || idx == dot
}

#[inline]
fn next_time_digit_slot(
    from: usize,
    len: usize,
    colon1: usize,
    colon2: usize,
    dot: usize,
) -> usize {
    let mut s = from;
    while s < len && is_time_mask_sep(s, colon1, colon2, dot) {
        s += 1;
    }
    s.min(len)
}

fn is_valid_ass_time_mask(bytes: &[u8]) -> Option<(usize, usize, usize)> {
    let len = bytes.len();
    if len < 10 || !bytes.is_ascii() {
        return None;
    }
    let colon1 = len - 9;
    let colon2 = len - 6;
    let dot = len - 3;
    if bytes[colon1] != b':' || bytes[colon2] != b':' || bytes[dot] != b'.' {
        return None;
    }
    for (i, &b) in bytes.iter().enumerate() {
        if !is_time_mask_sep(i, colon1, colon2, dot) && !b.is_ascii_digit() {
            return None;
        }
    }
    Some((colon1, colon2, dot))
}

fn parse_or_restore_ass_time(prev: &str, buf: &mut String, fallback_caret: usize) -> usize {
    if let Some(ms) = parse_ass_time_ms(buf) {
        *buf = format_ass_time_ms(ms);
        return buf.len();
    }
    prev.clone_into(buf);
    fallback_caret
}

fn write_time_mask_bytes(out: &[u8], buf: &mut String) {
    if let Ok(s) = std::str::from_utf8(out) {
        s.clone_into(buf);
    }
}

fn zero_time_mask_range(
    out: &mut [u8],
    start: usize,
    end: usize,
    colon1: usize,
    colon2: usize,
    dot: usize,
) {
    for (i, byte) in out.iter_mut().enumerate().take(end).skip(start) {
        if !is_time_mask_sep(i, colon1, colon2, dot) {
            *byte = b'0';
        }
    }
}

/// Applies a burst of typed ASCII digits / separator keys (`:` or `.`) into `out` starting at
/// `start_slot`. Returns `Some(next_caret)` when every byte is valid, or `None` if an invalid
/// character or out-of-range digit is encountered.
fn apply_time_mask_burst(
    out: &mut [u8],
    bytes: &[u8],
    start_slot: usize,
    seps: (usize, usize, usize),
) -> Option<usize> {
    let (colon1, colon2, dot) = seps;
    let len = out.len();
    let mut caret = start_slot.min(len);
    for &b in bytes {
        if b == b':' || b == b'.' {
            if caret < len && out[caret] == b {
                caret = next_time_digit_slot(caret + 1, len, colon1, colon2, dot);
            }
            continue;
        }
        if !b.is_ascii_digit() {
            return None;
        }
        let slot = next_time_digit_slot(caret, len, colon1, colon2, dot);
        if slot >= len || ((slot == colon1 + 1 || slot == colon2 + 1) && b > b'5') {
            return None;
        }
        out[slot] = b;
        caret = next_time_digit_slot(slot + 1, len, colon1, colon2, dot);
    }
    Some(caret)
}

fn apply_ass_time_selection_edit(
    pb: &[u8],
    prev: &str,
    buf: &mut String,
    sa: usize,
    sb: usize,
    seps: (usize, usize, usize),
) -> usize {
    let (colon1, colon2, dot) = seps;
    let len = pb.len();
    let cb = buf.as_bytes();
    let exp_suf_len = len - sb;
    if cb.len() >= sa + exp_suf_len
        && cb[..sa] == pb[..sa]
        && cb[cb.len() - exp_suf_len..] == pb[sb..]
    {
        let mid = &cb[sa..cb.len() - exp_suf_len];
        if mid.is_empty() {
            let mut out = pb.to_vec();
            zero_time_mask_range(&mut out, sa, sb, colon1, colon2, dot);
            write_time_mask_bytes(&out, buf);
            return sa;
        }
        // Full-field paste of a complete ASS time (e.g. "0:05:10.5") normalizes directly.
        if sa == 0 && sb == len && mid.len() >= 7 && parse_ass_time_ms(buf).is_some() {
            return parse_or_restore_ass_time(prev, buf, sa);
        }
        let mut out = pb.to_vec();
        zero_time_mask_range(&mut out, sa, sb, colon1, colon2, dot);
        if let Some(next_caret) = apply_time_mask_burst(&mut out, mid, sa, seps) {
            write_time_mask_bytes(&out, buf);
            return next_caret;
        }
        let single_digit = mid.len() == 1 && mid[0].is_ascii_digit();
        prev.clone_into(buf);
        return if single_digit {
            next_time_digit_slot(sa, len, colon1, colon2, dot)
        } else {
            sa
        };
    }
    parse_or_restore_ass_time(prev, buf, sa)
}

fn apply_ass_time_insert_edit(
    pb: &[u8],
    prev: &str,
    buf: &mut String,
    caret: Option<usize>,
    seps: (usize, usize, usize),
) -> usize {
    let (colon1, colon2, dot) = seps;
    let len = pb.len();
    let cb = buf.as_bytes();
    let exact_caret = caret.filter(|&c| c <= len && cb[..c] == pb[..c] && cb[c + 1..] == pb[c..]);
    let k = if let Some(c) = exact_caret {
        c
    } else {
        let mut scan = 0usize;
        while scan < len && pb[scan] == cb[scan] {
            scan += 1;
        }
        if cb[scan + 1..] != pb[scan..] {
            return parse_or_restore_ass_time(prev, buf, caret.unwrap_or(0));
        }
        scan
    };
    let inserted = cb[k];
    if inserted == b':' || inserted == b'.' {
        prev.clone_into(buf);
        if k < len && pb[k] == inserted {
            return next_time_digit_slot(k + 1, len, colon1, colon2, dot);
        }
        return k.min(len);
    }
    if !inserted.is_ascii_digit() {
        prev.clone_into(buf);
        return k.min(len);
    }
    let slot = next_time_digit_slot(k, len, colon1, colon2, dot);
    if slot >= len || ((slot == colon1 + 1 || slot == colon2 + 1) && inserted > b'5') {
        prev.clone_into(buf);
        return slot;
    }
    let mut out = pb.to_vec();
    out[slot] = inserted;
    write_time_mask_bytes(&out, buf);
    next_time_digit_slot(slot + 1, len, colon1, colon2, dot)
}

fn apply_ass_time_delete_edit(
    pb: &[u8],
    prev: &str,
    buf: &mut String,
    caret: Option<usize>,
    seps: (usize, usize, usize),
) -> Option<usize> {
    let (colon1, colon2, dot) = seps;
    let len = pb.len();
    let cb = buf.as_bytes();
    let (del_idx, is_del_key) = match caret {
        Some(c) if c > 0 && cb[..c - 1] == pb[..c - 1] && cb[c - 1..] == pb[c..] => (c - 1, false),
        Some(c) if c < len && cb[..c] == pb[..c] && cb[c..] == pb[c + 1..] => (c, true),
        _ => {
            let mut scan = 0usize;
            while scan < len - 1 && pb[scan] == cb[scan] {
                scan += 1;
            }
            if cb[scan..] != pb[scan + 1..] {
                return None;
            }
            (scan, false)
        }
    };
    if is_time_mask_sep(del_idx, colon1, colon2, dot) {
        prev.clone_into(buf);
        return Some(if is_del_key {
            (del_idx + 1).min(len)
        } else {
            del_idx
        });
    }
    let mut out = pb.to_vec();
    out[del_idx] = b'0';
    write_time_mask_bytes(&out, buf);
    Some(if is_del_key {
        next_time_digit_slot(del_idx + 1, len, colon1, colon2, dot)
    } else {
        del_idx
    })
}

/// Applies Aegisub fixed-mask overwrite editing to an `H+:MM:SS.cc` (>=10-char) time buffer.
///
/// Overwrites single digits at the caret (or across a selection `prev_sel = Some((a, b))`),
/// automatically skipping `:` and `.` separators, rejecting non-digits and `> '5'` at
/// minute/second tens, replacing deleted digits with `'0'` on `Backspace` / `Delete`,
/// handling same-frame `Ctrl+A` replace-all and multi-character bursts cleanly, and
/// normalizing/restoring on full paste. Works for both single-digit (`H:MM:SS.cc`) and
/// multi-digit (`HH+:MM:SS.cc`, `>= 10h`) hour timestamps.
pub fn apply_ass_time_overwrite_edit(
    prev: &str,
    buf: &mut String,
    prev_sel: Option<(usize, usize)>,
) -> usize {
    let pb = prev.as_bytes();
    let Some(seps) = is_valid_ass_time_mask(pb) else {
        return parse_or_restore_ass_time(prev, buf, 0);
    };
    let (colon1, colon2, dot) = seps;
    let len = pb.len();
    let sel = prev_sel.map(|(a, b)| (a.min(b).min(len), a.max(b).min(len)));
    if !buf.is_ascii() {
        prev.clone_into(buf);
        return sel.map_or(0, |(a, _)| a);
    }
    if let Some((sa, sb)) = sel
        && sa < sb
    {
        return apply_ass_time_selection_edit(pb, prev, buf, sa, sb, seps);
    }
    if buf.len() == len + 1 {
        return apply_ass_time_insert_edit(pb, prev, buf, sel.map(|(c, _)| c), seps);
    }
    if buf.len() == len - 1
        && let Some(next_c) = apply_ass_time_delete_edit(pb, prev, buf, sel.map(|(c, _)| c), seps)
    {
        return next_c;
    }
    let cb = buf.as_bytes();
    let looks_like_full_paste = cb.contains(&b':') && cb.contains(&b'.');
    if looks_like_full_paste && parse_ass_time_ms(buf).is_some() {
        return parse_or_restore_ass_time(prev, buf, sel.map_or(0, |(c, _)| c));
    }
    // Multi-char burst typed at caret without selection (e.g. fast typing delivering 2+ chars/frame).
    if cb.len() > len + 1 {
        let extra = cb.len() - len;
        let k = sel
            .map(|(c, _)| c)
            .filter(|&c| c <= len && cb[..c] == pb[..c] && cb[c + extra..] == pb[c..]);
        let k = k.or_else(|| {
            let mut scan = 0usize;
            while scan < len && pb[scan] == cb[scan] {
                scan += 1;
            }
            (cb[scan + extra..] == pb[scan..]).then_some(scan)
        });
        if let Some(pos) = k {
            let mut out = pb.to_vec();
            if let Some(next_c) = apply_time_mask_burst(&mut out, &cb[pos..pos + extra], pos, seps)
            {
                write_time_mask_bytes(&out, buf);
                return next_c;
            }
        }
    }
    // Same-frame Ctrl+A + replace/clear (prev_sel was stale before TextEdit handled Ctrl+A).
    if cb.len() < len
        && cb
            .iter()
            .all(|&b| b.is_ascii_digit() || b == b':' || b == b'.')
    {
        let mut out = pb.to_vec();
        zero_time_mask_range(&mut out, 0, len, colon1, colon2, dot);
        if let Some(next_c) = apply_time_mask_burst(&mut out, cb, 0, seps) {
            write_time_mask_bytes(&out, buf);
            return next_c;
        }
    }
    parse_or_restore_ass_time(prev, buf, sel.map_or(0, |(c, _)| c))
}

#[derive(Clone, Copy)]
struct TimeMaskSnapshot {
    bytes: [u8; 32],
    len: usize,
}

impl TimeMaskSnapshot {
    fn from_str(s: &str) -> Option<Self> {
        let bytes = s.as_bytes();
        if bytes.len() <= 32 && is_valid_ass_time_mask(bytes).is_some() {
            let mut buf = [0u8; 32];
            buf[..bytes.len()].copy_from_slice(bytes);
            Some(Self {
                bytes: buf,
                len: bytes.len(),
            })
        } else {
            None
        }
    }

    fn as_str(&self) -> Option<&str> {
        std::str::from_utf8(&self.bytes[..self.len]).ok()
    }
}

#[allow(clippy::too_many_arguments)]
fn show_ass_time_overwrite_edit(
    ui: &mut Ui,
    buf: &mut String,
    width: f32,
    id_salt: &str,
    enabled: bool,
    labelled_by_id: Option<egui::Id>,
    focus_on_open: Option<ActiveDialog>,
) -> egui::Response {
    let id = ui.make_persistent_id(id_salt);
    let caret0_id = id.with("open_caret0");
    let prev_snapshot = TimeMaskSnapshot::from_str(buf);
    let prev_sel = egui::TextEdit::load_state(ui.ctx(), id).and_then(|st| {
        st.cursor
            .char_range()
            .map(|r| (usize::from(r.primary.index), usize::from(r.secondary.index)))
    });
    let output = ui
        .add_enabled_ui(enabled, |ui| {
            egui::TextEdit::singleline(buf)
                .id(id)
                .desired_width(width)
                .min_size(Vec2::new(width, 24.0))
                .align(egui::Align2::LEFT_CENTER)
                .margin(egui::Margin::symmetric(8, 3))
                .font(egui::TextStyle::Monospace)
                .show(ui)
        })
        .inner;

    let mut resp = output.response.response;
    if let Some(lbl_id) = labelled_by_id {
        resp = resp.labelled_by(lbl_id);
    }

    let mut state = output.state;
    let mut state_dirty = false;
    if let Some(dlg) = focus_on_open
        && focus_first_on_open(ui, dlg, &resp)
    {
        ui.ctx().data_mut(|d| d.insert_temp(caret0_id, true));
        let cc = egui::text::CCursor::new(0);
        state
            .cursor
            .set_char_range(Some(egui::text::CCursorRange::one(cc)));
        state_dirty = true;
    } else if resp.gained_focus()
        && ui
            .ctx()
            .data_mut(|d| d.remove_temp::<bool>(caret0_id))
            .unwrap_or(false)
    {
        let cc = egui::text::CCursor::new(0);
        state
            .cursor
            .set_char_range(Some(egui::text::CCursorRange::one(cc)));
        state_dirty = true;
    }

    if resp.changed()
        && let Some(ref snap) = prev_snapshot
        && let Some(prev_str) = snap.as_str()
    {
        let next_caret = apply_ass_time_overwrite_edit(prev_str, buf, prev_sel);
        let cc = egui::text::CCursor::new(next_caret);
        state
            .cursor
            .set_char_range(Some(egui::text::CCursorRange::one(cc)));
        state_dirty = true;
    }

    if state_dirty {
        state.store(ui.ctx(), resp.id);
    }
    resp
}

fn format_ass_time_ms(ms: i64) -> String {
    let cs_total = (ms.max(0).saturating_add(5) / 10).cast_unsigned();
    let cs = cs_total % 100;
    let total_secs = cs_total / 100;
    let secs = total_secs % 60;
    let mins = (total_secs / 60) % 60;
    let hours = total_secs / 3600;
    format!("{hours}:{mins:02}:{secs:02}.{cs:02}")
}

fn parse_ass_time_ms(raw: &str) -> Option<i64> {
    let s = raw.trim();
    if s.is_empty()
        || !s.is_ascii()
        || !s
            .bytes()
            .all(|b| b.is_ascii_digit() || b == b':' || b == b'.')
    {
        return None;
    }
    let (hms, cs_str) = match s.split_once('.') {
        Some((left, right)) => (left, Some(right)),
        None => (s, None),
    };
    let cs: i64 = match cs_str {
        Some(c) if !c.bytes().all(|b| b.is_ascii_digit()) => return None,
        Some(c) if c.len() == 1 => c.parse::<i64>().ok()?.checked_mul(10)?,
        Some(c) if c.len() == 2 => c.parse::<i64>().ok()?,
        Some(c) if c.len() >= 3 => c[..2].parse::<i64>().ok()?,
        Some(_) | None => 0,
    };
    let (h, m, sec) = match hms.split_once(':') {
        None => (0i64, 0i64, hms.parse::<i64>().ok()?),
        Some((a, rest)) => match rest.split_once(':') {
            None => (0i64, a.parse::<i64>().ok()?, rest.parse::<i64>().ok()?),
            Some((b, c)) => {
                if c.contains(':') {
                    return None;
                }
                (
                    a.parse::<i64>().ok()?,
                    b.parse::<i64>().ok()?,
                    c.parse::<i64>().ok()?,
                )
            }
        },
    };
    if h < 0 || !(0..60).contains(&m) || !(0..60).contains(&sec) || !(0..100).contains(&cs) {
        return None;
    }
    let hours_ms = h.checked_mul(3_600_000)?;
    let mins_ms = m.checked_mul(60_000)?;
    let secs_ms = sec.checked_mul(1_000)?;
    let centis_ms = cs.checked_mul(10)?;
    hours_ms
        .checked_add(mins_ms)?
        .checked_add(secs_ms)?
        .checked_add(centis_ms)
}

fn jump_to_ms(frame: u32, tc: Option<&Timecodes>, fps: f64) -> i64 {
    if let Some(tc) = tc {
        return tc.frame_to_time_ms(frame, TimeType::Exact).max(0);
    }
    let rate = if fps.is_finite() && fps > 0.0 {
        fps
    } else {
        24_000.0 / 1_001.0
    };
    #[allow(clippy::cast_possible_truncation)]
    let ms = ((f64::from(frame) * 1000.0) / rate).round() as i64;
    ms
}

fn jump_to_frame(ms: i64, tc: Option<&Timecodes>, fps: f64, total_frames: u32) -> u32 {
    if let Some(tc) = tc {
        let frame = tc.time_ms_to_frame(ms, TimeType::Exact);
        return if total_frames == 0 {
            frame
        } else {
            frame.min(total_frames - 1)
        };
    }
    let rate = if fps.is_finite() && fps > 0.0 {
        fps
    } else {
        24_000.0 / 1_001.0
    };
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    {
        ((ms.max(0) as f64 * rate) / 1000.0).round().max(0.0) as u32
    }
}

/// Trait for rendering a live style preview in the Style Editor (implemented by `libass` in the
/// Windows app crate, mocked on Linux/tests).
pub trait StylePreviewRenderer {
    /// Returns a preview summary label (or RGBA texture hook in the host app).
    fn preview_label(&self, style_name: &str, sample_text: &str) -> String;
}

/// One detected audio track displayed inside [`ActiveDialog::ChooseAudioTrack`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChooseAudioTrackItem {
    pub stream_index: i32,
    pub codec: String,
    pub language: String,
    pub title: String,
    pub fallback_label: String,
}

impl ChooseAudioTrackItem {
    /// Formats a row using Aegisub's `Track 01: codec - [lang]` pattern (with optional `- title`),
    /// falling back to `fallback_label` when codec and language metadata are absent.
    #[must_use]
    pub fn format_label(&self, index: usize) -> String {
        self.format_label_impl(index, None)
    }

    /// Formats a localized track row using `catalog` when present.
    #[must_use]
    pub fn format_label_localized(&self, index: usize, catalog: &Catalog) -> String {
        self.format_label_impl(index, Some(catalog))
    }

    fn format_label_impl(&self, index: usize, catalog: Option<&Catalog>) -> String {
        use std::fmt::Write as _;
        if self.codec.is_empty() && self.language.is_empty() && !self.fallback_label.is_empty() {
            return self.fallback_label.clone();
        }
        let unknown_codec = catalog
            .and_then(|c| c.get("dlg-audio-track-unknown-codec"))
            .unwrap_or("audio");
        let unknown_lang = catalog
            .and_then(|c| c.get("dlg-audio-track-unknown-lang"))
            .unwrap_or("und");
        let codec = if self.codec.is_empty() {
            unknown_codec
        } else {
            self.codec.as_str()
        };
        let lang = if self.language.is_empty() {
            unknown_lang
        } else {
            self.language.as_str()
        };
        let num_s = format!("{:02}", index + 1);
        let mut out = String::with_capacity(40);
        if let Some(cat) = catalog {
            if self.title.is_empty() {
                if cat.format_into(
                    "dlg-audio-track-item",
                    &[("num", num_s.as_str()), ("codec", codec), ("lang", lang)],
                    &mut out,
                ) {
                    return out;
                }
            } else if cat.format_into(
                "dlg-audio-track-item-titled",
                &[
                    ("num", num_s.as_str()),
                    ("codec", codec),
                    ("lang", lang),
                    ("title", self.title.as_str()),
                ],
                &mut out,
            ) {
                return out;
            }
        }
        let _ = write!(out, "Track {num_s}: {codec} - [{lang}]");
        if !self.title.is_empty() {
            let _ = write!(out, " - {}", self.title);
        }
        out
    }
}

/// Optional extra audio stream badges associated with [`ChooseAudioTrackItem`] rows
/// without breaking external struct literals constructing `ChooseAudioTrackItem`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ChooseAudioTrackMeta {
    pub channels: u32,
    pub sample_rate: u32,
    pub is_default: bool,
}

/// Host-populated state backing [`ActiveDialog::ChooseAudioTrack`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChooseAudioTrackState {
    pub tracks: Vec<ChooseAudioTrackItem>,
    pub selected_idx: usize,
}

impl ChooseAudioTrackState {
    /// Returns the currently highlighted track's FFmpeg/BestSource stream index, if any.
    #[must_use]
    pub fn selected_stream_index(&self) -> Option<i32> {
        self.tracks
            .get(self.selected_idx)
            .or_else(|| self.tracks.first())
            .map(|t| t.stream_index)
    }
}

/// Parses a custom aspect ratio string such as `"2.39"`, `"16:9"`, or `"16/9"` into `width / height`.
#[must_use]
pub fn parse_custom_aspect_ratio(raw: &str) -> Option<f64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let ratio =
        if let Some((w_str, h_str)) = trimmed.split_once(':').or_else(|| trimmed.split_once('/')) {
            let w = w_str.trim().parse::<f64>().ok()?;
            let h = h_str.trim().parse::<f64>().ok()?;
            if !w.is_finite() || !h.is_finite() || w <= 0.0 || h <= 0.0 {
                return None;
            }
            w / h
        } else {
            trimmed.parse::<f64>().ok()?
        };
    (ratio.is_finite() && (0.1..=20.0).contains(&ratio)).then_some(ratio)
}

/// Which dialog (if any) is currently open.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ActiveDialog {
    ShiftTimes,
    TimingPostProcessor,
    KanjiTimer,
    TransformFramerate,
    Find,
    FindReplace,
    SelectLines,
    Resample,
    StylingAssistant,
    TranslationAssistant,
    StyleManager,
    StyleEditor,
    Properties,
    FontsCheck,
    JumpTo,
    Preferences,
    Hotkeys,
    MkvImport,
    CrashRecovery,
    MismatchPrompt,
    About,
    LogWindow,
    HlouisSelectByStyle,
    HlouisCleanWhitespace,
    KaraokeTemplater,
    TemplateDoctor,
    Attachments,
    AttachmentConflicts,
    ChooseEncoding,
    PasteOver,
    SortLines,
    VideoDetails,
    DummyVideo,
    FrameCheck,
    Export,
    AudioEqualizer,
    OpenAutosave,
    UpdateChecker,
    Help(HelpTopic),
    UnsavedChangesPrompt,
    AutomationManager,
    AutomationLuaDialog,
    FadeWorks,
    BlurGlow,
    MotionTracker,
    ClipShape,
    SvgImport,
    ChooseAudioTrack,
    CustomAspectRatio,
    LossyEncodingPrompt,
}

impl ActiveDialog {
    /// Returns the localized window title for this dialog (never generic `"Dialog"`).
    #[must_use]
    #[allow(clippy::too_many_lines)]
    pub fn title(self, catalog: &Catalog) -> String {
        let (key, fallback) = match self {
            Self::ShiftTimes => ("dlg-shift-title", "Shift Times"),
            Self::TimingPostProcessor => ("dlg-tpp-title", "Timing Post-Processor"),
            Self::KanjiTimer => ("dlg-kanji-timer-title", "Kanji Timer"),
            Self::TransformFramerate => ("dlg-tfps-title", "Transform Framerate"),
            Self::Find => ("dlg-find-only-title", "Find"),
            Self::FindReplace => ("dlg-find-title", "Replace"),
            Self::SelectLines => ("dlg-select-title", "Select"),
            Self::Resample => ("dlg-resample-title", "Resample Resolution"),
            Self::StylingAssistant => ("dlg-styling-assistant-title", "Styling assistant"),
            Self::TranslationAssistant => {
                ("dlg-translation-assistant-title", "Translation assistant")
            }
            Self::StyleManager => ("dlg-styles-title", "Styles Manager"),
            Self::StyleEditor => ("dlg-style-editor-title", "Style Editor"),
            Self::Properties => ("dlg-props-title", "Script Properties"),
            Self::FontsCheck => ("dlg-fonts-title", "Fonts Collector"),
            Self::JumpTo => ("dlg-jump-title", "Jump To"),
            Self::Preferences => ("prefs-title", "Preferences"),
            Self::Hotkeys => ("dlg-hotkeys-title", "Hotkeys Editor"),
            Self::MkvImport => ("dlg-mkv-picker-title", "Open Subtitles from Video (MKV)"),
            Self::CrashRecovery => ("prompt-recovery-title", "Crash Recovery"),
            Self::MismatchPrompt => ("dlg-mismatch-title", "Resolution / YCbCr Mismatch"),
            Self::About => ("dlg-about-title", "About HLouis Sub Edit"),
            Self::LogWindow => ("dlg-log-title", "Event Log"),
            Self::HlouisSelectByStyle => ("dlg-hlouis-select-title", "Select Lines by Style"),
            Self::HlouisCleanWhitespace => ("dlg-hlouis-clean-title", "Clean Text & Punctuation"),
            Self::KaraokeTemplater => ("dlg-kara-title", "Apply Karaoke Template"),
            Self::TemplateDoctor => ("dlg-doctor-title", "Automation · Template Doctor"),
            Self::Attachments => ("dlg-attach-title", "Attachment List"),
            Self::AttachmentConflicts => (
                "dlg-attach-conflict-title",
                "Attachment Names Already Exist",
            ),
            Self::ChooseEncoding => ("dlg-encoding-title", "Choose Encoding"),
            Self::PasteOver => ("dlg-paste-over-title", "Paste Lines Over"),
            Self::SortLines => ("dlg-sort-title", "Sort Lines"),
            Self::VideoDetails => ("dlg-video-details-title", "Video Details"),
            Self::DummyVideo => ("dlg-dummy-video-title", "Dummy video options"),
            Self::FrameCheck => ("dlg-frame-check-title", "Frame Accuracy Check"),
            Self::Export => ("dlg-export-title", "Export"),
            Self::AudioEqualizer => ("dlg-eq-title", "Audio Equalizer"),
            Self::OpenAutosave => ("dlg-autosave-title", "Open autosave file"),
            Self::UpdateChecker => ("update-title", "Check for Updates"),
            Self::Help(HelpTopic::Overview) => ("dlg-help-overview-title", "Help · Overview"),
            Self::Help(HelpTopic::Properties) => {
                ("dlg-help-properties-title", "Help · Script Properties")
            }
            Self::Help(HelpTopic::Attachments) => {
                ("dlg-help-attachments-title", "Help · Attachment List")
            }
            Self::Help(HelpTopic::FontsCollector) => {
                ("dlg-help-fonts-title", "Help · Fonts Collector")
            }
            Self::Help(HelpTopic::Export) => ("dlg-help-export-title", "Help · Export"),
            Self::Help(HelpTopic::StylesManager) => {
                ("dlg-help-styles-title", "Help · Styles Manager")
            }
            Self::Help(HelpTopic::StyleEditor) => {
                ("dlg-help-style-editor-title", "Help · Style Editor")
            }
            Self::Help(HelpTopic::Hotkeys) => ("dlg-help-hotkeys-title", "Help · Hotkeys Editor"),
            Self::Help(HelpTopic::StylingAssistant) => {
                ("dlg-help-styling-title", "Help · Styling Assistant")
            }
            Self::Help(HelpTopic::TranslationAssistant) => {
                ("dlg-help-translation-title", "Help · Translation Assistant")
            }
            Self::Help(HelpTopic::ResampleResolution) => {
                ("dlg-help-resample-title", "Help · Resample Resolution")
            }
            Self::Help(HelpTopic::ShiftTimes) => ("dlg-help-shift-title", "Help · Shift Times"),
            Self::Help(HelpTopic::Tpp) => ("dlg-help-tpp-title", "Help · Timing Post-Processor"),
            Self::Help(HelpTopic::KanjiTimer) => ("dlg-help-kanji-title", "Help · Kanji Timer"),
            Self::Help(HelpTopic::SelectLines) => ("dlg-help-select-title", "Help · Select"),
            Self::Help(HelpTopic::KaraokeTemplater) => {
                ("dlg-help-kara-title", "Help · Karaoke Templater")
            }
            Self::Help(HelpTopic::Automation) => ("dlg-help-automation-title", "Help · Automation"),
            Self::Help(HelpTopic::AudioEqualizer) => {
                ("dlg-help-audio-eq-title", "Help · Audio Equalizer")
            }
            Self::Help(HelpTopic::PrefsGeneral) => (
                "dlg-help-prefs-general-title",
                "Help · Preferences (General)",
            ),
            Self::Help(HelpTopic::PrefsAudio) => {
                ("dlg-help-prefs-audio-title", "Help · Preferences (Audio)")
            }
            Self::Help(HelpTopic::PrefsVideo) => {
                ("dlg-help-prefs-video-title", "Help · Preferences (Video)")
            }
            Self::Help(HelpTopic::PrefsInterface) => (
                "dlg-help-prefs-interface-title",
                "Help · Preferences (Interface)",
            ),
            Self::Help(HelpTopic::PrefsSpelling) => (
                "dlg-help-prefs-spelling-title",
                "Help · Preferences (Spelling)",
            ),
            Self::Help(HelpTopic::PrefsAdvanced) => (
                "dlg-help-prefs-advanced-title",
                "Help · Preferences (Advanced)",
            ),
            Self::UnsavedChangesPrompt => ("dlg-unsaved-title", "Unsaved Changes"),
            Self::AutomationManager => ("dlg-auto-mgr-title", "Automation Manager"),
            Self::AutomationLuaDialog => ("dlg-auto-lua-title", "Automation Macro"),
            Self::FadeWorks => ("dlg-auto-fadeworks-title", "Automation · FadeWorks"),
            Self::BlurGlow => ("dlg-auto-blur-title", "Automation · Blur & Glow"),
            Self::MotionTracker => (
                "dlg-auto-tracker-title",
                "Automation · Sign & Motion Tracker",
            ),
            Self::ClipShape => ("dlg-auto-clip-title", "Automation · Clip <-> Shape"),
            Self::SvgImport => ("dlg-auto-svg-title", "Automation · SVG -> ASS Drawing"),
            Self::ChooseAudioTrack => ("dlg-choose-audio-title", "Choose audio track"),
            Self::CustomAspectRatio => ("dlg-custom-ar-title", "Custom Aspect Ratio"),
            Self::LossyEncodingPrompt => (
                "dlg-lossy-encoding-title",
                "Encoding Cannot Save All Characters",
            ),
        };
        catalog.get(key).unwrap_or(fallback).to_owned()
    }

    /// Whether this modal window displays a user-draggable resize handle.
    #[must_use]
    pub const fn is_resizable(self) -> bool {
        match self {
            Self::StyleManager
            | Self::StyleEditor
            | Self::Preferences
            | Self::Hotkeys
            | Self::MkvImport
            | Self::Attachments
            | Self::FontsCheck
            | Self::Export
            | Self::OpenAutosave
            | Self::LogWindow
            | Self::TemplateDoctor
            | Self::Properties
            | Self::StylingAssistant
            | Self::TranslationAssistant
            | Self::VideoDetails
            | Self::AudioEqualizer
            | Self::FrameCheck
            | Self::UpdateChecker
            | Self::AutomationManager
            | Self::AutomationLuaDialog
            | Self::MotionTracker
            | Self::SvgImport
            | Self::Help(_) => true,
            Self::UnsavedChangesPrompt
            | Self::MismatchPrompt
            | Self::CrashRecovery
            | Self::About
            | Self::JumpTo
            | Self::SortLines
            | Self::DummyVideo
            | Self::ChooseEncoding
            | Self::PasteOver
            | Self::Find
            | Self::FindReplace
            | Self::Resample
            | Self::KaraokeTemplater
            | Self::FadeWorks
            | Self::BlurGlow
            | Self::ClipShape
            | Self::HlouisCleanWhitespace
            | Self::HlouisSelectByStyle
            | Self::ShiftTimes
            | Self::TimingPostProcessor
            | Self::KanjiTimer
            | Self::TransformFramerate
            | Self::SelectLines
            | Self::ChooseAudioTrack
            | Self::CustomAspectRatio
            | Self::LossyEncodingPrompt
            | Self::AttachmentConflicts => false,
        }
    }

    /// Suggested default logical window size for this dialog.
    #[must_use]
    pub const fn default_size(self) -> Vec2 {
        match self {
            Self::StyleManager => Vec2::new(848.0, 477.0),
            Self::Hotkeys => Vec2::new(780.0, 540.0),
            Self::Preferences => Vec2::new(880.0, 495.0),
            Self::MkvImport => Vec2::new(768.0, 432.0),
            Self::StyleEditor => Vec2::new(700.0, 445.0),
            Self::AudioEqualizer => Vec2::new(720.0, 440.0),
            Self::OpenAutosave => Vec2::new(680.0, 380.0),
            Self::Properties => Vec2::new(500.0, 700.0),
            Self::SelectLines => Vec2::new(360.0, 495.0),
            Self::FrameCheck => Vec2::new(560.0, 380.0),
            Self::UpdateChecker => Vec2::new(480.0, 340.0),
            Self::TransformFramerate => Vec2::new(400.0, 265.0),
            Self::Help(_) => Vec2::new(520.0, 380.0),
            Self::TimingPostProcessor => Vec2::new(668.0, 390.0),
            Self::KanjiTimer => Vec2::new(660.0, 500.0),
            Self::UnsavedChangesPrompt => Vec2::new(420.0, 160.0),
            Self::Export => Vec2::new(400.0, 390.0),
            Self::DummyVideo => Vec2::new(430.0, 275.0),
            Self::Find => Vec2::new(476.0, 205.0),
            Self::FindReplace => Vec2::new(476.0, 235.0),
            Self::Resample => Vec2::new(520.0, 405.0),
            Self::StylingAssistant => Vec2::new(470.0, 385.0),
            Self::TranslationAssistant => Vec2::new(500.0, 440.0),
            Self::FontsCheck => Vec2::new(560.0, 475.0),
            Self::ChooseEncoding => Vec2::new(420.0, 440.0),
            Self::JumpTo => Vec2::new(340.0, 170.0),
            Self::ChooseAudioTrack => Vec2::new(440.0, 224.0),
            Self::CustomAspectRatio => Vec2::new(340.0, 145.0),
            Self::LossyEncodingPrompt => Vec2::new(470.0, 268.0),
            Self::AttachmentConflicts => Vec2::new(490.0, 255.0),
            Self::MismatchPrompt => Vec2::new(640.0, 240.0),
            Self::VideoDetails => Vec2::new(520.0, 500.0),
            Self::ShiftTimes
            | Self::TemplateDoctor
            | Self::LogWindow
            | Self::KaraokeTemplater
            | Self::Attachments => Vec2::new(640.0, 360.0),
            Self::AutomationManager => Vec2::new(640.0, 445.0),
            Self::AutomationLuaDialog => Vec2::new(460.0, 290.0),
            Self::FadeWorks => Vec2::new(470.0, 290.0),
            Self::BlurGlow => Vec2::new(470.0, 320.0),
            Self::MotionTracker => Vec2::new(620.0, 520.0),
            Self::ClipShape => Vec2::new(450.0, 225.0),
            Self::SvgImport => Vec2::new(510.0, 390.0),
            Self::HlouisCleanWhitespace => Vec2::new(540.0, 240.0),
            _ => Vec2::new(480.0, 270.0),
        }
    }
}

/// Active preferences tab (used by the built-in fallback view).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PrefsPage {
    #[default]
    General,
    Appearance,
    Interface,
    Audio,
    Video,
    Timing,
    Paths,
    Advanced,
}

/// Outcome emitted when the user confirms a dialog button.
#[derive(Debug, Clone, PartialEq)]
pub enum DialogAction {
    Close,
    ApplyShiftTimes,
    ApplyTpp,
    ApplyKanjiTimer,
    ApplyTransformFramerate,
    FindNext,
    ReplaceOne,
    ReplaceAll,
    ApplySelectLines,
    ApplySelectLinesKeepOpen,
    ApplyResample,
    RunFrameCheck,
    CheckUpdatesNow,
    StyleManager(StyleManagerAction),
    ApplyStyleEditor,
    ApplyProperties,
    RunFontsCheck,
    ApplyJumpTo,
    SavePreferences,
    ImportMkvTracks {
        tracks: Vec<u64>,
        mode: MultiTrackMode,
    },
    RecoverCrashFiles,
    DiscardCrashFiles,
    ResolveMismatchResample,
    ResolveMismatchHeaderOnly,
    ResolveMismatchIgnore,
    ApplyHlouisSelectByStyle {
        styles: Vec<String>,
        include_comments: bool,
    },
    ApplyHlouisClean(CleanOptions),
    RunKaraokeTemplater,
    TemplateDoctorFixOne(usize),
    TemplateDoctorFixAllSafe,
    AudioEqChanged,
    OpenHelp(HelpTopic),
    StylingSetStyle(String),
    StylingNextLine,
    StylingPrevLine,
    StylingPlayAudio,
    StylingPlayVideo,
    TranslationCommitNext(String),
    TranslationNextLine,
    TranslationPrevLine,
    TranslationDeleteCurrentLine,
    TranslationPlayAudio,
    TranslationPlayVideo,
    UnsavedSave,
    UnsavedDontSave,
    UnsavedCancel,
    AutomationAddScript,
    AutomationRemoveScript(String),
    AutomationReloadScript(String),
    AutomationReloadAll,
    AutomationOpenAutoloadFolder,
    AutomationLuaSubmit(Option<String>),
    AutomationLuaCancel,
    ApplyFadeWorks,
    SampleVideoBlur,
    ApplyBlurGlow,
    RunSignTracker,
    CancelSignTracker,
    TrackerRegionFromSelection,
    TrackerInspectFrame(usize),
    CorrectFrameQuad,
    ApplySignTrackToSubtitles,
    CopyAeKeyframeData,
    PasteMotionFromClipboard,
    ApplyMotionData,
    ApplyClipShape,
    ApplySvgImport,
    BrowseSvgFile,
    ConfirmAudioTrack(i32),
    CancelAudioTrack,
    ApplyCustomAspectRatio(f64),
    LossySaveAsUtf8,
    LossyCancel,
}

/// Full editable fields for the Style Editor dialog (mirrors Aegisub `src/dialog_style_editor.cpp`).
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)]
pub struct StyleEditorDraft {
    pub name: String,
    pub font_name: String,
    pub font_size: f32,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strikeout: bool,
    pub primary_color: [u8; 4],
    pub secondary_color: [u8; 4],
    pub outline_color: [u8; 4],
    pub shadow_color: [u8; 4],
    pub margin_l: i32,
    pub margin_r: i32,
    pub margin_v: i32,
    pub alignment: u8,
    pub outline: f32,
    pub shadow: f32,
    pub opaque_box: bool,
    pub scale_x: f32,
    pub scale_y: f32,
    pub rotation: f32,
    pub spacing: f32,
    pub encoding: u8,
    pub sample_text: String,
}

impl Default for StyleEditorDraft {
    fn default() -> Self {
        Self {
            name: "Default".to_owned(),
            font_name: "Arial".to_owned(),
            font_size: 68.0,
            bold: false,
            italic: false,
            underline: false,
            strikeout: false,
            primary_color: [255, 255, 255, 0],
            secondary_color: [255, 0, 0, 0],
            outline_color: [0, 0, 0, 0],
            shadow_color: [0, 0, 0, 0],
            margin_l: 96,
            margin_r: 96,
            margin_v: 55,
            alignment: 2,
            outline: 3.5,
            shadow: 1.5,
            opaque_box: false,
            scale_x: 100.0,
            scale_y: 100.0,
            rotation: 0.0,
            spacing: 0.0,
            encoding: 1,
            sample_text: "HLouisSub\\N0123 日本語".to_owned(),
        }
    }
}

#[derive(Clone, Default)]
struct AboutLogoTex(Option<egui::TextureHandle>);

impl std::fmt::Debug for AboutLogoTex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("AboutLogoTex")
            .field(&self.0.is_some())
            .finish()
    }
}

/// Host-owned state backing all dialogs.
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)]
pub struct DialogHostState {
    pub open: Option<ActiveDialog>,
    /// Independent stacked contextual Help overlay rendered above [`Self::open`] without
    /// replacing or closing the underlying modal dialog.
    pub open_help: Option<HelpTopic>,
    about_logo_tex: AboutLogoTex,
    pub models: DialogsState,
    pub properties_extra: PropertiesExtraState,
    pub prefs_page: PrefsPage,
    pub tpp_show_advanced: bool,
    pub video_loaded: bool,
    pub keyframes_loaded: bool,
    pub tpp_selected_only: bool,
    pub tpp_none_selected: bool,
    pub tpp_styles_none: bool,
    pub shift_time_text: String,
    pub shift_time_synced_cs: u32,
    pub shift_history_sel: Option<usize>,
    pub kanji_timer: KanjiTimerState,
    // Style Manager catalog & script lists
    pub style_catalogs: Vec<String>,
    pub storage_styles: Vec<String>,
    pub script_styles: Vec<String>,
    pub selected_storage_style: Option<usize>,
    pub selected_script_style: Option<usize>,
    // Full Style Editor state
    pub style_editor: StyleEditorDraft,
    // MKV import fallback state
    pub mkv_picker: TrackPickerModel,
    pub mkv_mode: MultiTrackMode,
    pub recovery_files: Vec<String>,
    /// Rows which can be opened as unsaved copies but cannot be discarded.
    pub recovery_protected_count: usize,
    pub recovery_selected_idx: usize,
    pub recovery_status: Option<String>,
    pub mismatch_script_res: String,
    pub mismatch_video_res: String,
    pub mismatch_script_ycbcr: String,
    pub mismatch_video_ycbcr: String,
    pub log_lines: Vec<String>,
    pub hlouis_styles: Vec<StyleCountEntry>,
    pub hlouis_selected_styles: Vec<String>,
    pub hlouis_include_comments: bool,
    pub hlouis_clean_opts: CleanOptions,
    pub hlouis_clean_preview: Option<CleanPreview>,
    // Karaoke Templater state
    pub kara_template_count: usize,
    pub kara_code_count: usize,
    pub kara_keep_templates: bool,
    pub kara_run_doctor_first: bool,
    pub kara_last_log: String,
    pub template_diags: Vec<Diagnostic>,
    // Audio Equalizer UI state & reusable scratch buffers
    pub audio_eq_ui: AudioEqUiState,
    pub find_skip_comments: bool,
    pub find_status_msg: Option<String>,
    pub resample_extra: ResampleExtraState,
    pub styling_assistant: StylingAssistantState,
    pub translation_assistant: TranslationAssistantState,
    pub transform_fps: TransformFramerateDialogState,
    pub frame_check: FrameCheckDialogState,
    pub update_checker: UpdateCheckerUiState,
    pub automation_mgr: AutomationManagerUiState,
    pub lua_dialog: LuaDialogUiState,
    pub fadeworks: FadeWorksConfig,
    pub fadeworks_fps: f64,
    pub blur_glow: BlurGlowConfig,
    pub blur_sampled_sigma: Option<f32>,
    pub motion_tracker: MotionTrackerUiState,
    pub clip_shape: ClipShapeConfig,
    pub svg_import: SvgImportUiState,
    // Jump To live Frame <-> h:mm:ss.cc state
    pub jump_to_fps: f64,
    jump_to_frame_text: String,
    jump_to_time_text: String,
    jump_to_synced_frame: u32,
    jump_to_synced_ms: i64,
    pub choose_audio_track: ChooseAudioTrackState,
    pub choose_audio_track_meta: Vec<ChooseAudioTrackMeta>,
    pub lossy_encoding_prompt: LossyEncodingPromptState,
    pub custom_ar_input: String,
    pub custom_ar_error: Option<String>,
    help_overlay_rendered_pass: Option<u64>,
    help_overlay_last_pass: u64,
    help_overlay_topic: Option<HelpTopic>,
    help_prev_focus: Option<egui::Id>,
    last_skip_ws_setting: Option<bool>,
    jump_to_was_open: bool,
    resample_snapshot: Option<(ResampleExtraState, dialogs_model::ResampleDialog)>,
    modal_reveal_settled: Option<ActiveDialog>,
    pub(crate) resample_ycbcr_caches: [assistants::CachedComboLabel; 2],
}

impl Default for DialogHostState {
    fn default() -> Self {
        Self::new()
    }
}

impl DialogHostState {
    #[must_use]
    pub fn new() -> Self {
        Self {
            open: None,
            open_help: None,
            about_logo_tex: AboutLogoTex(None),
            models: Self::initial_dialog_models(),
            properties_extra: PropertiesExtraState::default(),
            prefs_page: PrefsPage::General,
            tpp_show_advanced: false,
            video_loaded: false,
            keyframes_loaded: false,
            tpp_selected_only: false,
            tpp_none_selected: true,
            tpp_styles_none: false,
            shift_time_text: "0:00:00.00".to_owned(),
            shift_time_synced_cs: 0,
            shift_history_sel: None,
            kanji_timer: KanjiTimerState::default(),
            style_catalogs: vec![
                "Default".to_owned(),
                "Anime OP/ED".to_owned(),
                "Signs & Typesetting".to_owned(),
            ],
            storage_styles: vec![
                "Default".to_owned(),
                "Main Dialogue".to_owned(),
                "OP Romaji".to_owned(),
                "OP Translation".to_owned(),
                "Sign Clean".to_owned(),
            ],
            script_styles: vec![
                "Default".to_owned(),
                "Sign".to_owned(),
                "Romaji".to_owned(),
                "Translation".to_owned(),
            ],
            selected_storage_style: Some(0),
            selected_script_style: Some(0),
            style_editor: StyleEditorDraft::default(),
            mkv_picker: TrackPickerModel::default(),
            mkv_mode: MultiTrackMode::MergeSeparateStyles,
            recovery_files: Vec::new(),
            recovery_protected_count: 0,
            recovery_selected_idx: 0,
            recovery_status: None,
            mismatch_script_res: "1280x720".to_owned(),
            mismatch_video_res: "1920x1080".to_owned(),
            mismatch_script_ycbcr: "TV.601".to_owned(),
            mismatch_video_ycbcr: "TV.709".to_owned(),
            log_lines: Vec::new(),
            hlouis_styles: Vec::new(),
            hlouis_selected_styles: Vec::new(),
            hlouis_include_comments: true,
            hlouis_clean_opts: CleanOptions::all_checked(),
            hlouis_clean_preview: None,
            kara_template_count: 0,
            kara_code_count: 0,
            kara_keep_templates: true,
            kara_run_doctor_first: false,
            kara_last_log: String::new(),
            template_diags: Vec::new(),
            audio_eq_ui: AudioEqUiState::default(),
            find_skip_comments: false,
            find_status_msg: None,
            resample_extra: ResampleExtraState::default(),
            styling_assistant: StylingAssistantState::default(),
            translation_assistant: TranslationAssistantState::default(),
            transform_fps: TransformFramerateDialogState::default(),
            frame_check: FrameCheckDialogState::default(),
            update_checker: UpdateCheckerUiState::default(),
            automation_mgr: AutomationManagerUiState::default(),
            lua_dialog: LuaDialogUiState::default(),
            fadeworks: FadeWorksConfig::default(),
            fadeworks_fps: 24_000.0 / 1_001.0,
            blur_glow: BlurGlowConfig::default(),
            blur_sampled_sigma: None,
            motion_tracker: MotionTrackerUiState::default(),
            clip_shape: ClipShapeConfig::default(),
            svg_import: SvgImportUiState::default(),
            jump_to_fps: 24_000.0 / 1_001.0,
            jump_to_frame_text: "0".to_owned(),
            jump_to_time_text: "0:00:00.00".to_owned(),
            jump_to_synced_frame: 0,
            jump_to_synced_ms: 0,
            choose_audio_track: ChooseAudioTrackState::default(),
            choose_audio_track_meta: Vec::new(),
            lossy_encoding_prompt: LossyEncodingPromptState::default(),
            custom_ar_input: "16:9".to_owned(),
            custom_ar_error: None,
            help_overlay_rendered_pass: None,
            help_overlay_last_pass: 0,
            help_overlay_topic: None,
            help_prev_focus: None,
            last_skip_ws_setting: None,
            jump_to_was_open: false,
            resample_snapshot: None,
            modal_reveal_settled: None,
            resample_ycbcr_caches: Default::default(),
        }
    }

    fn initial_dialog_models() -> DialogsState {
        let mut models = DialogsState::default();
        models.style_manager.selected_storage_style = Some("Default".to_owned());
        models.style_manager.selected_script_style = Some("Default".to_owned());
        models
    }

    /// Synchronizes `JumpTo` frame-rate and resets the text edit buffers to the current
    /// target frame/time so stale or invalid input never survives across dialog opens.
    pub fn sync_jump_to_open(&mut self, fps: Option<f64>) {
        if let Some(vfps) = fps
            && vfps.is_finite()
            && vfps > 0.0
        {
            self.jump_to_fps = vfps;
        }
        self.reset_jump_to_buffers();
    }

    /// Resets `JumpTo` input buffers back to `models.jump_to` values.
    pub fn reset_jump_to_buffers(&mut self) {
        self.reset_jump_to_buffers_for(None);
    }

    fn reset_jump_to_buffers_for(&mut self, tc: Option<&Timecodes>) {
        let d = &self.models.jump_to;
        self.jump_to_frame_text = d.frame.to_string();
        let sync_ms = if d.mode == JumpToMode::Time || d.time_ms > 0 {
            d.time_ms
        } else {
            jump_to_ms(d.frame, tc, self.jump_to_fps)
        };
        self.jump_to_time_text = format_ass_time_ms(sync_ms);
        self.jump_to_synced_frame = d.frame;
        self.jump_to_synced_ms = d.time_ms;
    }

    /// Ensures `ShiftTimes` falls back from disabled `Frames` mode to `Time` when no video is loaded.
    pub fn sync_shift_times_video_state(&mut self) {
        if !self.video_loaded && self.models.shift_times.mode == ShiftModeKind::Frames {
            self.models.shift_times.mode = ShiftModeKind::Time;
        }
    }

    /// Captures the current `Resample` values so cancelling restores the pre-edit snapshot.
    pub fn snapshot_resample_on_open(&mut self) {
        self.resample_snapshot = Some((self.resample_extra.clone(), self.models.resample.clone()));
    }

    /// Restores the last `Resample` snapshot if present (used on Cancel / Esc).
    pub fn restore_resample_snapshot(&mut self) {
        if let Some((extra, model)) = self.resample_snapshot.take() {
            self.resample_extra = extra;
            self.models.resample = model;
        }
    }

    /// Resets modal open-reveal state so the next dialog open plays the reveal spring.
    #[inline]
    pub fn reset_modal_reveal(&mut self) {
        self.modal_reveal_settled = None;
    }

    /// Cleans up transient dialog state, reveal state, and focus-on-open tracking when closing
    /// the currently open dialog. Exhaustive over every [`ActiveDialog`] variant.
    pub fn cleanup_on_close(&mut self, ctx: Option<&egui::Context>, timecodes: Option<&Timecodes>) {
        self.modal_reveal_settled = None;
        if let Some(ctx) = ctx {
            ctx.data_mut(|d| {
                d.remove::<(ActiveDialog, u64)>(dialog_last_open_id());
            });
        }
        match self.open {
            Some(ActiveDialog::TimingPostProcessor) => reset_tpp_ui_cache(),
            Some(ActiveDialog::Resample) => self.restore_resample_snapshot(),
            Some(ActiveDialog::JumpTo) => {
                self.reset_jump_to_buffers_for(timecodes);
                self.jump_to_was_open = false;
            }
            Some(ActiveDialog::AudioEqualizer) => {
                self.audio_eq_ui
                    .reset_transient_state(&self.models.audio_eq.profiles);
            }
            Some(ActiveDialog::LossyEncodingPrompt) => {
                self.lossy_encoding_prompt.clear();
            }
            Some(
                ActiveDialog::ShiftTimes
                | ActiveDialog::KanjiTimer
                | ActiveDialog::TransformFramerate
                | ActiveDialog::Find
                | ActiveDialog::FindReplace
                | ActiveDialog::SelectLines
                | ActiveDialog::StylingAssistant
                | ActiveDialog::TranslationAssistant
                | ActiveDialog::StyleManager
                | ActiveDialog::StyleEditor
                | ActiveDialog::Properties
                | ActiveDialog::FontsCheck
                | ActiveDialog::Preferences
                | ActiveDialog::Hotkeys
                | ActiveDialog::MkvImport
                | ActiveDialog::CrashRecovery
                | ActiveDialog::MismatchPrompt
                | ActiveDialog::About
                | ActiveDialog::LogWindow
                | ActiveDialog::HlouisSelectByStyle
                | ActiveDialog::HlouisCleanWhitespace
                | ActiveDialog::KaraokeTemplater
                | ActiveDialog::TemplateDoctor
                | ActiveDialog::AttachmentConflicts
                | ActiveDialog::Attachments
                | ActiveDialog::ChooseEncoding
                | ActiveDialog::PasteOver
                | ActiveDialog::SortLines
                | ActiveDialog::VideoDetails
                | ActiveDialog::DummyVideo
                | ActiveDialog::FrameCheck
                | ActiveDialog::Export
                | ActiveDialog::OpenAutosave
                | ActiveDialog::UpdateChecker
                | ActiveDialog::Help(_)
                | ActiveDialog::UnsavedChangesPrompt
                | ActiveDialog::AutomationManager
                | ActiveDialog::AutomationLuaDialog
                | ActiveDialog::FadeWorks
                | ActiveDialog::BlurGlow
                | ActiveDialog::MotionTracker
                | ActiveDialog::ClipShape
                | ActiveDialog::SvgImport
                | ActiveDialog::ChooseAudioTrack
                | ActiveDialog::CustomAspectRatio,
            )
            | None => {}
        }
    }

    /// Resets `AudioEqualizer` transient UI state after syncing from `settings`.
    pub fn reset_audio_eq_on_open(&mut self, settings: &AppSettings) {
        self.models.sync_from_settings(settings);
        self.audio_eq_ui
            .reset_transient_state(&self.models.audio_eq.profiles);
    }
}

fn color_swatch_row(
    ui: &mut Ui,
    label: &str,
    rgba_arr: &mut [u8; 4],
    border: Color32,
    catalog: &Catalog,
) {
    ui.horizontal(|ui| {
        let lbl = ui.label(label);
        let mut rgb = [rgba_arr[0], rgba_arr[1], rgba_arr[2]];
        if exact_color_edit_button_srgb_localized(ui, label.trim(), &mut rgb, catalog)
            .labelled_by(lbl.id)
            .changed()
        {
            rgba_arr[0] = rgb[0];
            rgba_arr[1] = rgb[1];
            rgba_arr[2] = rgb[2];
        }
        let (r, _) = ui.allocate_exact_size(Vec2::new(10.0, 14.0), egui::Sense::hover());
        ui.painter()
            .rect_stroke(r, 1.0, Stroke::new(0.5, border), egui::StrokeKind::Inside);
        let alpha_resp = ui.add(
            egui::DragValue::new(&mut rgba_arr[3])
                .prefix("α:")
                .range(0..=255),
        );
        let trimmed = label.trim().trim_end_matches(':');
        alpha_resp.widget_info(|| {
            let mut info = WidgetInfo::drag_value(ui.is_enabled(), f64::from(rgba_arr[3]));
            info.label = Some(format!("{trimmed} Alpha"));
            info
        });
    });
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct StaticTppKey {
    epoch: u64,
    locale: Locale,
    body_size_bits: u32,
    btn_size_bits: u32,
    small_size_bits: u32,
}

struct StaticTppData {
    group_lead: Arc<Galley>,
    group_adjacent: Arc<Galley>,
    group_keyframes: Arc<Galley>,
    group_options: Arc<Galley>,
    group_styles: Arc<Galley>,
    keyframes_missing_hint: Arc<Galley>,
    adj_max_gap_lbl: Arc<Galley>,
    adj_bias_prefix: Arc<Galley>,
    adj_bias_start: Arc<Galley>,
    adj_bias_end: Arc<Galley>,
    lead_in_a11y: &'static str,
    lead_out_a11y: &'static str,
    adj_thr_lbl: &'static str,
    adj_bias_lbl: &'static str,
    kf_start_before_lbl: Arc<Galley>,
    kf_start_after_lbl: Arc<Galley>,
    kf_end_before_lbl: Arc<Galley>,
    kf_end_after_lbl: Arc<Galley>,
    kf_start_prev_a11y: &'static str,
    kf_start_next_a11y: &'static str,
    kf_end_prev_a11y: &'static str,
    kf_end_next_a11y: &'static str,
    chk_lead_in: Arc<Galley>,
    chk_lead_out: Arc<Galley>,
    chk_enable: Arc<Galley>,
    chk_skip_comments: Arc<Galley>,
    chk_selected_only: Arc<Galley>,
    chk_prevent_overlap: Arc<Galley>,
    btn_styles_all: Arc<Galley>,
    btn_styles_none: Arc<Galley>,
    btn_help: Arc<Galley>,
    btn_ok: Arc<Galley>,
    btn_cancel: Arc<Galley>,
}

#[derive(Default)]
struct CachedMsDragSlot {
    key: Option<(u64, Locale, u32, u32)>,
    galley: Option<Arc<Galley>>,
}

#[derive(Default)]
struct TppUiCache {
    epoch: GalleyEpoch,
    key: Option<StaticTppKey>,
    data: Option<StaticTppData>,
    drag_slots: [CachedMsDragSlot; 7],
    drag_accum: [f32; 7],
    editing_mask: u8,
    focus_edit_slot: Option<usize>,
    styles_key: Option<(u64, Locale, u32)>,
    style_galleys: Vec<(String, Arc<Galley>)>,
    col1_card_heights: [Option<(u64, f32)>; 4],
    shapes_buf: Vec<egui::Shape>,
}

thread_local! {
    static TPP_UI_CACHE: RefCell<TppUiCache> = RefCell::new(TppUiCache::default());
}

/// Clears transient Timing Post-Processor UI interaction state (active `DragValue` focus,
/// drag accumulator, and edit mask) when closing or cancelling the dialog.
pub fn reset_tpp_ui_cache() {
    TPP_UI_CACHE.with(|cell| {
        let mut cache = cell.borrow_mut();
        cache.editing_mask = 0;
        cache.focus_edit_slot = None;
        cache.drag_accum = [0.0; 7];
    });
}

fn build_static_tpp_data(
    mut layout: impl FnMut(&str, &egui::FontId) -> Arc<Galley>,
    catalog: &Catalog,
    body_font: &egui::FontId,
    btn_font: &egui::FontId,
    small_font: &egui::FontId,
) -> StaticTppData {
    let mut build =
        |key: &str, fb: &str, font: &egui::FontId| layout(catalog.get(key).unwrap_or(fb), font);
    let grp_font = egui::FontId::proportional(11.5);
    StaticTppData {
        group_lead: build("dlg-tpp-group-lead", "Lead-in / Lead-out", &grp_font),
        group_adjacent: build(
            "dlg-tpp-group-adjacent",
            "Make adjacent subtitles continuous",
            &grp_font,
        ),
        group_keyframes: build("dlg-tpp-group-keyframes", "Keyframe snapping", &grp_font),
        group_options: build("dlg-tpp-group-options", "Options", &grp_font),
        group_styles: build("dlg-tpp-group-styles", "Apply to styles", &grp_font),
        keyframes_missing_hint: build(
            "dlg-tpp-no-keyframes",
            "Requires loaded keyframes or video.",
            small_font,
        ),
        adj_max_gap_lbl: build("dlg-tpp-max-gap", "Max gap:", body_font),
        adj_bias_prefix: build("dlg-tpp-adj-bias-prefix", "Bias:", body_font),
        adj_bias_start: build("dlg-tpp-bias-start", "Start <-", body_font),
        adj_bias_end: build("dlg-tpp-bias-end", "-> End", body_font),
        lead_in_a11y: catalog
            .get("dlg-tpp-lead-in-a11y")
            .unwrap_or("Lead-in (ms)"),
        lead_out_a11y: catalog
            .get("dlg-tpp-lead-out-a11y")
            .unwrap_or("Lead-out (ms)"),
        adj_thr_lbl: catalog
            .get("dlg-tpp-adj-threshold-a11y")
            .unwrap_or("Adjacent threshold (ms)"),
        adj_bias_lbl: catalog
            .get("dlg-tpp-adj-bias-a11y")
            .unwrap_or("Adjacent bias"),
        kf_start_before_lbl: build("dlg-tpp-kf-start-before", "Starts before:", body_font),
        kf_start_after_lbl: build("dlg-tpp-kf-start-after", "Starts after:", body_font),
        kf_end_before_lbl: build("dlg-tpp-kf-end-before", "Ends before:", body_font),
        kf_end_after_lbl: build("dlg-tpp-kf-end-after", "Ends after:", body_font),
        kf_start_prev_a11y: catalog
            .get("dlg-tpp-kf-start-before-a11y")
            .unwrap_or("Keyframe start before (ms)"),
        kf_start_next_a11y: catalog
            .get("dlg-tpp-kf-start-after-a11y")
            .unwrap_or("Keyframe start after (ms)"),
        kf_end_prev_a11y: catalog
            .get("dlg-tpp-kf-end-before-a11y")
            .unwrap_or("Keyframe end before (ms)"),
        kf_end_next_a11y: catalog
            .get("dlg-tpp-kf-end-after-a11y")
            .unwrap_or("Keyframe end after (ms)"),
        chk_lead_in: build("dlg-tpp-add-lead-in", "Add lead-in (ms)", body_font),
        chk_lead_out: build("dlg-tpp-add-lead-out", "Add lead-out (ms)", body_font),
        chk_enable: build("dlg-tpp-enable", "Enable", body_font),
        chk_skip_comments: build("dlg-tpp-skip-comments", "Skip comment lines", body_font),
        chk_selected_only: build("dlg-tpp-selected-only", "Affect selection only", body_font),
        chk_prevent_overlap: build(
            "dlg-tpp-prevent-overlap",
            "Enforce non-overlapping",
            body_font,
        ),
        btn_styles_all: build("dlg-tpp-styles-all", "All", btn_font),
        btn_styles_none: build("dlg-tpp-styles-none", "None", btn_font),
        btn_help: build("btn-help", "Help", btn_font),
        btn_ok: build("btn-ok", "OK", btn_font),
        btn_cancel: build("btn-cancel", "Cancel", btn_font),
    }
}

impl TppUiCache {
    fn sync(&mut self, ui: &Ui, catalog: &Catalog, script_styles: &[String]) {
        let epoch_gen = self.epoch.sync(ui.ctx());
        let style = ui.style();
        let body_font = TextStyle::Body.resolve(style);
        let btn_font = TextStyle::Button.resolve(style);
        let small_font = TextStyle::Small.resolve(style);
        let sk = StaticTppKey {
            epoch: epoch_gen,
            locale: catalog.locale(),
            body_size_bits: body_font.size.to_bits(),
            btn_size_bits: btn_font.size.to_bits(),
            small_size_bits: small_font.size.to_bits(),
        };
        if self.key != Some(sk) || self.data.is_none() {
            ui.ctx().fonts_mut(|f| {
                self.data = Some(build_static_tpp_data(
                    |text, font| {
                        f.layout_no_wrap(text.to_owned(), font.clone(), Color32::PLACEHOLDER)
                    },
                    catalog,
                    &body_font,
                    &btn_font,
                    &small_font,
                ));
                self.key = Some(sk);
            });
        }
        let st_key = (epoch_gen, catalog.locale(), body_font.size.to_bits());
        let styles_match = self.styles_key == Some(st_key)
            && self.style_galleys.len() == script_styles.len()
            && self
                .style_galleys
                .iter()
                .zip(script_styles.iter())
                .all(|((cached_name, _), s)| cached_name == s);
        if !styles_match {
            ui.ctx().fonts_mut(|f| {
                self.style_galleys.clear();
                self.style_galleys.reserve(script_styles.len());
                for name in script_styles {
                    let g = f.layout_no_wrap(name.clone(), body_font.clone(), Color32::PLACEHOLDER);
                    self.style_galleys.push((name.clone(), g));
                }
            });
            self.styles_key = Some(st_key);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn prepare_ms_drag_slot(
    ui: &Ui,
    slot: &mut CachedMsDragSlot,
    editing_mask: u8,
    slot_idx: usize,
    epoch: u64,
    locale: Locale,
    body_size_bits: u32,
    enabled: bool,
    val: u32,
    prefix: &str,
) -> (Vec2, bool) {
    let is_editing = enabled && (editing_mask & (1u8 << slot_idx)) != 0;
    if is_editing {
        return (Vec2::new(82.0, ui.spacing().interact_size.y), true);
    }
    let key = (epoch, locale, body_size_bits, val);
    if slot.key != Some(key) || slot.galley.is_none() {
        let font = TextStyle::Body.resolve(ui.style());
        let txt = format!("{prefix}{val} ms");
        let g = ui.fonts_mut(|f| f.layout_no_wrap(txt, font, Color32::PLACEHOLDER));
        slot.galley = Some(g);
        slot.key = Some(key);
    }
    let pad = ui.spacing().button_padding;
    let g_size = slot.galley.as_ref().map_or(Vec2::ZERO, |g| g.size());
    let size = Vec2::new(
        (g_size.x + pad.x * 2.0).max(62.0),
        (g_size.y + pad.y * 2.0).max(ui.spacing().interact_size.y),
    );
    (size, false)
}

fn fast_tpp_button_in_rect(
    ui: &mut Ui,
    rect: egui::Rect,
    id: egui::Id,
    galley: &Arc<Galley>,
    a11y: bool,
) -> bool {
    let resp = ui.interact(rect, id, Sense::click());
    if a11y || resp.clicked() || resp.gained_focus() {
        resp.widget_info(|| WidgetInfo::labeled(Role::Button, true, galley.text()));
    }
    if ui.is_rect_visible(rect) {
        let visuals = ui.style().interact(&resp);
        let pos = egui::pos2(
            rect.center().x - galley.size().x * 0.5,
            rect.center().y - galley.size().y * 0.5,
        );
        ui.painter().extend([
            egui::Shape::Rect(egui::epaint::RectShape::new(
                rect,
                visuals.corner_radius,
                visuals.weak_bg_fill,
                visuals.bg_stroke,
                egui::StrokeKind::Inside,
            )),
            egui::Shape::galley(pos, Arc::clone(galley), visuals.text_color()),
        ]);
    }
    resp.clicked()
}

fn accumulate_ms_drag(accum: &mut f32, val: &mut u32, delta_px: f32) -> bool {
    if !delta_px.is_finite() {
        return false;
    }
    *accum += delta_px;
    #[allow(clippy::cast_possible_truncation)]
    let step = accum.trunc() as i64;
    if step == 0 {
        return false;
    }
    #[allow(clippy::cast_precision_loss)]
    {
        *accum -= step as f32;
    }
    let next = (i64::from(*val) + step).clamp(0, i64::from(u32::MAX));
    let next_u32 = u32::try_from(next).unwrap_or(*val);
    let changed = next_u32 != *val;
    *val = next_u32;
    changed
}

#[allow(clippy::too_many_arguments)]
fn fast_ms_drag_at(
    ui: &mut Ui,
    rect: egui::Rect,
    id: egui::Id,
    slot: &CachedMsDragSlot,
    drag_accum: &mut f32,
    editing_mask: &mut u8,
    focus_slot: &mut Option<usize>,
    slot_idx: usize,
    is_editing: bool,
    enabled: bool,
    val: &mut u32,
    prefix: &str,
    a11y_label: &str,
    a11y: bool,
) {
    let bit = 1u8 << slot_idx;
    if is_editing {
        *drag_accum = 0.0;
        let resp = ui.put(rect, egui::DragValue::new(val).prefix(prefix).suffix(" ms"));
        if a11y || resp.clicked() || resp.gained_focus() || resp.changed() {
            resp.widget_info(|| labeled_drag_info(true, f64::from(*val), a11y_label));
        }
        if *focus_slot == Some(slot_idx) {
            resp.request_focus();
            *focus_slot = None;
        } else if resp.lost_focus() {
            *editing_mask &= !bit;
        }
        return;
    }
    let Some(ref galley) = slot.galley else {
        return;
    };
    let visuals = if enabled || a11y {
        let sense = if enabled {
            Sense::click_and_drag()
        } else {
            Sense::hover()
        };
        let resp = ui.interact(rect, id, sense);
        let mut changed = false;
        if enabled {
            if resp.clicked() {
                *drag_accum = 0.0;
                *editing_mask |= bit;
                *focus_slot = Some(slot_idx);
            } else if resp.dragged() {
                changed = accumulate_ms_drag(drag_accum, val, resp.drag_delta().x);
            } else {
                *drag_accum = 0.0;
            }
        } else {
            *drag_accum = 0.0;
        }
        if a11y || resp.clicked() || resp.gained_focus() || changed {
            resp.widget_info(|| labeled_drag_info(enabled, f64::from(*val), a11y_label));
        }
        if !ui.is_rect_visible(rect) {
            return;
        }
        if enabled {
            ui.style().interact(&resp)
        } else {
            &ui.visuals().widgets.noninteractive
        }
    } else {
        if !ui.is_rect_visible(rect) {
            return;
        }
        &ui.visuals().widgets.noninteractive
    };
    let pos = egui::pos2(
        rect.center().x - galley.size().x * 0.5,
        rect.center().y - galley.size().y * 0.5,
    );
    ui.painter().extend([
        egui::Shape::Rect(egui::epaint::RectShape::new(
            rect,
            visuals.corner_radius,
            visuals.bg_fill,
            visuals.bg_stroke,
            egui::StrokeKind::Inside,
        )),
        egui::Shape::galley(pos, Arc::clone(galley), visuals.text_color()),
    ]);
}

fn fast_bias_slider_at(
    ui: &mut Ui,
    rect: egui::Rect,
    id: egui::Id,
    enabled: bool,
    value: &mut f64,
    a11y_label: &str,
    a11y: bool,
) {
    let visuals = if enabled || a11y {
        let sense = if enabled {
            Sense::click_and_drag()
        } else {
            Sense::hover()
        };
        let resp = ui.interact(rect, id, sense);
        let prev = *value;
        if enabled {
            if resp.is_pointer_button_down_on()
                && let Some(pos) = resp.interact_pointer_pos()
            {
                let x0 = rect.left() + 6.0;
                let x1 = (rect.right() - 6.0).max(x0 + 1.0);
                *value = f64::from(((pos.x - x0) / (x1 - x0)).clamp(0.0, 1.0));
            } else if resp.has_focus() {
                let step = ui.input(|i| {
                    let dec =
                        i.key_pressed(egui::Key::ArrowLeft) || i.key_pressed(egui::Key::ArrowDown);
                    let inc =
                        i.key_pressed(egui::Key::ArrowRight) || i.key_pressed(egui::Key::ArrowUp);
                    i32::from(inc) - i32::from(dec)
                });
                if step != 0 {
                    *value = (*value + f64::from(step) * 0.05).clamp(0.0, 1.0);
                }
            }
        }
        let changed = (*value - prev).abs() > f64::EPSILON;
        if a11y || resp.clicked() || resp.gained_focus() || changed {
            resp.widget_info(|| WidgetInfo::slider(enabled, *value, a11y_label));
        }
        if !ui.is_rect_visible(rect) {
            return;
        }
        if enabled {
            ui.style().interact(&resp)
        } else {
            &ui.visuals().widgets.noninteractive
        }
    } else {
        if !ui.is_rect_visible(rect) {
            return;
        }
        &ui.visuals().widgets.noninteractive
    };
    let radius = ui.spacing().slider_rail_height * 0.5;
    let rail = egui::Rect::from_center_size(
        rect.center(),
        Vec2::new(rect.width(), ui.spacing().slider_rail_height),
    );
    let painter = ui.painter();
    painter.rect_filled(rail, radius, visuals.bg_fill);
    #[allow(clippy::cast_possible_truncation)]
    let t = value.clamp(0.0, 1.0) as f32;
    let hx = egui::lerp((rect.left() + 6.0)..=(rect.right() - 6.0), t);
    painter.circle(
        egui::pos2(hx, rect.center().y),
        6.0,
        visuals.bg_fill,
        visuals.bg_stroke,
    );
}

fn fast_galley_label_a11y(ui: &mut Ui, galley: &Arc<Galley>, color: Color32, a11y: bool) {
    if a11y {
        let (rect, resp) = ui.allocate_exact_size(galley.size(), Sense::hover());
        resp.widget_info(|| WidgetInfo::labeled(Role::Label, ui.is_enabled(), galley.text()));
        if ui.is_rect_visible(rect) {
            ui.painter().galley(rect.min, Arc::clone(galley), color);
        }
    } else {
        let (_, rect) = ui.allocate_space(galley.size());
        if ui.is_rect_visible(rect) {
            ui.painter().galley(rect.min, Arc::clone(galley), color);
        }
    }
}

fn fast_checkbox_size(ui: &Ui, galley: &Galley) -> Vec2 {
    let icon_w = ui.spacing().icon_width;
    let icon_gap = ui.spacing().icon_spacing;
    Vec2::new(
        icon_w + icon_gap + galley.size().x,
        galley
            .size()
            .y
            .max(icon_w)
            .max(ui.spacing().interact_size.y),
    )
}

fn fast_checkbox_in_rect(
    ui: &mut Ui,
    rect: egui::Rect,
    id: egui::Id,
    enabled: bool,
    checked: &mut bool,
    galley: &Arc<Galley>,
    a11y: bool,
) -> bool {
    let (clicked, visuals) = if enabled || a11y {
        let sense = if enabled {
            Sense::click()
        } else {
            Sense::hover()
        };
        let resp = ui.interact(rect, id, sense);
        let clicked = enabled && resp.clicked();
        if clicked {
            *checked = !*checked;
        }
        if a11y || clicked || resp.gained_focus() {
            resp.widget_info(|| {
                WidgetInfo::selected(Role::CheckBox, enabled, *checked, galley.text())
            });
        }
        if !ui.is_rect_visible(rect) {
            return clicked;
        }
        let v = if enabled {
            ui.style().interact(&resp)
        } else {
            &ui.visuals().widgets.noninteractive
        };
        (clicked, v)
    } else {
        if !ui.is_rect_visible(rect) {
            return false;
        }
        (false, &ui.visuals().widgets.noninteractive)
    };
    let icon_w = ui.spacing().icon_width;
    let icon_gap = ui.spacing().icon_spacing;
    let box_rect = egui::Rect::from_center_size(
        egui::pos2(rect.min.x + icon_w * 0.5, rect.center().y),
        Vec2::splat(icon_w),
    );
    let box_shape = egui::Shape::Rect(egui::epaint::RectShape::new(
        box_rect,
        visuals.corner_radius,
        visuals.bg_fill,
        visuals.bg_stroke,
        egui::StrokeKind::Inside,
    ));
    let pos = egui::pos2(
        rect.min.x + icon_w + icon_gap,
        rect.center().y - galley.size().y * 0.5,
    );
    let text_shape = egui::Shape::galley(pos, Arc::clone(galley), visuals.text_color());
    if *checked {
        let s = box_rect.shrink(3.0);
        ui.painter().extend([
            box_shape,
            egui::Shape::line_segment(
                [
                    egui::pos2(s.min.x, s.center().y),
                    egui::pos2(s.center().x - 1.0, s.max.y),
                ],
                visuals.fg_stroke,
            ),
            egui::Shape::line_segment(
                [
                    egui::pos2(s.center().x - 1.0, s.max.y),
                    egui::pos2(s.max.x, s.min.y),
                ],
                visuals.fg_stroke,
            ),
            text_shape,
        ]);
    } else {
        ui.painter().extend([box_shape, text_shape]);
    }
    clicked
}

fn fast_checkbox_enabled_a11y(
    ui: &mut Ui,
    enabled: bool,
    checked: &mut bool,
    galley: &Arc<Galley>,
    a11y: bool,
) -> bool {
    let size = fast_checkbox_size(ui, galley);
    let (id, rect) = ui.allocate_space(size);
    fast_checkbox_in_rect(ui, rect, id, enabled, checked, galley, a11y)
}

#[allow(clippy::too_many_arguments)]
fn fast_checkbox_drag_row(
    ui: &mut Ui,
    checked: &mut bool,
    chk_galley: &Arc<Galley>,
    slot: &mut CachedMsDragSlot,
    drag_accum: &mut f32,
    editing_mask: &mut u8,
    focus_slot: &mut Option<usize>,
    slot_idx: usize,
    epoch: u64,
    locale: Locale,
    body_size_bits: u32,
    val: &mut u32,
    a11y_label: &str,
    a11y: bool,
) {
    let chk_size = fast_checkbox_size(ui, chk_galley);
    let (drag_size, is_editing) = prepare_ms_drag_slot(
        ui,
        slot,
        *editing_mask,
        slot_idx,
        epoch,
        locale,
        body_size_bits,
        *checked,
        *val,
        "",
    );
    let gap = ui.spacing().item_spacing.x;
    let row_h = chk_size.y.max(drag_size.y);
    let (_, row_rect) = ui.allocate_space(Vec2::new(chk_size.x + gap + drag_size.x, row_h));
    let chk_rect = egui::Rect::from_min_size(
        egui::pos2(row_rect.min.x, row_rect.center().y - chk_size.y * 0.5),
        chk_size,
    );
    let drag_rect = egui::Rect::from_min_size(
        egui::pos2(
            chk_rect.max.x + gap,
            row_rect.center().y - drag_size.y * 0.5,
        ),
        drag_size,
    );
    let chk_id = ui.auto_id_with(slot_idx * 2);
    let drag_id = ui.auto_id_with(slot_idx * 2 + 1);
    fast_checkbox_in_rect(ui, chk_rect, chk_id, true, checked, chk_galley, a11y);
    fast_ms_drag_at(
        ui,
        drag_rect,
        drag_id,
        slot,
        drag_accum,
        editing_mask,
        focus_slot,
        slot_idx,
        is_editing,
        *checked,
        val,
        "",
        a11y_label,
        a11y,
    );
}

#[allow(clippy::too_many_arguments)]
fn fast_checkbox_pair_or_stack(
    ui: &mut Ui,
    en_a: bool,
    chk_a: &mut bool,
    gal_a: &Arc<Galley>,
    en_b: bool,
    chk_b: &mut bool,
    gal_b: &Arc<Galley>,
    a11y: bool,
) {
    let sz_a = fast_checkbox_size(ui, gal_a);
    let sz_b = fast_checkbox_size(ui, gal_b);
    let gap = 16.0_f32;
    let avail_w = ui.available_width();
    if sz_a.x + gap + sz_b.x <= avail_w {
        let row_h = sz_a.y.max(sz_b.y);
        let (_, row_rect) = ui.allocate_space(Vec2::new(sz_a.x + gap + sz_b.x, row_h));
        let ra = egui::Rect::from_min_size(
            egui::pos2(row_rect.min.x, row_rect.center().y - sz_a.y * 0.5),
            sz_a,
        );
        let rb = egui::Rect::from_min_size(
            egui::pos2(ra.max.x + gap, row_rect.center().y - sz_b.y * 0.5),
            sz_b,
        );
        let id_a = ui.auto_id_with(("tpp_chk_pair", gal_a.text()));
        let id_b = ui.auto_id_with(("tpp_chk_pair", gal_b.text()));
        fast_checkbox_in_rect(ui, ra, id_a, en_a, chk_a, gal_a, a11y);
        fast_checkbox_in_rect(ui, rb, id_b, en_b, chk_b, gal_b, a11y);
    } else {
        fast_checkbox_enabled_a11y(ui, en_a, chk_a, gal_a, a11y);
        fast_checkbox_enabled_a11y(ui, en_b, chk_b, gal_b, a11y);
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn fast_checkbox_drag_pair_or_stack(
    ui: &mut Ui,
    epoch: u64,
    locale: Locale,
    body_size_bits: u32,
    editing_mask: &mut u8,
    focus_slot: &mut Option<usize>,
    chk_a: &mut bool,
    gal_a: &Arc<Galley>,
    slot_a: &mut CachedMsDragSlot,
    accum_a: &mut f32,
    val_a: &mut u32,
    a11y_a: &str,
    chk_b: &mut bool,
    gal_b: &Arc<Galley>,
    slot_b: &mut CachedMsDragSlot,
    accum_b: &mut f32,
    val_b: &mut u32,
    a11y_b: &str,
    a11y: bool,
) {
    let chk_sz_a = fast_checkbox_size(ui, gal_a);
    let (drag_sz_a, edit_a) = prepare_ms_drag_slot(
        ui,
        slot_a,
        *editing_mask,
        0,
        epoch,
        locale,
        body_size_bits,
        *chk_a,
        *val_a,
        "",
    );
    let chk_sz_b = fast_checkbox_size(ui, gal_b);
    let (drag_sz_b, edit_b) = prepare_ms_drag_slot(
        ui,
        slot_b,
        *editing_mask,
        1,
        epoch,
        locale,
        body_size_bits,
        *chk_b,
        *val_b,
        "",
    );
    let gap = 6.0_f32;
    let item_gap = 14.0_f32;
    let w_a = chk_sz_a.x + gap + drag_sz_a.x;
    let w_b = chk_sz_b.x + gap + drag_sz_b.x;
    if w_a + item_gap + w_b <= ui.available_width() {
        let row_h = chk_sz_a.y.max(drag_sz_a.y).max(chk_sz_b.y).max(drag_sz_b.y);
        let (_, row_rect) = ui.allocate_space(Vec2::new(w_a + item_gap + w_b, row_h));
        let first_chk = egui::Rect::from_min_size(
            egui::pos2(row_rect.min.x, row_rect.center().y - chk_sz_a.y * 0.5),
            chk_sz_a,
        );
        let first_drag = egui::Rect::from_min_size(
            egui::pos2(
                first_chk.max.x + gap,
                row_rect.center().y - drag_sz_a.y * 0.5,
            ),
            drag_sz_a,
        );
        let second_chk = egui::Rect::from_min_size(
            egui::pos2(
                first_drag.max.x + item_gap,
                row_rect.center().y - chk_sz_b.y * 0.5,
            ),
            chk_sz_b,
        );
        let second_drag = egui::Rect::from_min_size(
            egui::pos2(
                second_chk.max.x + gap,
                row_rect.center().y - drag_sz_b.y * 0.5,
            ),
            drag_sz_b,
        );
        fast_checkbox_in_rect(
            ui,
            first_chk,
            ui.auto_id_with(0usize),
            true,
            chk_a,
            gal_a,
            a11y,
        );
        fast_ms_drag_at(
            ui,
            first_drag,
            ui.auto_id_with(1usize),
            slot_a,
            accum_a,
            editing_mask,
            focus_slot,
            0,
            edit_a,
            *chk_a,
            val_a,
            "",
            a11y_a,
            a11y,
        );
        fast_checkbox_in_rect(
            ui,
            second_chk,
            ui.auto_id_with(2usize),
            true,
            chk_b,
            gal_b,
            a11y,
        );
        fast_ms_drag_at(
            ui,
            second_drag,
            ui.auto_id_with(3usize),
            slot_b,
            accum_b,
            editing_mask,
            focus_slot,
            1,
            edit_b,
            *chk_b,
            val_b,
            "",
            a11y_b,
            a11y,
        );
    } else {
        fast_checkbox_drag_row(
            ui,
            chk_a,
            gal_a,
            slot_a,
            accum_a,
            editing_mask,
            focus_slot,
            0,
            epoch,
            locale,
            body_size_bits,
            val_a,
            a11y_a,
            a11y,
        );
        fast_checkbox_drag_row(
            ui,
            chk_b,
            gal_b,
            slot_b,
            accum_b,
            editing_mask,
            focus_slot,
            1,
            epoch,
            locale,
            body_size_bits,
            val_b,
            a11y_b,
            a11y,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn fast_enable_labeled_drag_row(
    ui: &mut Ui,
    checked: &mut bool,
    chk_galley: &Arc<Galley>,
    lbl_galley: &Arc<Galley>,
    slot: &mut CachedMsDragSlot,
    drag_accum: &mut f32,
    editing_mask: &mut u8,
    focus_slot: &mut Option<usize>,
    slot_idx: usize,
    epoch: u64,
    locale: Locale,
    body_size_bits: u32,
    val: &mut u32,
    a11y_label: &str,
    text_color: Color32,
    a11y: bool,
) {
    let chk_sz = fast_checkbox_size(ui, chk_galley);
    let lbl_sz = lbl_galley.size();
    let (drag_sz, is_editing) = prepare_ms_drag_slot(
        ui,
        slot,
        *editing_mask,
        slot_idx,
        epoch,
        locale,
        body_size_bits,
        *checked,
        *val,
        "",
    );
    let gap = 6.0_f32;
    let group_gap = 16.0_f32;
    let row_w = chk_sz.x + group_gap + lbl_sz.x + gap + drag_sz.x;
    let row_h = chk_sz.y.max(lbl_sz.y).max(drag_sz.y);
    let (_, row_rect) = ui.allocate_space(Vec2::new(row_w, row_h));
    let chk_rect = egui::Rect::from_min_size(
        egui::pos2(row_rect.min.x, row_rect.center().y - chk_sz.y * 0.5),
        chk_sz,
    );
    let lbl_rect = egui::Rect::from_min_size(
        egui::pos2(
            chk_rect.max.x + group_gap,
            row_rect.center().y - lbl_sz.y * 0.5,
        ),
        lbl_sz,
    );
    let drag_rect = egui::Rect::from_min_size(
        egui::pos2(lbl_rect.max.x + gap, row_rect.center().y - drag_sz.y * 0.5),
        drag_sz,
    );
    fast_checkbox_in_rect(
        ui,
        chk_rect,
        ui.auto_id_with(slot_idx * 2),
        true,
        checked,
        chk_galley,
        a11y,
    );
    if a11y {
        let r = ui.interact(
            lbl_rect,
            ui.auto_id_with(("tpp_lbl", slot_idx)),
            Sense::hover(),
        );
        r.widget_info(|| WidgetInfo::labeled(Role::Label, ui.is_enabled(), lbl_galley.text()));
    }
    if ui.is_rect_visible(lbl_rect) {
        let lbl_col = if *checked {
            text_color
        } else {
            ui.visuals().widgets.noninteractive.text_color()
        };
        ui.painter()
            .galley(lbl_rect.min, Arc::clone(lbl_galley), lbl_col);
    }
    fast_ms_drag_at(
        ui,
        drag_rect,
        ui.auto_id_with(slot_idx * 2 + 1),
        slot,
        drag_accum,
        editing_mask,
        focus_slot,
        slot_idx,
        is_editing,
        *checked,
        val,
        "",
        a11y_label,
        a11y,
    );
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn fast_kf_grid_pair_row(
    ui: &mut Ui,
    enabled: bool,
    epoch: u64,
    locale: Locale,
    body_size_bits: u32,
    editing_mask: &mut u8,
    focus_slot: &mut Option<usize>,
    left_lbl_col_w: f32,
    right_lbl_col_w: f32,
    lbl_a: &Arc<Galley>,
    slot_a: &mut CachedMsDragSlot,
    accum_a: &mut f32,
    idx_a: usize,
    val_a: &mut u32,
    a11y_a: &str,
    lbl_b: &Arc<Galley>,
    slot_b: &mut CachedMsDragSlot,
    accum_b: &mut f32,
    idx_b: usize,
    val_b: &mut u32,
    a11y_b: &str,
    text_color: Color32,
    a11y: bool,
) {
    let (sz_a, edit_a) = prepare_ms_drag_slot(
        ui,
        slot_a,
        *editing_mask,
        idx_a,
        epoch,
        locale,
        body_size_bits,
        enabled,
        *val_a,
        "",
    );
    let (sz_b, edit_b) = prepare_ms_drag_slot(
        ui,
        slot_b,
        *editing_mask,
        idx_b,
        epoch,
        locale,
        body_size_bits,
        enabled,
        *val_b,
        "",
    );
    let avail_w = ui.available_width().max(260.0);
    let col_gap = 14.0_f32;
    let lbl_gap = 6.0_f32;
    let sub_w = ((avail_w - col_gap) * 0.5).max(120.0);
    let box_w_a = sz_a.x.min((sub_w - left_lbl_col_w - lbl_gap).max(52.0));
    let box_w_b = sz_b.x.min((sub_w - right_lbl_col_w - lbl_gap).max(52.0));
    let row_h = sz_a.y.max(sz_b.y).max(lbl_a.size().y).max(lbl_b.size().y);
    let (_, row_rect) = ui.allocate_space(Vec2::new(avail_w, row_h));

    let x_left = row_rect.min.x;
    let x_right = row_rect.min.x + sub_w + col_gap;

    let lbl_rect_a = egui::Rect::from_min_size(
        egui::pos2(x_left, row_rect.center().y - lbl_a.size().y * 0.5),
        lbl_a.size(),
    );
    let drag_rect_a = egui::Rect::from_min_size(
        egui::pos2(
            x_left + left_lbl_col_w + lbl_gap,
            row_rect.center().y - sz_a.y * 0.5,
        ),
        Vec2::new(box_w_a, sz_a.y),
    );
    let lbl_rect_b = egui::Rect::from_min_size(
        egui::pos2(x_right, row_rect.center().y - lbl_b.size().y * 0.5),
        lbl_b.size(),
    );
    let drag_rect_b = egui::Rect::from_min_size(
        egui::pos2(
            (x_right + right_lbl_col_w + lbl_gap).min(row_rect.max.x - box_w_b),
            row_rect.center().y - sz_b.y * 0.5,
        ),
        Vec2::new(box_w_b, sz_b.y),
    );

    let paint_col_col = if enabled {
        text_color
    } else {
        ui.visuals().widgets.noninteractive.text_color()
    };
    if a11y {
        ui.interact(
            lbl_rect_a,
            ui.auto_id_with(("kf_lbl", idx_a)),
            Sense::hover(),
        )
        .widget_info(|| WidgetInfo::labeled(Role::Label, enabled, lbl_a.text()));
        ui.interact(
            lbl_rect_b,
            ui.auto_id_with(("kf_lbl", idx_b)),
            Sense::hover(),
        )
        .widget_info(|| WidgetInfo::labeled(Role::Label, enabled, lbl_b.text()));
    }
    if ui.is_rect_visible(row_rect) {
        ui.painter()
            .galley(lbl_rect_a.min, Arc::clone(lbl_a), paint_col_col);
        ui.painter()
            .galley(lbl_rect_b.min, Arc::clone(lbl_b), paint_col_col);
    }
    fast_ms_drag_at(
        ui,
        drag_rect_a,
        ui.auto_id_with(("tpp_kf_drag", idx_a)),
        slot_a,
        accum_a,
        editing_mask,
        focus_slot,
        idx_a,
        edit_a,
        enabled,
        val_a,
        "",
        a11y_a,
        a11y,
    );
    fast_ms_drag_at(
        ui,
        drag_rect_b,
        ui.auto_id_with(("tpp_kf_drag", idx_b)),
        slot_b,
        accum_b,
        editing_mask,
        focus_slot,
        idx_b,
        edit_b,
        enabled,
        val_b,
        "",
        a11y_b,
        a11y,
    );
}

#[allow(clippy::too_many_arguments)]
fn fast_bias_row_aegisub(
    ui: &mut Ui,
    enabled: bool,
    value: &mut f64,
    prefix_galley: &Arc<Galley>,
    start_galley: &Arc<Galley>,
    end_galley: &Arc<Galley>,
    a11y_label: &str,
    text_color: Color32,
    a11y: bool,
) {
    let lbl_sz = prefix_galley.size();
    let start_sz = start_galley.size();
    let end_sz = end_galley.size();
    let gap = 6.0_f32;
    let fixed_w = lbl_sz.x + gap * 3.0 + start_sz.x + end_sz.x + 4.0;
    let slider_w = (ui.available_width() - fixed_w).clamp(90.0, 195.0);
    let slider_sz = Vec2::new(slider_w, ui.spacing().interact_size.y);
    let row_h = lbl_sz.y.max(start_sz.y).max(end_sz.y).max(slider_sz.y);
    let (_, row_rect) = ui.allocate_space(Vec2::new(fixed_w + slider_w, row_h));

    let lbl_rect = egui::Rect::from_min_size(
        egui::pos2(row_rect.min.x, row_rect.center().y - lbl_sz.y * 0.5),
        lbl_sz,
    );
    let start_rect = egui::Rect::from_min_size(
        egui::pos2(
            lbl_rect.max.x + 10.0,
            row_rect.center().y - start_sz.y * 0.5,
        ),
        start_sz,
    );
    let slider_rect = egui::Rect::from_min_size(
        egui::pos2(
            start_rect.max.x + gap,
            row_rect.center().y - slider_sz.y * 0.5,
        ),
        slider_sz,
    );
    let end_rect = egui::Rect::from_min_size(
        egui::pos2(
            slider_rect.max.x + gap,
            row_rect.center().y - end_sz.y * 0.5,
        ),
        end_sz,
    );

    if a11y {
        ui.interact(lbl_rect, ui.auto_id_with("bias_lbl"), Sense::hover())
            .widget_info(|| {
                WidgetInfo::labeled(Role::Label, ui.is_enabled(), prefix_galley.text())
            });
    }
    if ui.is_rect_visible(row_rect) {
        let col = if enabled {
            text_color
        } else {
            ui.visuals().widgets.noninteractive.text_color()
        };
        let painter = ui.painter();
        painter.galley(lbl_rect.min, Arc::clone(prefix_galley), col);
        painter.galley(start_rect.min, Arc::clone(start_galley), col);
        painter.galley(end_rect.min, Arc::clone(end_galley), col);
    }
    fast_bias_slider_at(
        ui,
        slider_rect,
        ui.auto_id_with("bias_slider"),
        enabled,
        value,
        a11y_label,
        a11y,
    );
}

fn toggle_tpp_style(
    tpp_styles_none: &mut bool,
    styles_filter: &mut Vec<String>,
    style_galleys: &[(String, Arc<Galley>)],
    style_name: &str,
    checked_now: bool,
) {
    if *tpp_styles_none {
        *tpp_styles_none = false;
        styles_filter.clear();
        styles_filter.push(style_name.to_owned());
    } else if styles_filter.is_empty() {
        for (s, _) in style_galleys {
            if s != style_name {
                styles_filter.push(s.clone());
            }
        }
        if styles_filter.is_empty() {
            *tpp_styles_none = true;
        }
    } else if checked_now {
        if !styles_filter.iter().any(|s| s == style_name) {
            styles_filter.push(style_name.to_owned());
        }
        if style_galleys
            .iter()
            .all(|(s, _)| styles_filter.iter().any(|f| f == s))
        {
            styles_filter.clear();
        }
    } else {
        styles_filter.retain(|s| s != style_name);
        if styles_filter.is_empty() {
            *tpp_styles_none = true;
        }
    }
}

fn paint_help_title_close_x(
    painter: &egui::Painter,
    close_rect: egui::Rect,
    text_primary: Color32,
    x_hovered: bool,
    x_pressed: bool,
) {
    let x_color = if x_pressed || x_hovered {
        let fill = if x_pressed {
            Color32::from_rgb(177, 35, 22)
        } else {
            Color32::from_rgb(196, 43, 28)
        };
        painter.rect_filled(
            close_rect,
            egui::CornerRadius {
                nw: 0,
                ne: 6,
                sw: 0,
                se: 0,
            },
            fill,
        );
        Color32::WHITE
    } else {
        text_primary
    };
    let cx = close_rect.center();
    let half = 5.0;
    let x_stroke = Stroke::new(if x_hovered || x_pressed { 1.5 } else { 1.3 }, x_color);
    painter.line_segment(
        [
            egui::Pos2::new(cx.x - half, cx.y - half),
            egui::Pos2::new(cx.x + half, cx.y + half),
        ],
        x_stroke,
    );
    painter.line_segment(
        [
            egui::Pos2::new(cx.x + half, cx.y - half),
            egui::Pos2::new(cx.x - half, cx.y + half),
        ],
        x_stroke,
    );
}

#[allow(clippy::too_many_arguments)]
fn paint_stacked_help_title_bar(
    ui: &mut Ui,
    id: egui::Id,
    title: &str,
    close_label: &str,
    def_width: f32,
    header_bg: Color32,
    border_col: Color32,
    text_primary: Color32,
    top_highlight: Color32,
    header_accent: Color32,
) -> (bool, Vec2) {
    let ppp = ui.ctx().pixels_per_point();
    let one_px = 1.0 / ppp.clamp(0.5, 16.0);
    let bar_w = if ui.is_sizing_pass() {
        def_width
    } else {
        ui.available_width().max(def_width)
    };
    let (raw_bar_rect, _) = ui.allocate_exact_size(Vec2::new(bar_w, 30.0), Sense::hover());
    let bar_rect = ui_theme::snap_rect_px(raw_bar_rect, ppp);

    let close_rect = ui_theme::snap_rect_px(
        egui::Rect::from_min_size(
            egui::Pos2::new(bar_rect.max.x - 46.0, bar_rect.min.y),
            Vec2::new(46.0, 30.0),
        ),
        ppp,
    );
    let close_resp = ui.interact(close_rect, id.with("close_x"), Sense::click());
    close_resp.widget_info(|| WidgetInfo::labeled(Role::Button, true, close_label));
    let closed_x = close_resp.clicked();
    let x_pressed = close_resp.is_pointer_button_down_on();
    let x_hovered = close_resp.hovered();

    let title_font = TextStyle::Body.resolve(ui.style());
    let title_galley =
        ui.fonts_mut(|f| f.layout_no_wrap(title.to_owned(), title_font, text_primary));

    {
        let painter = ui.painter();
        painter.rect_filled(
            bar_rect,
            egui::CornerRadius {
                nw: 6,
                ne: 6,
                sw: 0,
                se: 0,
            },
            header_bg,
        );
        let hi_y = ui_theme::snap_px(bar_rect.min.y + one_px * 1.5, ppp);
        painter.line_segment(
            [
                egui::Pos2::new(bar_rect.min.x + 5.0, hi_y),
                egui::Pos2::new((close_rect.min.x - 2.0).max(bar_rect.min.x + 5.0), hi_y),
            ],
            Stroke::new(one_px, top_highlight),
        );
        let accent_bar_x = ui_theme::snap_px(bar_rect.min.x + 4.0, ppp);
        let accent_rect = egui::Rect::from_min_max(
            egui::Pos2::new(accent_bar_x, ui_theme::snap_px(bar_rect.min.y + 7.0, ppp)),
            egui::Pos2::new(
                ui_theme::snap_px(accent_bar_x + 2.5, ppp),
                ui_theme::snap_px(bar_rect.max.y - 7.0, ppp),
            ),
        );
        painter.rect_filled(accent_rect, egui::CornerRadius::same(1), header_accent);
        let sep_y = ui_theme::snap_px(bar_rect.max.y, ppp);
        painter.line_segment(
            [
                egui::Pos2::new(bar_rect.min.x, sep_y),
                egui::Pos2::new(bar_rect.max.x, sep_y),
            ],
            Stroke::new(one_px, border_col),
        );

        paint_help_title_close_x(painter, close_rect, text_primary, x_hovered, x_pressed);

        let title_clip = egui::Rect::from_min_max(
            egui::Pos2::new(
                ui_theme::snap_px(bar_rect.min.x + 12.0, ppp),
                bar_rect.min.y,
            ),
            egui::Pos2::new(
                ui_theme::snap_px((close_rect.min.x - 8.0).max(bar_rect.min.x + 12.0), ppp),
                bar_rect.max.y,
            ),
        );
        let text_y = ui_theme::snap_px(bar_rect.center().y - title_galley.size().y * 0.5, ppp);
        painter.with_clip_rect(title_clip).galley(
            egui::Pos2::new(title_clip.min.x, text_y),
            title_galley,
            text_primary,
        );
    }

    let drag_rect = egui::Rect::from_min_max(
        bar_rect.min,
        egui::Pos2::new(close_rect.min.x.max(bar_rect.min.x), bar_rect.max.y),
    );
    let drag_resp = ui.interact(drag_rect, id.with("title_drag"), Sense::drag());
    let drag_delta = if drag_resp.dragged() {
        drag_resp.drag_delta()
    } else {
        Vec2::ZERO
    };
    (closed_x, drag_delta)
}

#[derive(Clone, Copy)]
struct HelpOverlayPosState {
    pos: egui::Pos2,
    screen_size: Vec2,
    dragged: bool,
}

/// Renders the independent foreground stacked `Help` overlay modal when `host.open_help` is
/// `Some(topic)`, blocking clicks and `Escape` to the underlying modal while keeping
/// `host.open` preserved and focused after closing. Returns `true` if the overlay remains open.
#[allow(clippy::too_many_lines)]
pub fn show_help_overlay_modal(
    ctx: &egui::Context,
    host: &mut DialogHostState,
    palette: &Palette,
    catalog: &Catalog,
) -> bool {
    let Some(topic) = host.open_help else {
        return false;
    };
    let cur_pass = ctx.cumulative_pass_nr();
    if host.help_overlay_rendered_pass == Some(cur_pass) {
        return true;
    }
    host.help_overlay_rendered_pass = Some(cur_pass);

    let just_opened = cur_pass.saturating_sub(host.help_overlay_last_pass) > 1
        || host.help_overlay_topic != Some(topic);
    if just_opened {
        if host.help_overlay_topic.is_none() {
            host.help_prev_focus = ctx.memory(egui::Memory::focused);
        }
        host.help_overlay_topic = Some(topic);
    }

    // W22 K2: the scrim covers the whole window, the Help window stays under the caption bar.
    let full = ctx.content_rect();
    let screen = ui_theme::modal::client_rect(ctx);
    let has_screen = screen.is_finite() && screen.width() > 0.0 && screen.height() > 0.0;
    let is_light = palette.dialog_bg.r > 128;
    let win_id = egui::Id::unique("hlouis_stacked_help_win");
    let open_t = ui_theme::eval_modal_open_spring(ctx, win_id, true);
    if has_screen {
        let scrim_resp = egui::Area::new(egui::Id::unique("hlouis_stacked_help_scrim"))
            .order(egui::Order::Foreground)
            .fixed_pos(full.min)
            .interactable(true)
            .show(ctx, |ui| {
                let _ = ui.allocate_exact_size(full.size(), Sense::click_and_drag());
                let base_alpha = if is_light { 26.0 } else { 56.0 };
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let a = (base_alpha * open_t).round().clamp(0.0, 255.0) as u8;
                ui.painter()
                    .rect_filled(full, 0.0, Color32::from_rgba_unmultiplied(0, 0, 0, a));
            });
        ctx.move_to_top(scrim_resp.response.layer_id);
    }

    let ppp = ctx.pixels_per_point();
    let max_win = if has_screen {
        Vec2::new(
            (screen.width() - 8.0).clamp(1.0, screen.width().max(1.0)),
            (screen.height() - 8.0).clamp(1.0, screen.height().max(1.0)),
        )
    } else {
        Vec2::new(1280.0, 720.0)
    };
    let def_size = ActiveDialog::Help(topic).default_size();
    let init_size = def_size.min(max_win);
    let pos_id = win_id.with("pos_state");
    let default_raw = if has_screen {
        screen.center() - init_size * 0.5 + Vec2::new(16.0, 16.0)
    } else {
        egui::Pos2::new(76.0, 76.0)
    };
    let default_pos = ui_theme::clamp_window_pos(screen, default_raw, init_size);
    let prev_pos_state = ctx.data(|d| d.get_temp::<HelpOverlayPosState>(pos_id));
    let mut dragged = prev_pos_state.is_some_and(|s| s.dragged);
    let raw_win_pos = match prev_pos_state {
        Some(saved) if !just_opened && (saved.dragged || saved.screen_size == screen.size()) => {
            ui_theme::clamp_window_pos(screen, saved.pos, init_size)
        }
        _ => {
            dragged = false;
            default_pos
        }
    };
    let win_pos = egui::pos2(
        ui_theme::snap_px(raw_win_pos.x, ppp),
        ui_theme::snap_px(raw_win_pos.y, ppp),
    );

    let title = ActiveDialog::Help(topic).title(catalog);
    let close_label = catalog.get("dlg-close-window").unwrap_or("Close window");
    let frame = ui_theme::cyber_dialog_frame(palette);

    let mut closed_x = false;
    let mut drag_delta = Vec2::ZERO;
    let mut body_action: Option<DialogAction> = None;

    let win_resp = egui::Window::new(&title)
        .id(win_id)
        .title_bar(false)
        .collapsible(false)
        .resizable(true)
        .movable(false)
        .order(egui::Order::Foreground)
        .current_pos(win_pos)
        .default_size(init_size)
        .max_size(max_win)
        .frame(frame)
        .show(ctx, |ui| {
            ctx.move_to_top(ui.layer_id());
            ctx.memory_mut(|m| m.set_modal_layer(ui.layer_id()));
            if ui.is_sizing_pass() {
                ui.set_max_width(init_size.x);
            }
            if open_t < 0.999 {
                ui.multiply_opacity(0.65 + 0.35 * open_t);
            }

            let (x_hit, bar_drag) = paint_stacked_help_title_bar(
                ui,
                win_id,
                &title,
                close_label,
                init_size.x,
                rgba(palette.elevated_card_bg),
                rgba(palette.border),
                rgba(palette.text_primary),
                rgba(palette.elevated_top_highlight),
                rgba(palette.cyber_header_accent),
            );
            closed_x = x_hit;
            drag_delta = bar_drag;

            egui::Frame::NONE
                .inner_margin(egui::Margin::same(10))
                .show(ui, |ui| {
                    let spacing = ui.spacing_mut();
                    spacing.button_padding = Vec2::new(10.0, 4.0);
                    spacing.item_spacing = Vec2::new(6.0, 5.0);
                    spacing.interact_size = Vec2::new(26.0, 22.0);
                    body_action = properties_help::show_help_dialog_with_focus(
                        ui,
                        topic,
                        catalog,
                        just_opened,
                    );
                });
        });

    if let Some(resp) = win_resp {
        ctx.move_to_top(resp.response.layer_id);
    }

    if closed_x || body_action == Some(DialogAction::Close) {
        host.open_help = None;
        host.help_overlay_topic = None;
        host.help_overlay_last_pass = 0;
        ctx.data_mut(|d| d.remove::<HelpOverlayPosState>(pos_id));
        if let Some(prev_focus) = host.help_prev_focus.take() {
            ctx.memory_mut(|m| m.request_focus(prev_focus));
        }
        false
    } else {
        host.help_overlay_last_pass = cur_pass;
        if drag_delta != Vec2::ZERO {
            dragged = true;
        }
        let next_pos = ui_theme::clamp_window_pos(screen, win_pos + drag_delta, init_size);
        ctx.data_mut(|d| {
            d.insert_temp(
                pos_id,
                HelpOverlayPosState {
                    pos: next_pos,
                    screen_size: screen.size(),
                    dragged,
                },
            );
        });
        true
    }
}

/// Renders whichever dialog is currently open in `host.open`, returning any confirmed [`DialogAction`].
///
/// When `host.open_help` is `Some(topic)`, the underlying dialog is kept open and disabled while
/// [`show_help_overlay_modal`] renders the stacked foreground Help window on top.
#[allow(clippy::too_many_arguments)]
pub fn show_active_dialog(
    ui: &mut Ui,
    host: &mut DialogHostState,
    settings: &mut AppSettings,
    commands: &CommandRegistry,
    style_preview: Option<&dyn StylePreviewRenderer>,
    palette: &Palette,
    catalog: &Catalog,
) -> Option<DialogAction> {
    show_active_dialog_with_timecodes(
        ui,
        host,
        settings,
        commands,
        style_preview,
        palette,
        catalog,
        None,
    )
}

/// Like [`show_active_dialog`], borrowing the active timeline for Jump To. Indexed
/// video can have unequal millisecond intervals even at a constant nominal rate.
#[allow(clippy::too_many_arguments)]
pub fn show_active_dialog_with_timecodes(
    ui: &mut Ui,
    host: &mut DialogHostState,
    settings: &mut AppSettings,
    commands: &CommandRegistry,
    style_preview: Option<&dyn StylePreviewRenderer>,
    palette: &Palette,
    catalog: &Catalog,
    timecodes: Option<&Timecodes>,
) -> Option<DialogAction> {
    if host.last_skip_ws_setting != Some(settings.interface.skip_whitespace_translation) {
        host.translation_assistant.skip_whitespace = settings.interface.skip_whitespace_translation;
        host.last_skip_ws_setting = Some(settings.interface.skip_whitespace_translation);
    }

    let Some(active) = host.open else {
        host.modal_reveal_settled = None;
        if host.open_help.is_some() {
            show_help_overlay_modal(ui.ctx(), host, palette, catalog);
        }
        return None;
    };

    let help_blocking = host.open_help.is_some();
    let out = if help_blocking {
        ui.add_enabled_ui(false, |ui| {
            show_active_dialog_inner(
                ui,
                active,
                host,
                settings,
                commands,
                style_preview,
                palette,
                catalog,
                timecodes,
            )
        })
        .inner
    } else {
        show_active_dialog_inner(
            ui,
            active,
            host,
            settings,
            commands,
            style_preview,
            palette,
            catalog,
            timecodes,
        )
    };

    if let Some(DialogAction::OpenHelp(topic)) = out {
        host.open_help = Some(topic);
    }
    if host.open_help.is_some() {
        show_help_overlay_modal(ui.ctx(), host, palette, catalog);
    }
    out
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn show_active_dialog_inner(
    ui: &mut Ui,
    active: ActiveDialog,
    host: &mut DialogHostState,
    settings: &mut AppSettings,
    commands: &CommandRegistry,
    style_preview: Option<&dyn StylePreviewRenderer>,
    palette: &Palette,
    catalog: &Catalog,
    timecodes: Option<&Timecodes>,
) -> Option<DialogAction> {
    let enabled = ui.is_enabled();
    // Enter choosing a mode must not also apply it in the same frame.
    let resample_needs_choice =
        host.resample_extra.needs_aspect_choice || !host.resample_extra.can_apply_source_geometry();
    let (esc_or_enter, esc_pressed, enter_pressed) = if enabled {
        ui.input(|i| {
            let esc = i.key_pressed(egui::Key::Escape);
            let ent = i.key_pressed(egui::Key::Enter);
            (esc || ent, esc, ent)
        })
    } else {
        (false, false, false)
    };
    let popup_was_open = esc_or_enter && egui::Popup::is_any_open(ui.ctx());
    if host.modal_reveal_settled != Some(active) {
        let open_t = hud::eval_and_paint_modal_reveal(
            ui,
            ui.make_persistent_id(("w18_dlg_reveal", active)),
            palette,
        );
        if open_t >= 0.999 {
            host.modal_reveal_settled = Some(active);
        }
    }
    let mut out: Option<DialogAction> = None;

    match active {
        ActiveDialog::ShiftTimes => {
            host.sync_shift_times_video_state();
            let d = &mut host.models.shift_times;
            if host.shift_time_synced_cs != d.time_cs {
                host.shift_time_text = format_ass_time_ms(i64::from(d.time_cs) * 10);
                host.shift_time_synced_cs = d.time_cs;
            }
            let avail = ui.available_rect_before_wrap();
            let col_gap = 10.0_f32;
            let total_w = if avail.width().is_finite() {
                avail.width().max(420.0)
            } else {
                556.0
            };
            let col0_w = ((total_w - col_gap) * 0.41).clamp(225.0, 255.0);
            let col1_w = (total_w - col0_w - col_gap).max(160.0);
            let col_layout = egui::Layout::top_down(egui::Align::Min);

            let col0_left = avail.left();
            let mut col0 = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(egui::Rect::from_min_max(
                        egui::pos2(col0_left, avail.top()),
                        egui::pos2(col0_left + col0_w, avail.bottom()),
                    ))
                    .layout(col_layout),
            );
            // Left column: Shift by, Affect, Times (all stacked cleanly in Tier 2 Cyber-HUD cards)
            let by_hdr = catalog.get("dlg-shift-group-by").unwrap_or("Shift by");
            hud::cyber_card_tight(&mut col0, palette, by_hdr, |ui| {
                ui.horizontal(|ui| {
                    ui.radio_value(
                        &mut d.mode,
                        ShiftModeKind::Time,
                        catalog.get("dlg-shift-time").unwrap_or("Time:"),
                    );
                    let t_resp = show_ass_time_overwrite_edit(
                        ui,
                        &mut host.shift_time_text,
                        122.0,
                        "shift_times_time_input",
                        d.mode == ShiftModeKind::Time,
                        None,
                        (d.mode == ShiftModeKind::Time).then_some(ActiveDialog::ShiftTimes),
                    );
                    if t_resp.changed()
                        && let Some(ms) = parse_ass_time_ms(&host.shift_time_text)
                    {
                        let cs = u32::try_from(((ms.max(0) + 5) / 10).max(0)).unwrap_or(u32::MAX);
                        d.time_cs = cs;
                        host.shift_time_synced_cs = cs;
                    } else if t_resp.lost_focus() {
                        host.shift_time_text = format_ass_time_ms(i64::from(d.time_cs) * 10);
                        host.shift_time_synced_cs = d.time_cs;
                    }
                });
                ui.horizontal(|ui| {
                    ui.add_enabled_ui(host.video_loaded, |ui| {
                        ui.radio_value(
                            &mut d.mode,
                            ShiftModeKind::Frames,
                            catalog.get("dlg-shift-frames").unwrap_or("Frames:"),
                        );
                    });
                    let f_sz = Vec2::new(80.0, ui.spacing().interact_size.y);
                    let f_resp = ui
                        .add_enabled_ui(
                            host.video_loaded && d.mode == ShiftModeKind::Frames,
                            |ui| {
                                ui.add_sized(
                                    f_sz,
                                    egui::DragValue::new(&mut d.frames).range(0..=999_999),
                                )
                            },
                        )
                        .inner;
                    let frames_a11y = catalog
                        .get("dlg-shift-frames-a11y")
                        .unwrap_or("Shift frames");
                    f_resp.widget_info(|| {
                        labeled_drag_info(
                            host.video_loaded && d.mode == ShiftModeKind::Frames,
                            f64::from(d.frames),
                            frames_a11y,
                        )
                    });
                    if d.mode == ShiftModeKind::Frames && d.frames == 0 {
                        ui.label(
                            RichText::new(
                                catalog
                                    .get("dlg-shift-zero-frame-snap")
                                    .unwrap_or("0 = snap"),
                            )
                            .small()
                            .color(rgba(palette.text_secondary)),
                        );
                    }
                });
                ui.horizontal(|ui| {
                    ui.radio_value(
                        &mut d.direction,
                        ShiftDirectionKind::Forward,
                        catalog.get("dlg-shift-forward").unwrap_or("Forward"),
                    );
                    ui.radio_value(
                        &mut d.direction,
                        ShiftDirectionKind::Backward,
                        catalog.get("dlg-shift-backward").unwrap_or("Backward"),
                    );
                });
            });

            col0.add_space(4.0);
            let affect_hdr = catalog.get("dlg-shift-group-affect").unwrap_or("Affect");
            hud::cyber_card_tight(&mut col0, palette, affect_hdr, |ui| {
                ui.radio_value(
                    &mut d.affect,
                    ShiftAffectKind::All,
                    catalog.get("dlg-shift-affect-all").unwrap_or("All rows"),
                );
                ui.radio_value(
                    &mut d.affect,
                    ShiftAffectKind::Selected,
                    catalog
                        .get("dlg-shift-affect-selected")
                        .unwrap_or("Selected rows"),
                );
                ui.radio_value(
                    &mut d.affect,
                    ShiftAffectKind::SelectionOnward,
                    catalog
                        .get("dlg-shift-affect-onward")
                        .unwrap_or("Selection onward"),
                );
            });

            col0.add_space(4.0);
            let times_hdr = catalog.get("dlg-shift-group-times").unwrap_or("Times");
            hud::cyber_card_tight(&mut col0, palette, times_hdr, |ui| {
                ui.radio_value(
                    &mut d.target,
                    ShiftTargetKind::Both,
                    catalog
                        .get("dlg-shift-target-both")
                        .unwrap_or("Start and End times"),
                );
                ui.radio_value(
                    &mut d.target,
                    ShiftTargetKind::Start,
                    catalog
                        .get("dlg-shift-target-start")
                        .unwrap_or("Start times only"),
                );
                ui.radio_value(
                    &mut d.target,
                    ShiftTargetKind::End,
                    catalog
                        .get("dlg-shift-target-end")
                        .unwrap_or("End times only"),
                );
            });
            let col0_bottom = col0.min_rect().max.y;

            // Right column: Shift History stretching full height of left column + full-width Clear at bottom
            let col1_left = col0_left + col0_w + col_gap;
            let mut col1 = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(egui::Rect::from_min_max(
                        egui::pos2(col1_left, avail.top()),
                        egui::pos2(col1_left + col1_w, avail.bottom()),
                    ))
                    .layout(col_layout),
            );
            let hist_hdr = catalog
                .get("dlg-shift-group-history")
                .unwrap_or("Shift History");
            hud::cyber_card_tight(&mut col1, palette, hist_hdr, |ui| {
                let count_str = d.history.len().to_string();
                let mut hist_cnt = String::new();
                if !catalog.format_into(
                    "dlg-shift-history-entries",
                    &[("count", &count_str)],
                    &mut hist_cnt,
                ) {
                    hist_cnt = format!("History ({} entries)", d.history.len());
                }
                ui.label(RichText::new(hist_cnt).small());
                ui.add_space(2.0);
                let clear_h = ui.spacing().interact_size.y.max(24.0);
                let scroll_h =
                    (col0_bottom - ui.cursor().top() - 8.0 - 4.0 - clear_h - 8.0).max(96.0);
                let mut restore_idx: Option<usize> = None;
                hud::cyber_well(ui, palette, |ui| {
                    ui.set_min_height(scroll_h);
                    ScrollArea::vertical()
                        .id_salt("shift_times_history_scroll")
                        .auto_shrink([false, false])
                        .min_scrolled_height(scroll_h)
                        .max_height(scroll_h)
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            if d.history.is_empty() {
                                ui.label(
                                    RichText::new(
                                        catalog
                                            .get("dlg-shift-history-empty")
                                            .unwrap_or("No previous shifts recorded."),
                                    )
                                    .small()
                                    .weak(),
                                );
                            }
                            for (idx, entry) in d.history.iter().enumerate() {
                                let dir = match entry.direction {
                                    ShiftDirectionKind::Forward => "+",
                                    ShiftDirectionKind::Backward => "-",
                                };
                                let amt = match entry.mode {
                                    ShiftModeKind::Time => format_ass_time_ms(
                                        i64::from(entry.amount_cs_or_frames) * 10,
                                    ),
                                    ShiftModeKind::Frames => {
                                        format!("{} f", entry.amount_cs_or_frames)
                                    }
                                };
                                let target_s = match entry.target {
                                    ShiftTargetKind::Both => {
                                        catalog.get("dlg-shift-both").unwrap_or("Start & End")
                                    }
                                    ShiftTargetKind::Start => {
                                        catalog.get("dlg-shift-start-only").unwrap_or("Start only")
                                    }
                                    ShiftTargetKind::End => {
                                        catalog.get("dlg-shift-end-only").unwrap_or("End only")
                                    }
                                };
                                let aff_s = match entry.affect {
                                    ShiftAffectKind::All => {
                                        catalog.get("dlg-shift-affect-all").unwrap_or("All rows")
                                    }
                                    ShiftAffectKind::Selected => catalog
                                        .get("dlg-shift-affect-selected")
                                        .unwrap_or("Selected rows"),
                                    ShiftAffectKind::SelectionOnward => catalog
                                        .get("dlg-shift-affect-onward")
                                        .unwrap_or("Selection onward"),
                                };
                                let label = if entry.affect_detail.is_empty() {
                                    format!("{}: {dir}{amt}, {target_s}, {aff_s}", entry.filename)
                                } else {
                                    format!(
                                        "{}: {dir}{amt}, {target_s}, {aff_s} ({})",
                                        entry.filename, entry.affect_detail
                                    )
                                };
                                if ui
                                    .selectable_label(host.shift_history_sel == Some(idx), label)
                                    .clicked()
                                {
                                    restore_idx = Some(idx);
                                }
                            }
                        });
                });
                if let Some(idx) = restore_idx
                    && let Some(entry) = d.history.get(idx)
                {
                    host.shift_history_sel = Some(idx);
                    d.mode = entry.mode;
                    match entry.mode {
                        ShiftModeKind::Time => {
                            d.time_cs = entry.amount_cs_or_frames;
                            host.shift_time_text = format_ass_time_ms(i64::from(d.time_cs) * 10);
                            host.shift_time_synced_cs = d.time_cs;
                        }
                        ShiftModeKind::Frames => d.frames = entry.amount_cs_or_frames,
                    }
                    d.direction = entry.direction;
                    d.target = entry.target;
                    d.affect = entry.affect;
                }
                ui.add_space(4.0);
                let clr = catalog.get("dlg-shift-clear").unwrap_or("Clear");
                if ui
                    .add_enabled(
                        !d.history.is_empty(),
                        egui::Button::new(clr).min_size(Vec2::new(ui.available_width(), clear_h)),
                    )
                    .clicked()
                {
                    d.history.clear();
                    host.shift_history_sel = None;
                }
            });
            let col1_bottom = col1.min_rect().max.y;
            ui.advance_cursor_after_rect(egui::Rect::from_min_max(
                avail.min,
                egui::pos2(col1_left + col1_w, col0_bottom.max(col1_bottom)),
            ));
            ui.add_space(4.0);
            let help_lbl = catalog.get("btn-help").unwrap_or("Help");
            let ok_lbl = catalog.get("btn-ok").unwrap_or("OK");
            let cancel_lbl = catalog.get("btn-cancel").unwrap_or("Cancel");
            let [ok_c, canc_c, help_c] = ui_theme::dialog_footer_buttons(
                ui,
                [
                    (ok_lbl, true, true),
                    (cancel_lbl, true, false),
                    (help_lbl, true, false),
                ],
            );
            if help_c {
                out = Some(DialogAction::OpenHelp(HelpTopic::ShiftTimes));
            } else if ok_c {
                out = Some(DialogAction::ApplyShiftTimes);
            } else if canc_c {
                out = Some(DialogAction::Close);
            }
        }
        ActiveDialog::TimingPostProcessor => {
            if host.tpp_none_selected && host.tpp_selected_only {
                host.tpp_selected_only = false;
            }
            host.models
                .tpp
                .styles_filter
                .retain(|s| host.script_styles.iter().any(|cur| cur == s));
            TPP_UI_CACHE.with(|cell| {
                let mut cache = cell.borrow_mut();
                cache.sync(ui, catalog, &host.script_styles);
                let TppUiCache {
                    key: Some(sk),
                    data: Some(ref st),
                    ref mut drag_slots,
                    ref mut drag_accum,
                    ref mut editing_mask,
                    ref mut focus_edit_slot,
                    ref style_galleys,
                    ref mut col1_card_heights,
                    ref mut shapes_buf,
                    ..
                } = *cache
                else {
                    return;
                };
                let [s0, s1, s2, s3, s4, s5, s6] = drag_slots;
                let [a0, a1, a2, a3, a4, a5, a6] = drag_accum;
                let [h0, h1, h2, h3] = col1_card_heights;
                let epoch_gen = sk.epoch;
                let body_size_bits = sk.body_size_bits;
                let loc = catalog.locale();
                let d = &mut host.models.tpp;
                let a11y = cfg!(debug_assertions)
                    || ui.ctx().has_accesskit_node(egui::accesskit_root_id());
                let sec_col = rgba(palette.text_secondary);
                let text_col = ui.visuals().text_color();

                let avail = ui.available_rect_before_wrap();
                let col_gap = 8.0_f32;
                let total_w = if avail.width().is_finite() {
                    avail.width().max(420.0)
                } else {
                    644.0
                };
                let col0_w = if total_w >= 560.0 {
                    (total_w * 0.295).clamp(185.0, 200.0)
                } else {
                    (total_w * 0.34).max(145.0)
                };
                let col1_w = (total_w - col0_w - col_gap).max(220.0);
                let col_layout = egui::Layout::top_down(egui::Align::Min);
                let ppp = ui.ctx().pixels_per_point();
                let kf_avail = host.keyframes_loaded;
                let base_layout_sig = (u64::from(col1_w.to_bits()) << 32)
                    ^ u64::from(ppp.to_bits())
                    ^ epoch_gen.rotate_left(13)
                    ^ (u64::from(loc == Locale::Vi) << 7)
                    ^ u64::from(body_size_bits)
                    ^ (u64::from(kf_avail) << 9)
                    ^ u64::from(*editing_mask);

                // Render RIGHT column first to measure exact height for full-height left style box.
                let col0_left = avail.left();
                let col1_left = col0_left + col0_w + col_gap;
                let mut col1 = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(egui::Rect::from_min_max(
                            egui::pos2(col1_left + 8.0, avail.top()),
                            egui::pos2(col1_left + col1_w - 8.0, avail.bottom()),
                        ))
                        .layout(col_layout),
                );

                // 1. Options
                let (_, ()) = hud::fast_inline_cyber_card_cached(
                    &mut col1,
                    ppp,
                    palette,
                    col1_left,
                    col1_w,
                    &st.group_options,
                    a11y,
                    shapes_buf,
                    h0,
                    base_layout_sig ^ 1,
                    |ui| {
                        fast_checkbox_pair_or_stack(
                            ui,
                            !host.tpp_none_selected,
                            &mut host.tpp_selected_only,
                            &st.chk_selected_only,
                            true,
                            &mut d.skip_comments,
                            &st.chk_skip_comments,
                            a11y,
                        );
                        fast_checkbox_enabled_a11y(
                            ui,
                            true,
                            &mut d.prevent_overlap,
                            &st.chk_prevent_overlap,
                            a11y,
                        );
                    },
                );

                col1.add_space(4.0);
                // 2. Lead-in / Lead-out
                let lead_sig = base_layout_sig
                    ^ 2
                    ^ (u64::from(d.lead_in_ms).rotate_left(17))
                    ^ (u64::from(d.lead_out_ms).rotate_left(31));
                let (_, ()) = hud::fast_inline_cyber_card_cached(
                    &mut col1,
                    ppp,
                    palette,
                    col1_left,
                    col1_w,
                    &st.group_lead,
                    a11y,
                    shapes_buf,
                    h1,
                    lead_sig,
                    |ui| {
                        fast_checkbox_drag_pair_or_stack(
                            ui,
                            epoch_gen,
                            loc,
                            body_size_bits,
                            editing_mask,
                            focus_edit_slot,
                            &mut d.enable_lead_in,
                            &st.chk_lead_in,
                            s0,
                            a0,
                            &mut d.lead_in_ms,
                            st.lead_in_a11y,
                            &mut d.enable_lead_out,
                            &st.chk_lead_out,
                            s1,
                            a1,
                            &mut d.lead_out_ms,
                            st.lead_out_a11y,
                            a11y,
                        );
                    },
                );

                col1.add_space(4.0);
                // 3. Make adjacent subtitles continuous
                let (_, ()) = hud::fast_inline_cyber_card_cached(
                    &mut col1,
                    ppp,
                    palette,
                    col1_left,
                    col1_w,
                    &st.group_adjacent,
                    a11y,
                    shapes_buf,
                    h2,
                    base_layout_sig ^ 3,
                    |ui| {
                        fast_enable_labeled_drag_row(
                            ui,
                            &mut d.enable_adjacent,
                            &st.chk_enable,
                            &st.adj_max_gap_lbl,
                            s2,
                            a2,
                            editing_mask,
                            focus_edit_slot,
                            2,
                            epoch_gen,
                            loc,
                            body_size_bits,
                            &mut d.adjacent_threshold_ms,
                            st.adj_thr_lbl,
                            text_col,
                            a11y,
                        );
                        fast_bias_row_aegisub(
                            ui,
                            d.enable_adjacent,
                            &mut d.adjacent_bias,
                            &st.adj_bias_prefix,
                            &st.adj_bias_start,
                            &st.adj_bias_end,
                            st.adj_bias_lbl,
                            text_col,
                            a11y,
                        );
                    },
                );

                col1.add_space(4.0);
                // 4. Keyframe snapping
                let (kf_outer, ()) = hud::fast_inline_cyber_card_cached(
                    &mut col1,
                    ppp,
                    palette,
                    col1_left,
                    col1_w,
                    &st.group_keyframes,
                    a11y,
                    shapes_buf,
                    h3,
                    base_layout_sig ^ 4,
                    |ui| {
                        let enable_sz = fast_checkbox_size(ui, &st.chk_enable);
                        let hint_sz = st.keyframes_missing_hint.size();
                        if !kf_avail && enable_sz.x + 12.0 + hint_sz.x <= ui.available_width() {
                            let row_h = enable_sz.y.max(hint_sz.y);
                            let (_, row_rect) =
                                ui.allocate_space(Vec2::new(enable_sz.x + 12.0 + hint_sz.x, row_h));
                            let chk_rect = egui::Rect::from_min_size(
                                egui::pos2(row_rect.min.x, row_rect.center().y - enable_sz.y * 0.5),
                                enable_sz,
                            );
                            let hint_rect = egui::Rect::from_min_size(
                                egui::pos2(
                                    chk_rect.max.x + 12.0,
                                    row_rect.center().y - hint_sz.y * 0.5,
                                ),
                                hint_sz,
                            );
                            fast_checkbox_in_rect(
                                ui,
                                chk_rect,
                                ui.auto_id_with("kf_enable"),
                                false,
                                &mut d.enable_keyframes,
                                &st.chk_enable,
                                a11y,
                            );
                            if a11y {
                                ui.interact(hint_rect, ui.auto_id_with("kf_hint"), Sense::hover())
                                    .widget_info(|| {
                                        WidgetInfo::labeled(
                                            Role::Label,
                                            ui.is_enabled(),
                                            st.keyframes_missing_hint.text(),
                                        )
                                    });
                            }
                            if ui.is_rect_visible(hint_rect) {
                                ui.painter().galley(
                                    hint_rect.min,
                                    Arc::clone(&st.keyframes_missing_hint),
                                    sec_col,
                                );
                            }
                        } else {
                            fast_checkbox_enabled_a11y(
                                ui,
                                kf_avail,
                                &mut d.enable_keyframes,
                                &st.chk_enable,
                                a11y,
                            );
                            if !kf_avail {
                                fast_galley_label_a11y(
                                    ui,
                                    &st.keyframes_missing_hint,
                                    sec_col,
                                    a11y,
                                );
                            }
                        }

                        let kf_active = kf_avail && d.enable_keyframes;
                        let left_lbl_col_w = st
                            .kf_start_before_lbl
                            .size()
                            .x
                            .max(st.kf_end_before_lbl.size().x);
                        let right_lbl_col_w = st
                            .kf_start_after_lbl
                            .size()
                            .x
                            .max(st.kf_end_after_lbl.size().x);
                        fast_kf_grid_pair_row(
                            ui,
                            kf_active,
                            epoch_gen,
                            loc,
                            body_size_bits,
                            editing_mask,
                            focus_edit_slot,
                            left_lbl_col_w,
                            right_lbl_col_w,
                            &st.kf_start_before_lbl,
                            s3,
                            a3,
                            3,
                            &mut d.kf_start_before_ms,
                            st.kf_start_prev_a11y,
                            &st.kf_start_after_lbl,
                            s4,
                            a4,
                            4,
                            &mut d.kf_start_after_ms,
                            st.kf_start_next_a11y,
                            text_col,
                            a11y,
                        );
                        fast_kf_grid_pair_row(
                            ui,
                            kf_active,
                            epoch_gen,
                            loc,
                            body_size_bits,
                            editing_mask,
                            focus_edit_slot,
                            left_lbl_col_w,
                            right_lbl_col_w,
                            &st.kf_end_before_lbl,
                            s5,
                            a5,
                            5,
                            &mut d.kf_end_before_ms,
                            st.kf_end_prev_a11y,
                            &st.kf_end_after_lbl,
                            s6,
                            a6,
                            6,
                            &mut d.kf_end_after_ms,
                            st.kf_end_next_a11y,
                            text_col,
                            a11y,
                        );
                    },
                );
                let col1_bottom = kf_outer.bottom();

                // Render LEFT column ("Apply to styles") matching exact full height of right column.
                let col0_bottom = col1_bottom.max(avail.top() + 260.0);
                let col0_outer = ui_theme::snap_rect_px(
                    egui::Rect::from_min_max(
                        egui::pos2(col0_left, avail.top()),
                        egui::pos2(col0_left + col0_w, col0_bottom),
                    ),
                    ppp,
                );
                let inner_left = col0_left + 8.0;
                let inner_right = col0_left + col0_w - 8.0;
                let inner_w = (inner_right - inner_left).max(80.0);
                let header_h = (st.group_styles.size().y.clamp(12.0, 28.0) + 6.0).ceil();
                let title_pad = 5.0 + header_h + 3.0;
                let hdr_rect = egui::Rect::from_min_max(
                    egui::pos2(inner_left, avail.top() + 5.0),
                    egui::pos2(inner_right, avail.top() + 5.0 + header_h),
                );
                let btn_h = ui.spacing().interact_size.y.max(24.0);
                let btn_y = col0_bottom - 8.0 - btn_h;
                let list_top = avail.top() + title_pad;
                let list_bottom = (btn_y - 6.0).max(list_top + 48.0);
                let list_rect = ui_theme::snap_rect_px(
                    egui::Rect::from_min_max(
                        egui::pos2(inner_left, list_top),
                        egui::pos2(inner_right, list_bottom),
                    ),
                    ppp,
                );
                let (list_fill, list_stroke) = {
                    let visuals = ui.visuals();
                    (
                        visuals.extreme_bg_color,
                        visuals.widgets.noninteractive.bg_stroke,
                    )
                };
                let one_px = 1.0 / ppp.clamp(0.5, 16.0);
                shapes_buf.clear();
                shapes_buf.push(egui::Shape::Rect(egui::epaint::RectShape::new(
                    col0_outer,
                    egui::CornerRadius::same(4),
                    rgba(palette.elevated_card_bg),
                    Stroke::new(one_px, rgba(palette.border)),
                    egui::StrokeKind::Inside,
                )));
                ui_theme::push_cyber_elevation_edges_ppp(
                    shapes_buf, col0_outer, ppp, palette, 2, 4.0,
                );
                let hdr_pushed = ui_theme::push_cyber_section_header_in_rect(
                    shapes_buf,
                    ui,
                    hdr_rect,
                    ppp,
                    palette,
                    &st.group_styles,
                    a11y,
                );
                shapes_buf.push(egui::Shape::Rect(egui::epaint::RectShape::new(
                    list_rect,
                    egui::CornerRadius::same(3),
                    list_fill,
                    list_stroke,
                    egui::StrokeKind::Inside,
                )));
                ui_theme::push_cyber_elevation_edges_ppp(
                    shapes_buf, list_rect, ppp, palette, 0, 3.0,
                );
                ui.painter().extend(shapes_buf.drain(..));
                if !hdr_pushed {
                    ui_theme::fast_paint_cyber_section_header_in_rect(
                        ui,
                        hdr_rect,
                        ppp,
                        palette,
                        &st.group_styles,
                        a11y,
                    );
                }

                let row_h = ui.spacing().interact_size.y.max(18.0);
                let list_inner = list_rect.shrink(4.0);
                let needed_h = style_galleys.len() as f32 * row_h;
                if needed_h <= list_inner.height() + 0.5 {
                    let mut y = list_inner.min.y;
                    for (idx, (style_name, style_galley)) in style_galleys.iter().enumerate() {
                        let mut checked = !host.tpp_styles_none
                            && (d.styles_filter.is_empty()
                                || d.styles_filter.iter().any(|s| s == style_name));
                        let sz = fast_checkbox_size(ui, style_galley);
                        let row_rect = egui::Rect::from_min_size(
                            egui::pos2(list_inner.min.x, y),
                            Vec2::new(sz.x.min(list_inner.width()), row_h),
                        );
                        let id = ui.auto_id_with(("tpp_st_row", idx));
                        if fast_checkbox_in_rect(
                            ui,
                            row_rect,
                            id,
                            true,
                            &mut checked,
                            style_galley,
                            a11y,
                        ) {
                            toggle_tpp_style(
                                &mut host.tpp_styles_none,
                                &mut d.styles_filter,
                                style_galleys,
                                style_name,
                                checked,
                            );
                        }
                        y += row_h;
                    }
                } else {
                    let mut list_ui = ui.new_child(
                        egui::UiBuilder::new()
                            .max_rect(list_inner)
                            .layout(col_layout),
                    );
                    ScrollArea::vertical()
                        .id_salt("tpp_styles_scroll")
                        .min_scrolled_height(list_inner.height())
                        .max_height(list_inner.height())
                        .show(&mut list_ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            for (style_name, style_galley) in style_galleys {
                                let mut checked = !host.tpp_styles_none
                                    && (d.styles_filter.is_empty()
                                        || d.styles_filter.iter().any(|s| s == style_name));
                                if fast_checkbox_enabled_a11y(
                                    ui,
                                    true,
                                    &mut checked,
                                    style_galley,
                                    a11y,
                                ) {
                                    toggle_tpp_style(
                                        &mut host.tpp_styles_none,
                                        &mut d.styles_filter,
                                        style_galleys,
                                        style_name,
                                        checked,
                                    );
                                }
                            }
                        });
                }

                // Bottom "All" and "None" buttons inside Apply to styles
                let btn_gap = 6.0_f32;
                let btn_w = ((inner_w - btn_gap) * 0.5).max(40.0);
                let all_rect = egui::Rect::from_min_size(
                    egui::pos2(inner_left, btn_y),
                    Vec2::new(btn_w, btn_h),
                );
                let none_rect = egui::Rect::from_min_size(
                    egui::pos2(inner_left + btn_w + btn_gap, btn_y),
                    Vec2::new(btn_w, btn_h),
                );
                if fast_tpp_button_in_rect(
                    ui,
                    all_rect,
                    ui.auto_id_with("tpp_styles_all"),
                    &st.btn_styles_all,
                    a11y,
                ) {
                    host.tpp_styles_none = false;
                    d.styles_filter.clear();
                }
                if fast_tpp_button_in_rect(
                    ui,
                    none_rect,
                    ui.auto_id_with("tpp_styles_none"),
                    &st.btn_styles_none,
                    a11y,
                ) {
                    host.tpp_styles_none = true;
                    d.styles_filter.clear();
                }

                let used_bottom = col0_bottom.max(col1_bottom);
                let used_right = col1_left + col1_w;
                ui.advance_cursor_after_rect(egui::Rect::from_min_max(
                    avail.min,
                    egui::pos2(used_right, used_bottom),
                ));

                ui.add_space(4.0);
                let [ok_clicked, cancel_clicked, help_clicked] =
                    ui_theme::fast_dialog_footer_buttons_a11y(
                        ui,
                        a11y,
                        [
                            (&st.btn_ok, true, true),
                            (&st.btn_cancel, true, false),
                            (&st.btn_help, true, false),
                        ],
                    );
                if help_clicked {
                    out = Some(DialogAction::OpenHelp(HelpTopic::Tpp));
                } else if ok_clicked {
                    out = Some(DialogAction::ApplyTpp);
                } else if cancel_clicked {
                    out = Some(DialogAction::Close);
                }
            });
        }
        ActiveDialog::KanjiTimer => {
            match kanji_timer::show_kanji_timer_dialog(ui, &mut host.kanji_timer, palette, catalog)
            {
                KanjiTimerUiResult::None => {}
                KanjiTimerUiResult::ApplyAndClose => out = Some(DialogAction::ApplyKanjiTimer),
                KanjiTimerUiResult::Cancel => out = Some(DialogAction::Close),
            }
        }
        ActiveDialog::Find => {
            out = assistants::show_find_or_replace_dialog(ui, host, palette, catalog, false);
        }
        ActiveDialog::FindReplace => {
            out = assistants::show_find_or_replace_dialog(ui, host, palette, catalog, true);
        }
        ActiveDialog::SelectLines => {
            out = tools_dialogs::show_select_lines_dialog(ui, host, palette, catalog);
        }
        ActiveDialog::TransformFramerate => {
            out = tools_dialogs::show_transform_framerate_dialog(ui, host, palette, catalog);
        }
        ActiveDialog::FrameCheck => {
            out = tools_dialogs::show_frame_check_dialog(ui, host, palette, catalog);
        }
        ActiveDialog::UpdateChecker => {
            out = tools_dialogs::show_update_checker_dialog(ui, host, palette, catalog);
        }
        ActiveDialog::Resample => {
            if host.resample_snapshot.is_none() {
                host.snapshot_resample_on_open();
            }
            out = assistants::show_resample_dialog(ui, host, palette, catalog);
        }
        ActiveDialog::StylingAssistant => {
            out = assistants::show_styling_assistant_dialog(ui, host, palette, catalog);
        }
        ActiveDialog::TranslationAssistant => {
            out = assistants::show_translation_assistant_dialog(ui, host, palette, catalog);
        }
        ActiveDialog::StyleEditor => {
            let st = &mut host.style_editor;
            ui.horizontal(|ui| {
                let lbl = ui.label(catalog.get("dlg-style-ed-name").unwrap_or("Style name:"));
                let resp = ui.text_edit_singleline(&mut st.name).labelled_by(lbl.id);
                focus_first_on_open(ui, ActiveDialog::StyleEditor, &resp);
            });
            ui.add_space(4.0);
            hud::cyber_card_tight(
                ui,
                palette,
                catalog.get("dlg-style-ed-font-group").unwrap_or("Font"),
                |ui| {
                    ui.horizontal(|ui| {
                        let fam_lbl =
                            ui.label(catalog.get("dlg-style-ed-family").unwrap_or("Family:"));
                        ui.text_edit_singleline(&mut st.font_name)
                            .labelled_by(fam_lbl.id);
                        let sz_lbl = ui.label(catalog.get("dlg-style-ed-size").unwrap_or("Size:"));
                        ui.add(egui::DragValue::new(&mut st.font_size).range(4.0..=300.0))
                            .labelled_by(sz_lbl.id);
                    });
                    ui.horizontal(|ui| {
                        ui.checkbox(
                            &mut st.bold,
                            catalog.get("dlg-style-ed-bold").unwrap_or("Bold"),
                        );
                        ui.checkbox(
                            &mut st.italic,
                            catalog.get("dlg-style-ed-italic").unwrap_or("Italic"),
                        );
                        ui.checkbox(
                            &mut st.underline,
                            catalog.get("dlg-style-ed-underline").unwrap_or("Underline"),
                        );
                        ui.checkbox(
                            &mut st.strikeout,
                            catalog.get("dlg-style-ed-strikeout").unwrap_or("Strikeout"),
                        );
                    });
                },
            );

            ui.add_space(4.0);
            let border = rgba(palette.border);
            ui.columns(2, |cols| {
                hud::cyber_card_tight(
                    &mut cols[0],
                    palette,
                    catalog
                        .get("dlg-style-ed-colors-group")
                        .unwrap_or("Colours & Alpha"),
                    |ui| {
                        color_swatch_row(
                            ui,
                            catalog
                                .get("dlg-style-ed-col-primary")
                                .unwrap_or("Primary:  "),
                            &mut st.primary_color,
                            border,
                            catalog,
                        );
                        color_swatch_row(
                            ui,
                            catalog
                                .get("dlg-style-ed-col-secondary")
                                .unwrap_or("Secondary:"),
                            &mut st.secondary_color,
                            border,
                            catalog,
                        );
                        color_swatch_row(
                            ui,
                            catalog
                                .get("dlg-style-ed-col-outline")
                                .unwrap_or("Outline:  "),
                            &mut st.outline_color,
                            border,
                            catalog,
                        );
                        color_swatch_row(
                            ui,
                            catalog
                                .get("dlg-style-ed-col-shadow")
                                .unwrap_or("Shadow:   "),
                            &mut st.shadow_color,
                            border,
                            catalog,
                        );
                    },
                );

                hud::cyber_card_tight(
                    &mut cols[1],
                    palette,
                    catalog
                        .get("dlg-style-ed-align-group")
                        .unwrap_or("Alignment (\\an)"),
                    |ui| {
                        for row in [[7u8, 8, 9], [4, 5, 6], [1, 2, 3]] {
                            ui.horizontal(|ui| {
                                for an in row {
                                    ui.radio_value(&mut st.alignment, an, format!("{an}"));
                                }
                            });
                        }
                        ui.separator();
                        ui.horizontal(|ui| {
                            let left_prefix = catalog.get("dlg-style-ed-margin-l").unwrap_or("L: ");
                            let right_prefix =
                                catalog.get("dlg-style-ed-margin-r").unwrap_or("R: ");
                            let vert_prefix = catalog.get("dlg-style-ed-margin-v").unwrap_or("V: ");
                            let ml =
                                ui.add(egui::DragValue::new(&mut st.margin_l).prefix(left_prefix));
                            ml.widget_info(|| {
                                labeled_drag_info(
                                    ui.is_enabled(),
                                    f64::from(st.margin_l),
                                    catalog
                                        .get("dlg-style-ed-margin-l-a11y")
                                        .unwrap_or("Margin Left"),
                                )
                            });
                            let mr =
                                ui.add(egui::DragValue::new(&mut st.margin_r).prefix(right_prefix));
                            mr.widget_info(|| {
                                labeled_drag_info(
                                    ui.is_enabled(),
                                    f64::from(st.margin_r),
                                    catalog
                                        .get("dlg-style-ed-margin-r-a11y")
                                        .unwrap_or("Margin Right"),
                                )
                            });
                            let mv =
                                ui.add(egui::DragValue::new(&mut st.margin_v).prefix(vert_prefix));
                            mv.widget_info(|| {
                                labeled_drag_info(
                                    ui.is_enabled(),
                                    f64::from(st.margin_v),
                                    catalog
                                        .get("dlg-style-ed-margin-v-a11y")
                                        .unwrap_or("Margin Vertical"),
                                )
                            });
                        });
                    },
                );
            });

            ui.add_space(4.0);
            hud::cyber_card_tight(
                ui,
                palette,
                catalog
                    .get("dlg-style-ed-outline-group")
                    .unwrap_or("Outline, Shadow & Transform"),
                |ui| {
                    ui.horizontal(|ui| {
                        let ol = ui.add(
                            egui::DragValue::new(&mut st.outline)
                                .prefix(
                                    catalog
                                        .get("dlg-style-ed-outline-lbl")
                                        .unwrap_or("Outline: "),
                                )
                                .speed(0.1)
                                .range(0.0..=20.0),
                        );
                        ol.widget_info(|| {
                            labeled_drag_info(
                                ui.is_enabled(),
                                f64::from(st.outline),
                                catalog
                                    .get("dlg-style-ed-outline-a11y")
                                    .unwrap_or("Outline width"),
                            )
                        });
                        let sh = ui.add(
                            egui::DragValue::new(&mut st.shadow)
                                .prefix(
                                    catalog.get("dlg-style-ed-shadow-lbl").unwrap_or("Shadow: "),
                                )
                                .speed(0.1)
                                .range(0.0..=20.0),
                        );
                        sh.widget_info(|| {
                            labeled_drag_info(
                                ui.is_enabled(),
                                f64::from(st.shadow),
                                catalog
                                    .get("dlg-style-ed-shadow-a11y")
                                    .unwrap_or("Shadow depth"),
                            )
                        });
                        ui.checkbox(
                            &mut st.opaque_box,
                            catalog
                                .get("dlg-style-ed-opaque-box")
                                .unwrap_or("Opaque box"),
                        );
                    });
                    ui.horizontal(|ui| {
                        let sx = ui.add(
                            egui::DragValue::new(&mut st.scale_x)
                                .prefix(catalog.get("dlg-style-ed-scale-x").unwrap_or("Scale X%: "))
                                .range(1.0..=1000.0),
                        );
                        sx.widget_info(|| {
                            labeled_drag_info(
                                ui.is_enabled(),
                                f64::from(st.scale_x),
                                catalog
                                    .get("dlg-style-ed-scale-x-a11y")
                                    .unwrap_or("Scale X percent"),
                            )
                        });
                        let sy = ui.add(
                            egui::DragValue::new(&mut st.scale_y)
                                .prefix(catalog.get("dlg-style-ed-scale-y").unwrap_or("Scale Y%: "))
                                .range(1.0..=1000.0),
                        );
                        sy.widget_info(|| {
                            labeled_drag_info(
                                ui.is_enabled(),
                                f64::from(st.scale_y),
                                catalog
                                    .get("dlg-style-ed-scale-y-a11y")
                                    .unwrap_or("Scale Y percent"),
                            )
                        });
                        let rot = ui.add(
                            egui::DragValue::new(&mut st.rotation)
                                .prefix(catalog.get("dlg-style-ed-angle").unwrap_or("Rot: "))
                                .range(-360.0..=360.0),
                        );
                        rot.widget_info(|| {
                            labeled_drag_info(
                                ui.is_enabled(),
                                f64::from(st.rotation),
                                catalog
                                    .get("dlg-style-ed-angle-a11y")
                                    .unwrap_or("Rotation angle"),
                            )
                        });
                        let sp = ui.add(
                            egui::DragValue::new(&mut st.spacing)
                                .prefix(catalog.get("dlg-style-ed-spacing").unwrap_or("Spacing: "))
                                .speed(0.1),
                        );
                        sp.widget_info(|| {
                            labeled_drag_info(
                                ui.is_enabled(),
                                f64::from(st.spacing),
                                catalog
                                    .get("dlg-style-ed-spacing-a11y")
                                    .unwrap_or("Letter spacing"),
                            )
                        });
                    });
                },
            );

            ui.add_space(4.0);
            // Live style preview box
            hud::cyber_card_tight(
                ui,
                palette,
                catalog.get("dlg-style-ed-preview").unwrap_or("Preview"),
                |ui| {
                    ui.horizontal(|ui| {
                        let lbl = ui.label(catalog.get("dlg-style-ed-sample").unwrap_or("Sample:"));
                        ui.text_edit_singleline(&mut st.sample_text)
                            .labelled_by(lbl.id);
                    });
                    let preview_txt = style_preview.map_or_else(
                        || {
                            format!(
                                "{}  [{} {}pt, \\an{}, bord {:.1}, shad {:.1}]",
                                st.sample_text,
                                st.font_name,
                                st.font_size,
                                st.alignment,
                                st.outline,
                                st.shadow
                            )
                        },
                        |r| r.preview_label(&st.name, &st.sample_text),
                    );
                    let fg = Color32::from_rgb(
                        st.primary_color[0],
                        st.primary_color[1],
                        st.primary_color[2],
                    );
                    let well_resp = egui::Frame::new()
                        .fill(rgba(palette.audio_bg))
                        .stroke(Stroke::new(1.0, border))
                        .corner_radius(egui::CornerRadius::same(3))
                        .inner_margin(egui::Margin::same(6))
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            ui.colored_label(fg, preview_txt);
                        });
                    ui_theme::paint_cyber_elevation_edges(
                        ui.painter(),
                        ui_theme::snap_rect_px(
                            well_resp.response.rect,
                            ui.ctx().pixels_per_point(),
                        ),
                        palette,
                        0,
                        3.0,
                    );
                },
            );

            let name_valid = !st.name.trim().is_empty();
            reserved_status_slot(ui, 18.0, |ui| {
                if !name_valid {
                    ui.colored_label(
                        rgba(palette.error),
                        catalog
                            .get("dlg-style-ed-invalid-name")
                            .unwrap_or("Style name cannot be empty."),
                    );
                }
            });
            let ok_lbl = catalog.get("btn-ok").unwrap_or("OK");
            let apply_lbl = catalog.get("btn-apply").unwrap_or("Apply");
            let cancel_lbl = catalog.get("btn-cancel").unwrap_or("Cancel");
            let [ok_c, apply_c, canc_c] = ui_theme::dialog_footer_buttons(
                ui,
                [
                    (ok_lbl, name_valid, true),
                    (apply_lbl, name_valid, false),
                    (cancel_lbl, true, false),
                ],
            );
            if ok_c || apply_c {
                out = Some(DialogAction::ApplyStyleEditor);
            } else if canc_c {
                out = Some(DialogAction::Close);
            }
        }
        ActiveDialog::Properties => {
            out = show_properties_dialog(
                ui,
                &mut host.models.properties,
                &mut host.properties_extra,
                palette,
                catalog,
            );
        }
        ActiveDialog::JumpTo => {
            ui.set_min_width(310.0);
            if !host.jump_to_was_open
                || host.models.jump_to.frame != host.jump_to_synced_frame
                || host.models.jump_to.time_ms != host.jump_to_synced_ms
            {
                host.reset_jump_to_buffers_for(timecodes);
                host.jump_to_was_open = true;
            }
            let d = &mut host.models.jump_to;

            let mut parse_invalid = false;
            hud::cyber_card(
                ui,
                palette,
                catalog.get("dlg-jump-title").unwrap_or("Jump To"),
                |ui| {
                    egui::Grid::new("jump_to_grid")
                        .num_columns(2)
                        .spacing([10.0, 6.0])
                        .show(ui, |ui| {
                            let fr_lbl =
                                ui.label(catalog.get("dlg-jump-frame").unwrap_or("Frame:"));
                            let fr_resp = ui
                                .add(
                                    egui::TextEdit::singleline(&mut host.jump_to_frame_text)
                                        .desired_width(150.0),
                                )
                                .labelled_by(fr_lbl.id);
                            focus_first_on_open(ui, ActiveDialog::JumpTo, &fr_resp);
                            let fr_trimmed = host.jump_to_frame_text.trim();
                            if let Ok(parsed_frame) = fr_trimmed.parse::<u32>() {
                                if fr_resp.changed() {
                                    d.mode = JumpToMode::Frame;
                                    d.frame = parsed_frame;
                                    d.time_ms =
                                        jump_to_ms(parsed_frame, timecodes, host.jump_to_fps);
                                    host.jump_to_time_text = format_ass_time_ms(d.time_ms);
                                    host.jump_to_synced_frame = d.frame;
                                    host.jump_to_synced_ms = d.time_ms;
                                }
                            } else {
                                parse_invalid = true;
                            }
                            ui.end_row();

                            let tm_lbl = ui.label(catalog.get("dlg-jump-time").unwrap_or("Time:"));
                            let tm_resp = show_ass_time_overwrite_edit(
                                ui,
                                &mut host.jump_to_time_text,
                                150.0,
                                "jump_to_time_input",
                                true,
                                Some(tm_lbl.id),
                                None,
                            );
                            if let Some(parsed_ms) = parse_ass_time_ms(&host.jump_to_time_text) {
                                if tm_resp.changed() {
                                    d.mode = JumpToMode::Time;
                                    d.time_ms = parsed_ms;
                                    d.frame = jump_to_frame(
                                        parsed_ms,
                                        timecodes,
                                        host.jump_to_fps,
                                        d.total_frames,
                                    );
                                    host.jump_to_frame_text = d.frame.to_string();
                                    host.jump_to_synced_frame = d.frame;
                                    host.jump_to_synced_ms = d.time_ms;
                                }
                            } else {
                                parse_invalid = true;
                            }
                            ui.end_row();
                        });
                },
            );

            let valid = !parse_invalid && d.validate().is_ok();
            let err_msg = if parse_invalid {
                Some(
                    catalog
                        .get("dlg-jump-invalid")
                        .unwrap_or("Enter a valid frame number or h:mm:ss.cc time.")
                        .to_owned(),
                )
            } else {
                d.validate().err().map(|e| e.to_string())
            };
            let max_frame_opt = (d.total_frames > 0).then(|| d.total_frames.saturating_sub(1));
            reserved_status_slot(ui, 40.0, |ui| {
                if let Some(msg) = err_msg {
                    ui.colored_label(rgba(palette.error), msg);
                } else if let Some(max_frame) = max_frame_opt {
                    let max_s = max_frame.to_string();
                    let mut hint = String::new();
                    if !catalog.format_into(
                        "dlg-jump-range-hint",
                        &[("max_frame", max_s.as_str())],
                        &mut hint,
                    ) {
                        use std::fmt::Write as _;
                        let _ = write!(hint, "Range: 0 \u{2013} {max_frame}");
                    }
                    ui.colored_label(rgba(palette.text_secondary), hint);
                }
            });
            let ok_lbl = catalog.get("btn-ok").unwrap_or("OK");
            let cancel_lbl = catalog.get("btn-cancel").unwrap_or("Cancel");
            let [ok_c, canc_c] = ui_theme::dialog_footer_buttons(
                ui,
                [(ok_lbl, valid, true), (cancel_lbl, true, false)],
            );
            if ok_c {
                out = Some(DialogAction::ApplyJumpTo);
            } else if canc_c {
                out = Some(DialogAction::Close);
            }
        }
        ActiveDialog::Hotkeys => {
            hud::cyber_card(
                ui,
                palette,
                catalog.get("dlg-hotkeys-title").unwrap_or("Hotkeys Editor"),
                |ui| {
                    let conflicts = commands.conflicts();
                    if conflicts.is_empty() {
                        ui.label(
                            catalog
                                .get("dlg-hotkeys-no-conflicts")
                                .unwrap_or("No hotkey conflicts detected."),
                        );
                    } else {
                        let cnt = conflicts.len().to_string();
                        let mut msg = String::new();
                        if !catalog.format_into(
                            "dlg-hotkeys-conflicts",
                            &[("count", &cnt)],
                            &mut msg,
                        ) {
                            msg = format!("{cnt} conflict(s) detected");
                        }
                        ui.colored_label(rgba(palette.warning), msg);
                    }
                    ui.add_space(4.0);
                    hud::cyber_well(ui, palette, |ui| {
                        ScrollArea::vertical().max_height(240.0).show(ui, |ui| {
                            for cmd in commands::COMMANDS.iter().take(40) {
                                ui.horizontal(|ui| {
                                    ui.monospace(cmd.id);
                                });
                            }
                        });
                    });
                },
            );
            let close_lbl = catalog.get("btn-close").unwrap_or("Close");
            if ui_theme::dialog_footer_buttons(ui, [(close_lbl, true, true)])[0] {
                out = Some(DialogAction::Close);
            }
        }
        ActiveDialog::CrashRecovery => {
            if host.recovery_files.is_empty() {
                host.recovery_selected_idx = 0;
            } else if host.recovery_selected_idx >= host.recovery_files.len() {
                host.recovery_selected_idx = host.recovery_files.len() - 1;
            }
            if ui.is_enabled()
                && !ui.ctx().egui_wants_keyboard_input()
                && !host.recovery_files.is_empty()
            {
                if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp)) {
                    host.recovery_selected_idx = host.recovery_selected_idx.saturating_sub(1);
                } else if ui
                    .input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown))
                {
                    host.recovery_selected_idx =
                        (host.recovery_selected_idx + 1).min(host.recovery_files.len() - 1);
                }
            }
            hud::cyber_card(ui, palette, "", |ui| {
                ui.label(
                    catalog
                        .get("dlg-recovery-found")
                        .unwrap_or("Unsaved recovery snapshots were found:"),
                );
                ui.add_space(4.0);
                hud::cyber_well(ui, palette, |ui| {
                    let well_w = ui.available_width();
                    ui.set_min_size(Vec2::new(well_w, 92.0));
                    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                    let max_chars = ((well_w.max(0.0) / 7.5).floor() as usize).clamp(52, 84);
                    ScrollArea::vertical()
                        .id_salt("crash_recovery_scroll")
                        .max_height(140.0)
                        .show(ui, |ui| {
                            ui.vertical(|ui| {
                                if host.recovery_files.is_empty() {
                                    ui.colored_label(
                                        rgba(palette.text_secondary),
                                        catalog
                                            .get("recovery-empty")
                                            .unwrap_or("No recoverable autosaves found."),
                                    );
                                } else {
                                    for (idx, f) in host.recovery_files.iter().enumerate() {
                                        let selected = host.recovery_selected_idx == idx;
                                        let display = middle_elide_recovery_entry(f, max_chars);
                                        let resp = ui
                                            .selectable_label(
                                                selected,
                                                RichText::new(display.as_ref()).monospace(),
                                            )
                                            .on_hover_text(f);
                                        if resp.clicked() {
                                            host.recovery_selected_idx = idx;
                                        }
                                        if resp.double_clicked() {
                                            host.recovery_selected_idx = idx;
                                            out = Some(DialogAction::RecoverCrashFiles);
                                        }
                                    }
                                }
                            });
                        });
                });
            });
            if let Some(status) = host.recovery_status.as_deref()
                && !status.is_empty()
            {
                ui.add_space(4.0);
                ui.colored_label(rgba(palette.error), status);
            }
            let rec_lbl = catalog.get("dlg-recovery-btn-recover").unwrap_or("Recover");
            let disc_lbl = catalog.get("prompt-recovery-discard").unwrap_or("Discard");
            let canc_lbl = catalog.get("btn-cancel").unwrap_or("Cancel");
            let has_entries = !host.recovery_files.is_empty();
            let can_discard = host.recovery_files.len() > host.recovery_protected_count;
            if host.recovery_protected_count != 0 {
                ui.label(catalog.get("dlg-recovery-protected-note").unwrap_or(
                    "Snapshots with unconfirmed ownership can be recovered as unsaved copies, but not discarded.",
                ));
            }
            let [rec_c, disc_c, canc_c] = ui_theme::dialog_footer_buttons(
                ui,
                [
                    (rec_lbl, has_entries, true),
                    (disc_lbl, can_discard, false),
                    (canc_lbl, true, false),
                ],
            );
            if rec_c && has_entries {
                out = Some(DialogAction::RecoverCrashFiles);
            } else if disc_c && can_discard {
                out = Some(DialogAction::DiscardCrashFiles);
            } else if canc_c {
                out = Some(DialogAction::Close);
            }
        }
        ActiveDialog::About => {
            const LOGO_96_RGBA: &[u8] = include_bytes!("../../../assets/icons/hlouis-logo-96.rgba");
            let tex = host.about_logo_tex.0.get_or_insert_with(|| {
                let image = egui::ColorImage::from_rgba_unmultiplied([96, 96], LOGO_96_RGBA);
                ui.ctx()
                    .load_texture("hlouis_about_logo_96", image, egui::TextureOptions::LINEAR)
            });
            hud::cyber_card(
                ui,
                palette,
                catalog
                    .get("dlg-about-title")
                    .unwrap_or("About HLouis Sub Edit"),
                |ui| {
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::Image::from_texture((tex.id(), egui::Vec2::splat(48.0)))
                                .fit_to_exact_size(egui::Vec2::splat(48.0)),
                        );
                        ui.add_space(6.0);
                        ui.vertical(|ui| {
                            ui.label(RichText::new("HLouis Sub Edit").strong());
                            ui.label(
                                RichText::new(APP_VERSION_LABEL)
                                    .small()
                                    .color(rgba(palette.text_secondary)),
                            );
                        });
                    });
                    ui.add_space(4.0);
                    ui.add(
                        egui::Label::new(catalog.get("dlg-about-desc-1").unwrap_or(
                            "High-performance pure-Rust subtitle editor (egui/eframe + libass + FFMS2 + BestSource + Lua 5.1).",
                        ))
                        .wrap(),
                    );
                    ui.add(
                        egui::Label::new(
                            catalog
                                .get("dlg-about-desc-2")
                                .unwrap_or("Supports 64+ MKV tracks, Karaoke Templater, Template Doctor, and Eye Comfort themes."),
                        )
                        .wrap(),
                    );
                },
            );
            ui.add_space(4.0);
            hud::cyber_well(ui, palette, |ui| {
                ui.add(
                    egui::Label::new(
                        RichText::new(catalog.get("dlg-about-license").unwrap_or(
                            "Licensed under BSD-3-Clause. Third-party notices (FFmpeg/LGPLv2+, FFMS2, BestSource, libass, Hunspell, HarfBuzz, FriBidi, Lua 5.1) in THIRD_PARTY.md / licenses/.",
                        ))
                        .small()
                        .color(rgba(palette.text_secondary)),
                    )
                    .wrap(),
                );
            });
            let close_lbl = catalog.get("btn-close").unwrap_or("Close");
            if ui_theme::dialog_footer_buttons(ui, [(close_lbl, true, true)])[0] {
                out = Some(DialogAction::Close);
            }
        }
        ActiveDialog::LogWindow => {
            hud::cyber_card(
                ui,
                palette,
                catalog.get("dlg-log-title").unwrap_or("Event Log"),
                |ui| {
                    hud::cyber_well(ui, palette, |ui| {
                        ScrollArea::vertical().max_height(240.0).show(ui, |ui| {
                            for line in &host.log_lines {
                                ui.monospace(line);
                            }
                        });
                    });
                },
            );
            let close_lbl = catalog.get("btn-close").unwrap_or("Close");
            if ui_theme::dialog_footer_buttons(ui, [(close_lbl, true, true)])[0] {
                out = Some(DialogAction::Close);
            }
        }
        ActiveDialog::HlouisSelectByStyle => {
            hud::cyber_card(
                ui,
                palette,
                catalog
                    .get("dlg-hlouis-select-title")
                    .unwrap_or("Select Lines by Style"),
                |ui| {
                    ui.checkbox(
                        &mut host.hlouis_include_comments,
                        catalog
                            .get("dlg-hlouis-select-include-comments")
                            .unwrap_or("Include comment lines"),
                    );
                    ui.add_space(4.0);
                    let missing_tag = catalog
                        .get("dlg-hlouis-select-missing")
                        .unwrap_or(" [MISSING]");
                    hud::cyber_well(ui, palette, |ui| {
                        ScrollArea::vertical().max_height(172.0).show(ui, |ui| {
                            for st in &host.hlouis_styles {
                                let mut checked = host.hlouis_selected_styles.contains(&st.name);
                                let suffix = if st.is_missing_from_styles {
                                    missing_tag
                                } else {
                                    ""
                                };
                                if ui
                                    .checkbox(
                                        &mut checked,
                                        format!("{} ({}){suffix}", st.name, st.total_count()),
                                    )
                                    .changed()
                                {
                                    if checked {
                                        host.hlouis_selected_styles.push(st.name.clone());
                                    } else {
                                        host.hlouis_selected_styles.retain(|n| n != &st.name);
                                    }
                                }
                            }
                        });
                    });
                },
            );
            let ok_lbl = catalog.get("btn-ok").unwrap_or("OK");
            let cancel_lbl = catalog.get("btn-cancel").unwrap_or("Cancel");
            let [ok_c, canc_c] = ui_theme::dialog_footer_buttons(
                ui,
                [(ok_lbl, true, true), (cancel_lbl, true, false)],
            );
            if ok_c {
                out = Some(DialogAction::ApplyHlouisSelectByStyle {
                    styles: host.hlouis_selected_styles.clone(),
                    include_comments: host.hlouis_include_comments,
                });
            } else if canc_c {
                out = Some(DialogAction::Close);
            }
        }
        ActiveDialog::HlouisCleanWhitespace => {
            hud::cyber_card(
                ui,
                palette,
                catalog
                    .get("dlg-hlouis-clean-title")
                    .unwrap_or("Clean Text & Punctuation"),
                |ui| {
                    ui.columns(2, |cols| {
                        cols[0].checkbox(
                            &mut host.hlouis_clean_opts.selected_only,
                            catalog
                                .get("dlg-hlouis-clean-selected")
                                .unwrap_or("Selected lines only"),
                        );
                        cols[0].checkbox(
                            &mut host.hlouis_clean_opts.include_comments,
                            catalog
                                .get("dlg-hlouis-clean-comments")
                                .unwrap_or("Include comments"),
                        );
                        cols[0].checkbox(
                            &mut host.hlouis_clean_opts.collapse_repeated_newlines,
                            catalog
                                .get("dlg-hlouis-clean-newlines")
                                .unwrap_or("Collapse repeated \\N into one"),
                        );
                        cols[0].checkbox(
                            &mut host.hlouis_clean_opts.collapse_internal_spaces,
                            catalog
                                .get("dlg-hlouis-clean-spaces")
                                .unwrap_or("Collapse internal 2+ spaces"),
                        );
                        cols[1].checkbox(
                            &mut host.hlouis_clean_opts.fix_ellipsis,
                            catalog
                                .get("dlg-hlouis-clean-ellipsis")
                                .unwrap_or("Fix ellipsis (.. / .... -> ...)"),
                        );
                        cols[1].checkbox(
                            &mut host.hlouis_clean_opts.normalize_fullwidth_punctuation,
                            catalog
                                .get("dlg-hlouis-clean-fullwidth")
                                .unwrap_or("Normalize fullwidth punctuation"),
                        );
                    });
                    if let Some(ref prev) = host.hlouis_clean_preview {
                        ui.add_space(4.0);
                        let cnt_str = prev.changed_count.to_string();
                        let mut msg = String::new();
                        if !catalog.format_into(
                            "dlg-hlouis-clean-preview",
                            &[("count", &cnt_str)],
                            &mut msg,
                        ) {
                            msg = format!("Would clean {} line(s).", prev.changed_count);
                        }
                        ui.colored_label(rgba(palette.text_secondary), msg);
                    }
                },
            );
            ui.add_space(6.0);
            ui.separator();
            ui.add_space(6.0);
            let select_all_lbl = catalog
                .get("dlg-hlouis-clean-select-all")
                .unwrap_or("Select All");
            let deselect_all_lbl = catalog
                .get("dlg-hlouis-clean-deselect-all")
                .unwrap_or("Deselect All");
            let clean_lbl = catalog.get("dlg-hlouis-clean-btn").unwrap_or("Clean");
            let cancel_lbl = catalog.get("btn-cancel").unwrap_or("Cancel");
            let avail = ui.available_width();
            let row_w = if avail.is_finite() {
                avail.max(420.0)
            } else {
                516.0
            };
            let mut clean_c = false;
            let mut canc_c = false;
            ui.allocate_ui_with_layout(
                Vec2::new(row_w, 27.0),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    if ui_theme::dialog_button(ui, select_all_lbl, false).clicked() {
                        host.hlouis_clean_opts = CleanOptions::all_checked();
                    }
                    if ui_theme::dialog_button(ui, deselect_all_lbl, false).clicked() {
                        host.hlouis_clean_opts = CleanOptions::none_checked();
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        canc_c = ui_theme::dialog_button(ui, cancel_lbl, false).clicked();
                        clean_c = ui_theme::dialog_button(ui, clean_lbl, true).clicked();
                    });
                },
            );
            if clean_c {
                out = Some(DialogAction::ApplyHlouisClean(host.hlouis_clean_opts));
            } else if canc_c {
                out = Some(DialogAction::Close);
            }
        }
        ActiveDialog::KaraokeTemplater => {
            hud::cyber_card(
                ui,
                palette,
                catalog
                    .get("dlg-kara-title")
                    .unwrap_or("Apply Karaoke Template"),
                |ui| {
                    let tmpl_str = host.kara_template_count.to_string();
                    let code_str = host.kara_code_count.to_string();
                    let mut msg = String::new();
                    if !catalog.format_into(
                        "dlg-kara-detected",
                        &[("templates", &tmpl_str), ("code", &code_str)],
                        &mut msg,
                    ) {
                        msg = format!(
                            "Detected {} template line(s) and {} code line(s).",
                            host.kara_template_count, host.kara_code_count
                        );
                    }
                    ui.label(msg);
                    ui.checkbox(
                        &mut host.kara_keep_templates,
                        catalog
                            .get("dlg-kara-keep")
                            .unwrap_or("Keep template comment lines"),
                    );
                    ui.checkbox(
                        &mut host.kara_run_doctor_first,
                        catalog
                            .get("dlg-kara-run-doctor")
                            .unwrap_or("Run Template Doctor check before execution"),
                    );
                },
            );
            ui.add_space(6.0);
            hud::cyber_card(
                ui,
                palette,
                catalog.get("dlg-kara-exec-log").unwrap_or("Execution Log"),
                |ui| {
                    hud::cyber_well(ui, palette, |ui| {
                        let log_text = if host.kara_last_log.is_empty() {
                            catalog
                                .get("dlg-kara-ready")
                                .unwrap_or("Ready to execute karaoke templates.")
                        } else {
                            host.kara_last_log.as_str()
                        };
                        ui.add(egui::Label::new(RichText::new(log_text).monospace()).wrap());
                    });
                },
            );
            let run_lbl = catalog
                .get("kara-templater-run")
                .unwrap_or("Apply Karaoke Template");
            let close_lbl = catalog.get("btn-close").unwrap_or("Close");
            let [run_c, close_c] = ui_theme::dialog_footer_buttons(
                ui,
                [(run_lbl, true, true), (close_lbl, true, false)],
            );
            if run_c {
                out = Some(DialogAction::RunKaraokeTemplater);
            } else if close_c {
                out = Some(DialogAction::Close);
            }
        }
        ActiveDialog::MismatchPrompt => {
            let body_tmpl = catalog.get("prompt-res-mismatch-body").unwrap_or(
                "Script resolution ({ $script_res }) differs from video ({ $video_res }). Resample script?",
            );
            let mut body_msg = String::new();
            if !catalog.format_into(
                "prompt-res-mismatch-body",
                &[
                    ("script_res", host.mismatch_script_res.as_str()),
                    ("video_res", host.mismatch_video_res.as_str()),
                ],
                &mut body_msg,
            ) {
                body_msg = body_tmpl
                    .replace("{ $script_res }", &host.mismatch_script_res)
                    .replace("{ $video_res }", &host.mismatch_video_res);
            }
            hud::cyber_card(
                ui,
                palette,
                catalog
                    .get("dlg-mismatch-title")
                    .unwrap_or("Resolution / YCbCr Mismatch"),
                |ui| {
                    ui.add(
                        egui::Label::new(
                            RichText::new(body_msg)
                                .color(rgba(palette.warning))
                                .strong(),
                        )
                        .wrap(),
                    );
                    ui.add_space(6.0);
                    hud::cyber_well(ui, palette, |ui| {
                        egui::Grid::new("ui_dialogs_mismatch_grid")
                            .num_columns(2)
                            .spacing([12.0, 4.0])
                            .show(ui, |ui| {
                                ui.label(
                                    RichText::new(
                                        catalog
                                            .get("dlg-ycbcr-res-pair")
                                            .unwrap_or("Script / Video Res:"),
                                    )
                                    .strong(),
                                );
                                let vs = catalog.get("dlg-ycbcr-vs").unwrap_or("vs");
                                ui.label(format!(
                                    "{}  {vs}  {}",
                                    host.mismatch_script_res, host.mismatch_video_res
                                ));
                                ui.end_row();

                                ui.label(
                                    RichText::new(
                                        catalog
                                            .get("dlg-ycbcr-script-matrix")
                                            .unwrap_or("Script YCbCr Matrix:"),
                                    )
                                    .strong(),
                                );
                                ui.label(&host.mismatch_script_ycbcr);
                                ui.end_row();

                                ui.label(
                                    RichText::new(
                                        catalog
                                            .get("dlg-ycbcr-video-matrix")
                                            .unwrap_or("Video YCbCr Matrix:"),
                                    )
                                    .strong(),
                                );
                                ui.label(&host.mismatch_video_ycbcr);
                                ui.end_row();
                            });
                    });
                },
            );
            ui.add_space(6.0);
            let resample_lbl = catalog
                .get("prompt-res-mismatch-resample")
                .unwrap_or("Resample Script");
            let header_lbl = catalog
                .get("prompt-res-mismatch-set-header")
                .unwrap_or("Update Header Only");
            let keep_lbl = catalog
                .get("prompt-res-mismatch-ignore")
                .unwrap_or("Keep As Is");
            let [res_c, hdr_c, keep_c] = ui_theme::dialog_footer_buttons(
                ui,
                [
                    (resample_lbl, true, true),
                    (header_lbl, true, false),
                    (keep_lbl, true, false),
                ],
            );
            if res_c {
                out = Some(DialogAction::ResolveMismatchResample);
            } else if hdr_c {
                out = Some(DialogAction::ResolveMismatchHeaderOnly);
            } else if keep_c {
                out = Some(DialogAction::ResolveMismatchIgnore);
            }
        }
        ActiveDialog::Attachments
        | ActiveDialog::AttachmentConflicts
        | ActiveDialog::ChooseEncoding
        | ActiveDialog::PasteOver
        | ActiveDialog::SortLines
        | ActiveDialog::VideoDetails
        | ActiveDialog::DummyVideo
        | ActiveDialog::Export
        | ActiveDialog::OpenAutosave
        | ActiveDialog::StyleManager
        | ActiveDialog::FontsCheck
        | ActiveDialog::Preferences
        | ActiveDialog::MkvImport => {}
        ActiveDialog::Help(topic) => {
            out = show_help_dialog(ui, topic, catalog);
        }
        ActiveDialog::UnsavedChangesPrompt => {
            out = show_unsaved_changes_prompt(ui, catalog);
        }
        ActiveDialog::TemplateDoctor => {
            const INNER_W: f32 = 540.0;
            let safe_count = host
                .template_diags
                .iter()
                .filter(|d| d.fix.as_ref().is_some_and(|f| f.is_safe))
                .count();
            ui.vertical(|ui| {
                ui.set_min_width(INNER_W);
                ui.set_max_width(INNER_W);
                hud::cyber_card(
                    ui,
                    palette,
                    catalog
                        .get("dlg-doctor-title")
                        .unwrap_or("Automation · Template Doctor"),
                    |ui| {
                        ui.horizontal(|ui| {
                            let diags_str = host.template_diags.len().to_string();
                            let safe_str = safe_count.to_string();
                            let mut sum = String::new();
                            if !catalog.format_into(
                                "dlg-doctor-summary",
                                &[("diags", &diags_str), ("safe", &safe_str)],
                                &mut sum,
                            ) {
                                sum = format!(
                                    "{} diagnostic(s), {} safe auto-fix(es)",
                                    host.template_diags.len(),
                                    safe_count
                                );
                            }
                            ui.label(sum);
                            if ui
                                .add_enabled(
                                    safe_count > 0,
                                    egui::Button::new(
                                        catalog.get("dlg-doctor-fix-all").unwrap_or("Fix all safe"),
                                    ),
                                )
                                .clicked()
                            {
                                out = Some(DialogAction::TemplateDoctorFixAllSafe);
                            }
                        });
                        ui.add_space(4.0);
                        hud::cyber_well(ui, palette, |ui| {
                            let well_w = ui.available_width().max(260.0);
                            ScrollArea::vertical()
                                .id_salt("template_doctor_scroll")
                                .min_scrolled_height(155.0)
                                .max_height(210.0)
                                .auto_shrink([false, false])
                                .show(ui, |ui| {
                                    ui.set_min_height(155.0);
                                    ui.set_max_width((well_w - 14.0).max(240.0));
                                    if host.template_diags.is_empty() {
                                        ui.colored_label(
                                            rgba(palette.text_secondary),
                                            catalog
                                                .get("dlg-doctor-empty")
                                                .unwrap_or("No diagnostics found."),
                                        );
                                    } else {
                                        let fix_lbl =
                                            catalog.get("dlg-doctor-fix-one").unwrap_or("Fix");
                                        for (i, d) in host.template_diags.iter().enumerate() {
                                            ui.vertical(|ui| {
                                                ui.horizontal(|ui| {
                                                    let col = match d.severity {
                                                        Severity::Error => rgba(palette.error),
                                                        Severity::Warning => rgba(palette.warning),
                                                        Severity::Info => {
                                                            rgba(palette.text_secondary)
                                                        }
                                                    };
                                                    ui.colored_label(
                                                        col,
                                                        format!(
                                                            "L{}:C{} [{}]",
                                                            d.line_index + 1,
                                                            d.column,
                                                            d.code
                                                        ),
                                                    );
                                                    if d.fix.is_some()
                                                        && ui.button(fix_lbl).clicked()
                                                    {
                                                        out = Some(
                                                            DialogAction::TemplateDoctorFixOne(i),
                                                        );
                                                    }
                                                });
                                                // The linter already localizes dynamic tag names, arguments
                                                // and suggestions; static code keys would discard them.
                                                let diag_msg = match catalog.locale() {
                                                    Locale::En => d.message_en.as_str(),
                                                    Locale::Vi => d.message_vi.as_str(),
                                                };
                                                ui.add(egui::Label::new(diag_msg).wrap());
                                            });
                                            ui.add_space(3.0);
                                        }
                                    }
                                });
                        });
                    },
                );
                let close_lbl = catalog.get("btn-close").unwrap_or("Close");
                if ui_theme::dialog_footer_buttons(ui, [(close_lbl, true, true)])[0] {
                    out = Some(DialogAction::Close);
                }
            });
        }
        ActiveDialog::AudioEqualizer => {
            out = show_audio_eq_dialog(
                ui,
                &mut host.models.audio_eq,
                &mut host.audio_eq_ui,
                settings,
                palette,
                catalog,
            );
        }
        ActiveDialog::AutomationManager => {
            out =
                automation::show_automation_manager(ui, &mut host.automation_mgr, palette, catalog);
        }
        ActiveDialog::AutomationLuaDialog => {
            out = automation::show_lua_dialog(ui, &mut host.lua_dialog, catalog);
        }
        ActiveDialog::FadeWorks => {
            out = automation_tools::show_fadeworks_dialog(
                ui,
                &mut host.fadeworks,
                host.fadeworks_fps,
                palette,
                catalog,
            );
        }
        ActiveDialog::BlurGlow => {
            out = automation_tools::show_blur_glow_dialog(
                ui,
                &mut host.blur_glow,
                host.blur_sampled_sigma,
                host.video_loaded,
                palette,
                catalog,
            );
        }
        ActiveDialog::MotionTracker => {
            out = automation_tools::show_motion_tracker_dialog(
                ui,
                &mut host.motion_tracker,
                host.video_loaded,
                palette,
                catalog,
            );
        }
        ActiveDialog::ClipShape => {
            out = automation_tools::show_clip_shape_dialog(ui, &mut host.clip_shape, catalog);
        }
        ActiveDialog::SvgImport => {
            out = automation_tools::show_svg_import_dialog(
                ui,
                &mut host.svg_import,
                palette,
                catalog,
            );
        }
        ActiveDialog::ChooseAudioTrack => {
            ui.set_min_width(400.0);
            let st = &mut host.choose_audio_track;
            if !st.tracks.is_empty() {
                if st.selected_idx >= st.tracks.len() {
                    st.selected_idx = 0;
                }
                if ui.is_enabled() && !ui.ctx().egui_wants_keyboard_input() {
                    if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp)) {
                        st.selected_idx = st.selected_idx.saturating_sub(1);
                    } else if ui
                        .input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown))
                    {
                        st.selected_idx = (st.selected_idx + 1).min(st.tracks.len() - 1);
                    }
                }
            }
            hud::cyber_card_tight(
                ui,
                palette,
                catalog
                    .get("dlg-choose-audio-title")
                    .unwrap_or("Choose audio track"),
                |ui| {
                    ui.add(
                        egui::Label::new(catalog.get("dlg-choose-audio-prompt").unwrap_or(
                            "Multiple audio tracks detected, please choose the one you wish to load:",
                        ))
                        .wrap(),
                    );
                    ui.add_space(6.0);
                    let ppp = ui.ctx().pixels_per_point();
                    hud::cyber_well(ui, palette, |ui| {
                        let well_h = ui_theme::snap_px(96.0, ppp);
                        ui.set_min_size(Vec2::new(ui.available_width(), well_h));
                        ScrollArea::vertical()
                            .id_salt("choose_audio_track_scroll")
                            .max_height(well_h)
                            .show(ui, |ui| {
                                ui.vertical(|ui| {
                                    for (i, item) in st.tracks.iter().enumerate() {
                                        let label = item.format_label_localized(i, catalog);
                                        let selected = st.selected_idx == i;
                                        let meta = host.choose_audio_track_meta.get(i).copied();
                                        let row_resp = ui.horizontal(|ui| {
                                            let resp = ui.selectable_label(selected, label);
                                            if let Some(m) = meta {
                                                ui.with_layout(
                                                    egui::Layout::right_to_left(egui::Align::Center),
                                                    |ui| {
                                                        if m.is_default {
                                                            ui.colored_label(
                                                                rgba(palette.cyber_header_accent),
                                                                RichText::new(
                                                                    catalog
                                                                        .get("dlg-audio-track-default")
                                                                        .unwrap_or("[Default]"),
                                                                )
                                                                .small()
                                                                .strong(),
                                                            );
                                                        }
                                                        if m.sample_rate > 0 {
                                                            ui.colored_label(
                                                                rgba(palette.text_secondary),
                                                                RichText::new(format!(
                                                                    "{} Hz",
                                                                    m.sample_rate
                                                                ))
                                                                .small(),
                                                            );
                                                        }
                                                        if m.channels > 0 {
                                                            ui.colored_label(
                                                                rgba(palette.text_secondary),
                                                                RichText::new(format!(
                                                                    "{}ch",
                                                                    m.channels
                                                                ))
                                                                .small(),
                                                            );
                                                        }
                                                    },
                                                );
                                            }
                                            resp
                                        });
                                        let resp = row_resp.inner;
                                        if selected {
                                            let r = ui_theme::snap_rect_px(row_resp.response.rect, ppp);
                                            let bar = egui::Rect::from_min_max(
                                                egui::pos2(r.min.x, r.min.y + 1.0),
                                                egui::pos2(
                                                    ui_theme::snap_px(r.min.x + 2.5, ppp),
                                                    r.max.y - 1.0,
                                                ),
                                            );
                                            ui.painter().rect_filled(
                                                bar,
                                                egui::CornerRadius::same(1),
                                                rgba(palette.cyber_header_accent),
                                            );
                                        }
                                        if resp.clicked() {
                                            st.selected_idx = i;
                                        }
                                        if resp.double_clicked() {
                                            st.selected_idx = i;
                                            out = Some(DialogAction::ConfirmAudioTrack(
                                                item.stream_index,
                                            ));
                                        }
                                    }
                                });
                            });
                    });
                },
            );
            ui.add_space(6.0);
            let ok_lbl = catalog.get("btn-ok").unwrap_or("OK");
            let cancel_lbl = catalog.get("btn-cancel").unwrap_or("Cancel");
            let selected_stream = st.selected_stream_index();
            let [ok_c, cancel_c] = ui_theme::dialog_footer_buttons(
                ui,
                [
                    (ok_lbl, selected_stream.is_some(), true),
                    (cancel_lbl, true, false),
                ],
            );
            if ok_c && let Some(idx) = selected_stream {
                out = Some(DialogAction::ConfirmAudioTrack(idx));
            } else if cancel_c {
                out = Some(DialogAction::CancelAudioTrack);
            }
        }
        ActiveDialog::CustomAspectRatio => {
            ui.set_min_width(300.0);
            let mut parsed = None;
            hud::cyber_card_tight(
                ui,
                palette,
                catalog
                    .get("dlg-custom-ar-title")
                    .unwrap_or("Custom Aspect Ratio"),
                |ui| {
                    let prompt_lbl = ui.label(
                        catalog
                            .get("dlg-custom-ar-prompt")
                            .unwrap_or("Aspect ratio (e.g. 2.39 or 16:9):"),
                    );
                    ui.add_space(4.0);
                    let ar_resp = ui
                        .add(
                            egui::TextEdit::singleline(&mut host.custom_ar_input)
                                .desired_width(ui.available_width()),
                        )
                        .labelled_by(prompt_lbl.id);
                    focus_first_on_open(ui, ActiveDialog::CustomAspectRatio, &ar_resp);
                    parsed = parse_custom_aspect_ratio(&host.custom_ar_input);
                },
            );
            reserved_status_slot(ui, 22.0, |ui| {
                if parsed.is_none() {
                    ui.colored_label(
                        rgba(palette.error),
                        catalog
                            .get("dlg-custom-ar-invalid")
                            .unwrap_or("Enter a positive ratio like 2.39 or 16:9."),
                    );
                }
            });
            let ok_lbl = catalog.get("btn-ok").unwrap_or("OK");
            let cancel_lbl = catalog.get("btn-cancel").unwrap_or("Cancel");
            let [ok_c, cancel_c] = ui_theme::dialog_footer_buttons(
                ui,
                [(ok_lbl, parsed.is_some(), true), (cancel_lbl, true, false)],
            );
            if ok_c && let Some(ratio) = parsed {
                out = Some(DialogAction::ApplyCustomAspectRatio(ratio));
            } else if cancel_c {
                out = Some(DialogAction::Close);
            }
        }
        ActiveDialog::LossyEncodingPrompt => {
            out = properties_help::show_lossy_encoding_prompt(
                ui,
                &host.lossy_encoding_prompt,
                palette,
                catalog,
            );
        }
    }

    if ui.is_enabled() && esc_or_enter {
        let popup_open_now = egui::Popup::is_any_open(ui.ctx());
        if popup_was_open {
            // Esc with a ComboBox popup open closes only the popup; consume Esc so the dialog
            // and outer shell do not also cancel in the same keypress.
            if esc_pressed {
                let _ = ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
            }
        } else if out.is_none() && !popup_open_now {
            let non_text_focused =
                ui.ctx().memory(|m| m.focused().is_some()) && !ui.ctx().egui_wants_keyboard_input();
            if enter_pressed
                && !non_text_focused
                && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Enter))
            {
                out = match active {
                    ActiveDialog::ShiftTimes => Some(DialogAction::ApplyShiftTimes),
                    ActiveDialog::TimingPostProcessor => Some(DialogAction::ApplyTpp),
                    ActiveDialog::TransformFramerate => {
                        let tf = &host.transform_fps;
                        (tf.input_fps.is_finite()
                            && tf.input_fps > 0.0
                            && tf.output_fps.is_finite()
                            && tf.output_fps > 0.0)
                            .then_some(DialogAction::ApplyTransformFramerate)
                    }
                    ActiveDialog::Find | ActiveDialog::FindReplace => {
                        host.models.find_replace.validate().ok().map(|()| {
                            host.models.find_replace.push_history();
                            DialogAction::FindNext
                        })
                    }
                    ActiveDialog::SelectLines => host
                        .models
                        .select_lines
                        .validate()
                        .ok()
                        .map(|()| DialogAction::ApplySelectLines),
                    ActiveDialog::Resample if resample_needs_choice => None,
                    ActiveDialog::Resample => host
                        .models
                        .resample
                        .validate()
                        .ok()
                        .map(|()| DialogAction::ApplyResample),
                    ActiveDialog::StyleEditor => (!host.style_editor.name.trim().is_empty())
                        .then_some(DialogAction::ApplyStyleEditor),
                    ActiveDialog::Properties => host
                        .models
                        .properties
                        .validate()
                        .ok()
                        .map(|()| DialogAction::ApplyProperties),
                    ActiveDialog::JumpTo => {
                        let fr_ok = host.jump_to_frame_text.trim().parse::<u32>().is_ok();
                        let tm_ok = parse_ass_time_ms(&host.jump_to_time_text).is_some();
                        if fr_ok && tm_ok {
                            host.models
                                .jump_to
                                .validate()
                                .ok()
                                .map(|()| DialogAction::ApplyJumpTo)
                        } else {
                            None
                        }
                    }
                    ActiveDialog::CrashRecovery => {
                        (!host.recovery_files.is_empty()).then_some(DialogAction::RecoverCrashFiles)
                    }
                    ActiveDialog::HlouisSelectByStyle => {
                        Some(DialogAction::ApplyHlouisSelectByStyle {
                            styles: host.hlouis_selected_styles.clone(),
                            include_comments: host.hlouis_include_comments,
                        })
                    }
                    ActiveDialog::HlouisCleanWhitespace => {
                        Some(DialogAction::ApplyHlouisClean(host.hlouis_clean_opts))
                    }
                    ActiveDialog::KaraokeTemplater => Some(DialogAction::RunKaraokeTemplater),
                    ActiveDialog::FadeWorks => Some(DialogAction::ApplyFadeWorks),
                    ActiveDialog::BlurGlow => Some(DialogAction::ApplyBlurGlow),
                    ActiveDialog::ClipShape => Some(DialogAction::ApplyClipShape),
                    ActiveDialog::UnsavedChangesPrompt => Some(DialogAction::UnsavedSave),
                    ActiveDialog::AutomationLuaDialog => host
                        .lua_dialog
                        .spec
                        .buttons
                        .iter()
                        .find(|b| b.is_default)
                        .map_or_else(
                            || Some(DialogAction::AutomationLuaSubmit(Some("OK".to_owned()))),
                            |b| {
                                if b.is_cancel {
                                    Some(DialogAction::AutomationLuaCancel)
                                } else {
                                    Some(DialogAction::AutomationLuaSubmit(Some(
                                        b.raw_label.clone(),
                                    )))
                                }
                            },
                        ),
                    ActiveDialog::ChooseAudioTrack => host
                        .choose_audio_track
                        .selected_stream_index()
                        .map(DialogAction::ConfirmAudioTrack),
                    ActiveDialog::CustomAspectRatio => {
                        parse_custom_aspect_ratio(&host.custom_ar_input)
                            .map(DialogAction::ApplyCustomAspectRatio)
                    }
                    ActiveDialog::LossyEncodingPrompt => Some(DialogAction::LossySaveAsUtf8),
                    ActiveDialog::About
                    | ActiveDialog::LogWindow
                    | ActiveDialog::Hotkeys
                    | ActiveDialog::StyleManager
                    | ActiveDialog::TemplateDoctor
                    | ActiveDialog::AutomationManager
                    | ActiveDialog::VideoDetails
                    | ActiveDialog::Help(_) => Some(DialogAction::Close),
                    ActiveDialog::MismatchPrompt
                    | ActiveDialog::Preferences
                    | ActiveDialog::MkvImport
                    | ActiveDialog::FontsCheck
                    | ActiveDialog::AttachmentConflicts
                    | ActiveDialog::Attachments
                    | ActiveDialog::ChooseEncoding
                    | ActiveDialog::PasteOver
                    | ActiveDialog::SortLines
                    | ActiveDialog::DummyVideo
                    | ActiveDialog::FrameCheck
                    | ActiveDialog::Export
                    | ActiveDialog::AudioEqualizer
                    | ActiveDialog::StylingAssistant
                    | ActiveDialog::TranslationAssistant
                    | ActiveDialog::KanjiTimer
                    | ActiveDialog::MotionTracker
                    | ActiveDialog::SvgImport
                    | ActiveDialog::OpenAutosave
                    | ActiveDialog::UpdateChecker => None,
                };
            } else if esc_pressed
                && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
            {
                out = Some(match active {
                    ActiveDialog::UnsavedChangesPrompt => DialogAction::UnsavedCancel,
                    ActiveDialog::LossyEncodingPrompt => DialogAction::LossyCancel,
                    ActiveDialog::AutomationLuaDialog => DialogAction::AutomationLuaCancel,
                    ActiveDialog::ChooseAudioTrack => DialogAction::CancelAudioTrack,
                    ActiveDialog::MismatchPrompt => DialogAction::ResolveMismatchIgnore,
                    _ => DialogAction::Close,
                });
            }
        }
    }

    match (active, &out) {
        (ActiveDialog::TimingPostProcessor, Some(DialogAction::Close | DialogAction::ApplyTpp)) => {
            reset_tpp_ui_cache();
        }
        (ActiveDialog::Resample, Some(DialogAction::Close)) => {
            host.restore_resample_snapshot();
        }
        (ActiveDialog::Resample, Some(DialogAction::ApplyResample)) => {
            host.resample_snapshot = None;
        }
        (ActiveDialog::JumpTo, Some(DialogAction::Close | DialogAction::ApplyJumpTo)) => {
            host.reset_jump_to_buffers_for(timecodes);
            host.jump_to_was_open = false;
        }
        (ActiveDialog::AudioEqualizer, Some(DialogAction::Close)) => {
            host.audio_eq_ui
                .reset_transient_state(&host.models.audio_eq.profiles);
        }
        (ActiveDialog::LossyEncodingPrompt, Some(DialogAction::LossyCancel)) => {
            host.lossy_encoding_prompt.clear();
        }
        _ => {}
    }

    if matches!(
        out,
        Some(
            DialogAction::Close
                | DialogAction::CancelAudioTrack
                | DialogAction::ConfirmAudioTrack(_)
                | DialogAction::ApplyCustomAspectRatio(_)
                | DialogAction::UnsavedCancel
                | DialogAction::LossySaveAsUtf8
                | DialogAction::LossyCancel
                | DialogAction::AutomationLuaCancel
                | DialogAction::ResolveMismatchResample
                | DialogAction::ResolveMismatchHeaderOnly
                | DialogAction::ResolveMismatchIgnore
        )
    ) {
        host.open = None;
        host.modal_reveal_settled = None;
        let id = dialog_last_open_id();
        ui.data_mut(|d| d.remove::<(ActiveDialog, u64)>(id));
    }
    out
}

fn middle_elide_recovery_entry(entry: &str, max_chars: usize) -> std::borrow::Cow<'_, str> {
    if entry.chars().count() <= max_chars || max_chars < 16 {
        return std::borrow::Cow::Borrowed(entry);
    }
    // Preserve any trailing " (YYYY-MM-DD HH:MM, N lines)" summary intact while eliding the path.
    let (path_part, meta_suffix) = if let Some(pos) = entry.rfind(" (") {
        (&entry[..pos], &entry[pos..])
    } else {
        (entry, "")
    };
    let meta_chars = meta_suffix.chars().count();
    let path_budget = max_chars.saturating_sub(meta_chars);
    let path_chars = path_part.chars().count();
    if path_budget <= 12 {
        let head_len = max_chars.saturating_sub(3) / 2;
        let tail_len = max_chars.saturating_sub(3 + head_len);
        let total = entry.chars().count();
        let mut out = String::with_capacity(entry.len().min(max_chars * 4));
        for ch in entry.chars().take(head_len) {
            out.push(ch);
        }
        out.push_str("...");
        for ch in entry.chars().skip(total.saturating_sub(tail_len)) {
            out.push(ch);
        }
        return std::borrow::Cow::Owned(out);
    }
    if path_chars <= path_budget {
        return std::borrow::Cow::Borrowed(entry);
    }
    let avail = path_budget.saturating_sub(3);
    let head_len = (avail * 55) / 100;
    let tail_len = avail.saturating_sub(head_len);
    let mut out = String::with_capacity(max_chars * 4);
    for ch in path_part.chars().take(head_len) {
        out.push(ch);
    }
    out.push_str("...");
    for ch in path_part.chars().skip(path_chars.saturating_sub(tail_len)) {
        out.push(ch);
    }
    out.push_str(meta_suffix);
    std::borrow::Cow::Owned(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Pos2, Rect};
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable;
    use i18n_catalog::Locale;
    use theme::{BaseTheme, ThemeSpec};

    #[test]
    fn dialog_host_new_has_zero_karaoke_counts() {
        let host = DialogHostState::new();
        assert_eq!(host.kara_template_count, 0);
        assert_eq!(host.kara_code_count, 0);
    }

    #[test]
    fn dialog_style_editor_color_picker_is_dpi_invariant() {
        let target = [138u8, 92, 92, 0];
        let mut host = DialogHostState::new();
        host.open = Some(ActiveDialog::StyleEditor);
        host.style_editor.primary_color = target;
        let mut settings = AppSettings::default();
        let cmds = CommandRegistry::new_default();
        let pal = theme::palette(ThemeSpec::Dark);
        let cat = Catalog::for_locale(Locale::En);
        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0));

        for &ppp in &[1.0_f32, 1.25, 1.5, 2.0, 1.0] {
            ctx.set_pixels_per_point(ppp);
            let mut out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default().show(ui, |ui| {
                        let _ = show_active_dialog(
                            ui,
                            &mut host,
                            &mut settings,
                            &cmds,
                            None,
                            &pal,
                            &cat,
                        );
                    });
                },
            );
            out.textures_delta.clear();
            assert_eq!(
                host.style_editor.primary_color, target,
                "dialog color swatch drifted at ppp={ppp}"
            );
        }
    }

    fn render_dialog_in_theme(
        dlg: ActiveDialog,
        pal: &Palette,
        style: &egui::Style,
        fonts: &egui::FontDefinitions,
        cmds: &CommandRegistry,
        cat: &Catalog,
    ) {
        let mut host = DialogHostState::new();
        host.open = Some(dlg);
        let mut settings = AppSettings::default();
        let fonts_c = fonts.clone();
        let style_c = style.clone();
        let pal_c = pal.clone();
        let cat_c = cat.clone();
        let cmds_c = cmds.clone();
        let mut inited = false;

        let mut harness = Harness::builder()
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                if !inited {
                    ui.ctx().set_fonts(fonts_c.clone());
                    ui.ctx().set_global_style(style_c.clone());
                    inited = true;
                }
                let _ =
                    show_active_dialog(ui, &mut host, &mut settings, &cmds_c, None, &pal_c, &cat_c);
            });
        harness.run();
    }

    #[test]
    fn all_dialogs_render_cleanly_in_light_dark_and_eye_comfort() {
        let all_dialogs = [
            ActiveDialog::ShiftTimes,
            ActiveDialog::TimingPostProcessor,
            ActiveDialog::KanjiTimer,
            ActiveDialog::TransformFramerate,
            ActiveDialog::Find,
            ActiveDialog::FindReplace,
            ActiveDialog::SelectLines,
            ActiveDialog::Resample,
            ActiveDialog::StylingAssistant,
            ActiveDialog::TranslationAssistant,
            ActiveDialog::StyleManager,
            ActiveDialog::StyleEditor,
            ActiveDialog::Properties,
            ActiveDialog::FontsCheck,
            ActiveDialog::JumpTo,
            ActiveDialog::Preferences,
            ActiveDialog::Hotkeys,
            ActiveDialog::MkvImport,
            ActiveDialog::CrashRecovery,
            ActiveDialog::MismatchPrompt,
            ActiveDialog::About,
            ActiveDialog::LogWindow,
            ActiveDialog::DummyVideo,
            ActiveDialog::FrameCheck,
            ActiveDialog::UpdateChecker,
            ActiveDialog::HlouisSelectByStyle,
            ActiveDialog::HlouisCleanWhitespace,
            ActiveDialog::KaraokeTemplater,
            ActiveDialog::TemplateDoctor,
            ActiveDialog::AudioEqualizer,
            ActiveDialog::Help(HelpTopic::Overview),
            ActiveDialog::Help(HelpTopic::Properties),
            ActiveDialog::Help(HelpTopic::Attachments),
            ActiveDialog::Help(HelpTopic::FontsCollector),
            ActiveDialog::Help(HelpTopic::Export),
            ActiveDialog::Help(HelpTopic::StylesManager),
            ActiveDialog::Help(HelpTopic::StyleEditor),
            ActiveDialog::Help(HelpTopic::Hotkeys),
            ActiveDialog::Help(HelpTopic::StylingAssistant),
            ActiveDialog::Help(HelpTopic::TranslationAssistant),
            ActiveDialog::Help(HelpTopic::ResampleResolution),
            ActiveDialog::Help(HelpTopic::ShiftTimes),
            ActiveDialog::Help(HelpTopic::Tpp),
            ActiveDialog::Help(HelpTopic::KanjiTimer),
            ActiveDialog::Help(HelpTopic::SelectLines),
            ActiveDialog::Help(HelpTopic::KaraokeTemplater),
            ActiveDialog::Help(HelpTopic::Automation),
            ActiveDialog::Help(HelpTopic::AudioEqualizer),
            ActiveDialog::Help(HelpTopic::PrefsGeneral),
            ActiveDialog::Help(HelpTopic::PrefsAudio),
            ActiveDialog::Help(HelpTopic::PrefsVideo),
            ActiveDialog::Help(HelpTopic::PrefsInterface),
            ActiveDialog::Help(HelpTopic::PrefsSpelling),
            ActiveDialog::Help(HelpTopic::PrefsAdvanced),
            ActiveDialog::UnsavedChangesPrompt,
            ActiveDialog::AutomationManager,
            ActiveDialog::AutomationLuaDialog,
            ActiveDialog::FadeWorks,
            ActiveDialog::BlurGlow,
            ActiveDialog::MotionTracker,
            ActiveDialog::ClipShape,
            ActiveDialog::SvgImport,
            ActiveDialog::ChooseAudioTrack,
            ActiveDialog::CustomAspectRatio,
            ActiveDialog::LossyEncodingPrompt,
        ];
        let themes = [
            ThemeSpec::Light,
            ThemeSpec::Dark,
            ThemeSpec::AquaSplash,
            ThemeSpec::EyeComfort {
                base: BaseTheme::Dark,
                strength: 60,
            },
        ];

        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
        let cat = Catalog::for_locale(Locale::En);
        let cmds = CommandRegistry::new_default();

        for spec in themes {
            let pal = theme::palette(spec);
            let style = ui_theme::build_style(
                &pal,
                ui_theme::is_dark_spec(spec),
                &ui_theme::FontConfig::default(),
            );
            for dlg in all_dialogs {
                render_dialog_in_theme(dlg, &pal, &style, &fonts, &cmds, &cat);
            }
        }
    }

    #[test]
    fn validation_guards_block_invalid_find_select_and_jump_actions() {
        use std::cell::RefCell;
        use std::rc::Rc;

        let cat = Catalog::for_locale(Locale::En);
        let pal = theme::palette(ThemeSpec::Dark);
        let cmds = CommandRegistry::new_default();
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());

        // SelectLines with neither Dialogue nor Comments disabled OK button
        let state = Rc::new(RefCell::new((
            DialogHostState::new(),
            AppSettings::default(),
            None::<DialogAction>,
        )));
        {
            let mut g = state.borrow_mut();
            g.0.open = Some(ActiveDialog::SelectLines);
            g.0.models.select_lines.match_dialogue = false;
            g.0.models.select_lines.match_comments = false;
        }
        let state_ui = Rc::clone(&state);
        let mut inited = false;
        let mut harness = Harness::builder()
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                if !inited {
                    ui.ctx().set_fonts(fonts.clone());
                    inited = true;
                }
                let mut g = state_ui.borrow_mut();
                let (ref mut h, ref mut s, ref mut last) = *g;
                *last = show_active_dialog(ui, h, s, &cmds, None, &pal, &cat);
            });
        harness.run();
        harness.get_by_label("OK").click();
        harness.run();
        assert_eq!(
            state.borrow().2,
            None,
            "invalid SelectLines must not emit ApplySelectLines"
        );
    }

    #[test]
    fn audio_equalizer_title_is_localized_in_en_and_vi() {
        let en = Catalog::for_locale(Locale::En);
        let vi = Catalog::for_locale(Locale::Vi);
        assert_eq!(ActiveDialog::AudioEqualizer.title(&en), "Audio Equalizer");
        assert!(
            ActiveDialog::AudioEqualizer
                .title(&vi)
                .contains("Audio Equalizer")
        );
    }

    #[test]
    fn jump_to_dialog_keeps_zero_height_shift_on_validation_error() {
        use std::cell::RefCell;
        use std::rc::Rc;

        let cat = Catalog::for_locale(Locale::En);
        let pal = theme::palette(ThemeSpec::Dark);
        let cmds = CommandRegistry::new_default();
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());

        let state = Rc::new(RefCell::new((
            DialogHostState::new(),
            AppSettings::default(),
            0.0_f32,
        )));
        state.borrow_mut().0.open = Some(ActiveDialog::JumpTo);

        let state_ui = Rc::clone(&state);
        let mut inited = false;
        let mut harness = Harness::builder()
            .with_size(Vec2::new(360.0, 260.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                if !inited {
                    ui.ctx().set_fonts(fonts.clone());
                    inited = true;
                }
                let mut g = state_ui.borrow_mut();
                let (ref mut h, ref mut s, ref mut last_h) = *g;
                let resp = ui.scope(|ui| {
                    let _ = show_active_dialog(ui, h, s, &cmds, None, &pal, &cat);
                });
                *last_h = resp.response.rect.height();
            });
        harness.run_steps(2);
        let h_valid = state.borrow().2;

        // Enter invalid frame text -> error message wraps inside reserved 40px slot with 0px shift.
        state.borrow_mut().0.jump_to_frame_text = "abc_invalid".to_owned();
        harness.run_steps(2);
        let h_invalid = state.borrow().2;
        assert!(
            (h_invalid - h_valid).abs() < 0.5,
            "JumpTo height shifted on error: valid={h_valid}, invalid={h_invalid}"
        );
    }

    #[test]
    fn tpp_cache_invalidates_across_locales_and_emits_actions() {
        use std::cell::{Cell, RefCell};
        use std::rc::Rc;

        let pal = theme::palette(ThemeSpec::Dark);
        let cmds = CommandRegistry::new_default();
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
        let cat_en = Catalog::for_locale(Locale::En);
        let cat_vi = Catalog::for_locale(Locale::Vi);
        let locale = Rc::new(Cell::new(Locale::En));
        let state = Rc::new(RefCell::new((
            DialogHostState::new(),
            AppSettings::default(),
            None::<DialogAction>,
        )));
        state.borrow_mut().0.open = Some(ActiveDialog::TimingPostProcessor);

        let loc_ui = Rc::clone(&locale);
        let state_ui = Rc::clone(&state);
        let mut inited = false;
        let mut harness = Harness::builder()
            .with_size(Vec2::new(668.0, 410.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                if !inited {
                    ui.ctx().set_fonts(fonts.clone());
                    inited = true;
                }
                let cat = match loc_ui.get() {
                    Locale::Vi => &cat_vi,
                    Locale::En => &cat_en,
                };
                let mut g = state_ui.borrow_mut();
                let (ref mut h, ref mut s, ref mut last) = *g;
                if let Some(act) = show_active_dialog(ui, h, s, &cmds, None, &pal, cat) {
                    *last = Some(act);
                }
            });
        harness.run_steps(2);
        assert!(harness.query_by_label("Add lead-in (ms)").is_some());
        assert!(harness.query_by_label("Enforce non-overlapping").is_some());
        assert!(harness.query_by_label("All").is_some());
        assert!(harness.query_by_label("None").is_some());

        // Keyframe snapping starts disabled until keyframes are loaded.
        assert!(!state.borrow().0.keyframes_loaded);
        assert!(
            harness
                .query_by_label("Requires loaded keyframes or video.")
                .is_some()
        );

        // Switching locale invalidates cached galleys with zero stale English strings.
        locale.set(Locale::Vi);
        harness.run();
        assert!(harness.query_by_label("Add lead-in (ms)").is_none());
        assert!(harness.query_by_label("Thêm khoảng dẫn đầu (ms)").is_some());
        assert!(harness.query_by_label("Tất cả").is_some());
        assert!(harness.query_by_label("Bỏ chọn").is_some());

        harness.get_by_label("Đồng ý").click();
        harness.run();
        assert_eq!(state.borrow().2, Some(DialogAction::ApplyTpp));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn tpp_layout_columns_do_not_overlap_and_all_none_buttons_filter_styles() {
        use std::cell::RefCell;
        use std::rc::Rc;

        let pal = theme::palette(ThemeSpec::Dark);
        let cmds = CommandRegistry::new_default();
        let cat = Catalog::for_locale(Locale::En);
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());

        let mut host = DialogHostState::new();
        host.open = Some(ActiveDialog::TimingPostProcessor);
        host.script_styles = vec![
            "Default".to_owned(),
            "Romaji".to_owned(),
            "Kanji".to_owned(),
            "MissingFontStyle".to_owned(),
        ];
        let state = Rc::new(RefCell::new((host, AppSettings::default())));
        let state_ui = Rc::clone(&state);
        let mut inited = false;
        let def_sz = ActiveDialog::TimingPostProcessor.default_size();
        let mut harness = Harness::builder()
            .with_size(def_sz)
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                if !inited {
                    ui.ctx().set_fonts(fonts.clone());
                    inited = true;
                }
                let mut g = state_ui.borrow_mut();
                let (ref mut h, ref mut s) = *g;
                let _ = show_active_dialog(ui, h, s, &cmds, None, &pal, &cat);
            });
        harness.run_steps(2);

        let left_widgets = [
            "Default",
            "Romaji",
            "Kanji",
            "MissingFontStyle",
            "All",
            "None",
        ];
        let right_widgets = [
            "Affect selection only",
            "Skip comment lines",
            "Enforce non-overlapping",
            "Add lead-in (ms)",
            "Add lead-out (ms)",
            "Max gap:",
            "Starts before:",
            "Starts after:",
            "Ends before:",
            "Ends after:",
            "Keyframe start before (ms)",
            "Keyframe start after (ms)",
            "Keyframe end before (ms)",
            "Keyframe end after (ms)",
        ];
        let left_max_x = left_widgets
            .iter()
            .map(|lbl| harness.get_by_label(lbl).rect().max.x)
            .fold(f32::NEG_INFINITY, f32::max);
        let right_min_x = right_widgets
            .iter()
            .map(|lbl| harness.get_by_label(lbl).rect().min.x)
            .fold(f32::INFINITY, f32::min);
        let right_max_x = right_widgets
            .iter()
            .map(|lbl| harness.get_by_label(lbl).rect().max.x)
            .fold(f32::NEG_INFINITY, f32::max);

        assert!(
            left_max_x < right_min_x,
            "TPP left styles column ({left_max_x}) overlapped right column ({right_min_x})"
        );
        assert!(
            right_max_x <= def_sz.x,
            "TPP right controls overflowed dialog width: {right_max_x} > {}",
            def_sz.x
        );

        let kf_labels = [
            "Starts before:",
            "Keyframe start before (ms)",
            "Starts after:",
            "Keyframe start after (ms)",
            "Ends before:",
            "Keyframe end before (ms)",
            "Ends after:",
            "Keyframe end after (ms)",
        ];
        let kf_rects: Vec<Rect> = kf_labels
            .iter()
            .map(|lbl| harness.get_by_label(lbl).rect())
            .collect();
        for (i, r) in kf_rects.iter().enumerate() {
            assert!(
                r.min.x >= right_min_x && r.max.x <= def_sz.x,
                "Keyframe rect {i} out of right column bounds: {r:?}"
            );
            for (j, other) in kf_rects.iter().enumerate().skip(i + 1) {
                assert!(
                    !r.intersects(*other),
                    "Keyframe rects {i} ({r:?}) and {j} ({other:?}) overlap"
                );
            }
        }

        // Clicking None clears selection; clicking Romaji selects only Romaji; clicking All clears filter.
        harness.get_by_label("None").click();
        harness.run();
        assert!(state.borrow().0.tpp_styles_none);
        assert_eq!(
            state.borrow().0.models.tpp.styles_filter,
            Vec::<String>::new()
        );

        harness.get_by_label("Romaji").click();
        harness.run();
        assert!(!state.borrow().0.tpp_styles_none);
        assert_eq!(state.borrow().0.models.tpp.styles_filter, vec!["Romaji"]);

        harness.get_by_label("All").click();
        harness.run();
        assert!(!state.borrow().0.tpp_styles_none);
        assert_eq!(
            state.borrow().0.models.tpp.styles_filter,
            Vec::<String>::new()
        );
    }

    #[test]
    fn shift_times_localizes_in_vi() {
        assert_vi_dialog_labels(
            ActiveDialog::ShiftTimes,
            &[
                "Thời gian:",
                "Khung hình:",
                "Tiến tới",
                "Lùi lại",
                "Tất cả các dòng",
                "Cả giờ đầu và giờ cuối",
                "Lịch sử (0 mục)",
            ],
            &[
                "Time:",
                "Frames:",
                "Forward",
                "Backward",
                "All rows",
                "Start and End times",
                "History (0 entries)",
            ],
        );
    }

    #[test]
    fn shift_times_stacks_times_vertically_stretches_history_and_widens_time_input() {
        use std::cell::RefCell;
        use std::rc::Rc;

        let pal = theme::palette(ThemeSpec::Dark);
        let cmds = CommandRegistry::new_default();
        let cat = Catalog::for_locale(Locale::En);
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());

        let mut host = DialogHostState::new();
        host.open = Some(ActiveDialog::ShiftTimes);
        let state = Rc::new(RefCell::new((host, AppSettings::default())));
        let state_ui = Rc::clone(&state);
        let mut inited = false;
        let def_sz = ActiveDialog::ShiftTimes.default_size();
        let mut harness = Harness::builder()
            .with_size(def_sz)
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                if !inited {
                    ui.ctx().set_fonts(fonts.clone());
                    inited = true;
                }
                let mut g = state_ui.borrow_mut();
                let (ref mut h, ref mut s) = *g;
                let _ = show_active_dialog(ui, h, s, &cmds, None, &pal, &cat);
            });
        harness.run_steps(2);

        let r_both = harness.get_by_label("Start and End times").rect();
        let r_start = harness.get_by_label("Start times only").rect();
        let r_end = harness.get_by_label("End times only").rect();
        assert!(
            r_both.max.y <= r_start.min.y + 1.0 && r_start.max.y <= r_end.min.y + 1.0,
            "Shift Times target radios must stack vertically: both={r_both:?}, start={r_start:?}, end={r_end:?}"
        );
        assert!(
            (r_both.min.x - r_start.min.x).abs() <= 2.0
                && (r_start.min.x - r_end.min.x).abs() <= 2.0,
            "Shift Times target radios misaligned horizontally"
        );

        let clr = harness.get_by_label("Clear").rect();
        assert!(
            clr.width() >= 200.0,
            "Shift Times Clear button must span full right column width, got {}",
            clr.width()
        );
        assert!(
            (clr.max.y - r_end.max.y).abs() <= 30.0,
            "Shift Times right history Clear button bottom ({}) must align near Times bottom ({})",
            clr.max.y,
            r_end.max.y
        );

        let time_input = harness
            .get_by(|n| n.role() == Role::TextInput && n.value().as_deref() == Some("0:00:00.00"))
            .rect();
        assert!(
            time_input.width() >= 118.0 && time_input.height() >= 23.0,
            "Shift Times time input must be widened (>=118x23) to avoid clipping, got {:?}",
            time_input.size()
        );
    }

    #[test]
    fn shift_times_overwrite_mask_handles_digits_ranges_rejects_backspace_and_paste() {
        // 1. Overwrite typing from index 0: '1', '2', '3' -> "1:23:00.00" (skips ':')
        let mut buf = "0:00:00.00".to_owned();
        let prev = buf.clone();
        buf.insert(0, '1');
        let c1 = apply_ass_time_overwrite_edit(&prev, &mut buf, Some((0, 0)));
        assert_eq!(buf, "1:00:00.00");
        assert_eq!(c1, 2);

        let prev = buf.clone();
        buf.insert(c1, '2');
        let c2 = apply_ass_time_overwrite_edit(&prev, &mut buf, Some((c1, c1)));
        assert_eq!(buf, "1:20:00.00");
        assert_eq!(c2, 3);

        let prev = buf.clone();
        buf.insert(c2, '3');
        let c3 = apply_ass_time_overwrite_edit(&prev, &mut buf, Some((c2, c2)));
        assert_eq!(buf, "1:23:00.00");
        assert_eq!(c3, 5);

        // 2. Typing '0' onto an existing '0' digit (e.g. idx 2) must stay at idx 2, not scan forward!
        let prev = "1:00:00.00".to_owned();
        let mut b0 = prev.clone();
        b0.insert(2, '0');
        let c_zero = apply_ass_time_overwrite_edit(&prev, &mut b0, Some((2, 2)));
        assert_eq!(b0, "1:00:00.00");
        assert_eq!(c_zero, 3);

        // 3. Rejects > '5' at minute-tens (2) and second-tens (5), and rejects non-digits
        for (idx, bad_ch) in [(2, '6'), (5, '9'), (0, 'a')] {
            let prev = "1:23:45.67".to_owned();
            let mut b = prev.clone();
            b.insert(idx, bad_ch);
            let c = apply_ass_time_overwrite_edit(&prev, &mut b, Some((idx, idx)));
            assert_eq!(b, "1:23:45.67", "bad char `{bad_ch}` at {idx} mutated mask");
            assert_eq!(c, idx);
        }

        // 4. Overwriting selected range [2..7] ("23:45") with single digit '4' resets range & places '4'
        let prev = "1:23:45.67".to_owned();
        let mut sel_buf = prev.clone();
        sel_buf.replace_range(2..7, "4");
        let sel_caret = apply_ass_time_overwrite_edit(&prev, &mut sel_buf, Some((2, 7)));
        assert_eq!(sel_buf, "1:40:00.67");
        assert_eq!(sel_caret, 3);

        // 5. Backspace and Delete replace digits with '0' and keep separators intact
        let prev = "1:23:45.67".to_owned();
        let mut backspace_buf = prev.clone();
        backspace_buf.remove(2); // Backspace from caret 3 deletes idx 2 ('2')
        let backspace_caret =
            apply_ass_time_overwrite_edit(&prev, &mut backspace_buf, Some((3, 3)));
        assert_eq!(backspace_buf, "1:03:45.67");
        assert_eq!(backspace_caret, 2);

        let mut colon_buf = prev.clone();
        colon_buf.remove(1); // Backspace right after ':' at caret 2 preserves ':'
        let colon_caret = apply_ass_time_overwrite_edit(&prev, &mut colon_buf, Some((2, 2)));
        assert_eq!(colon_buf, "1:23:45.67");
        assert_eq!(colon_caret, 1);

        let mut forward_del_buf = prev.clone();
        forward_del_buf.remove(5); // Delete at caret 5 removes '4'
        let forward_del_caret =
            apply_ass_time_overwrite_edit(&prev, &mut forward_del_buf, Some((5, 5)));
        assert_eq!(forward_del_buf, "1:23:05.67");
        assert_eq!(forward_del_caret, 6);

        // 6. Valid multi-char paste normalizes; invalid paste restores previous valid buffer
        let mut paste_buf = "0:05:10.5".to_owned();
        let _ = apply_ass_time_overwrite_edit("1:23:45.67", &mut paste_buf, Some((0, 10)));
        assert_eq!(paste_buf, "0:05:10.50");

        let mut invalid_paste_buf = "not_a_time".to_owned();
        let _ = apply_ass_time_overwrite_edit("1:23:45.67", &mut invalid_paste_buf, Some((0, 10)));
        assert_eq!(invalid_paste_buf, "1:23:45.67");
    }

    #[test]
    fn shift_times_ui_opens_with_caret_at_0_and_overwrites_live_typing() {
        use std::cell::RefCell;
        use std::rc::Rc;

        let pal = theme::palette(ThemeSpec::Dark);
        let cmds = CommandRegistry::new_default();
        let cat = Catalog::for_locale(Locale::En);
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());

        let mut host = DialogHostState::new();
        host.open = Some(ActiveDialog::ShiftTimes);
        let state = Rc::new(RefCell::new((host, AppSettings::default())));
        let state_ui = Rc::clone(&state);
        let mut inited = false;
        let mut harness = Harness::builder()
            .with_size(ActiveDialog::ShiftTimes.default_size())
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                if !inited {
                    ui.ctx().set_fonts(fonts.clone());
                    inited = true;
                }
                let mut g = state_ui.borrow_mut();
                let (ref mut h, ref mut s) = *g;
                let _ = show_active_dialog(ui, h, s, &cmds, None, &pal, &cat);
            });
        harness.run_steps(3);

        // Single-char typing from open caret index 0 overwrites "0:00:00.00" -> "1:23:00.00"
        for ch in ["1", "2", "3"] {
            harness
                .input_mut()
                .events
                .push(egui::Event::Text(ch.to_owned()));
            harness.run();
        }
        assert_eq!(state.borrow().0.shift_time_text, "1:23:00.00");
        assert_eq!(state.borrow().0.models.shift_times.time_cs, 498_000);
    }

    #[test]
    fn about_and_kanji_timer_render_and_localize() {
        use egui_kittest::kittest::Queryable as _;
        let pal = theme::palette(ThemeSpec::Dark);
        let cmds = CommandRegistry::new_default();
        let cat = Catalog::for_locale(Locale::En);
        assert_eq!(ActiveDialog::KanjiTimer.title(&cat), "Kanji Timer");
        assert!(!ActiveDialog::KanjiTimer.is_resizable());
        assert_eq!(
            ActiveDialog::SortLines.title(&cat),
            "Arrange Lines (Second Subtitles)"
        );

        let mut host = DialogHostState::new();
        host.open = Some(ActiveDialog::About);
        let mut settings = AppSettings::default();
        let mut h = Harness::builder()
            .with_size(Vec2::new(560.0, 320.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let _ = show_active_dialog(ui, &mut host, &mut settings, &cmds, None, &pal, &cat);
            });
        h.run();
        assert!(h.query_by_label("HLouis Sub Edit").is_some());
        assert!(h.query_by_label("Beta 18").is_some());
        assert!(
            h.query_by_label("Licensed under BSD-3-Clause. Third-party notices (FFmpeg/LGPLv2+, FFMS2, BestSource, libass, Hunspell, HarfBuzz, FriBidi, Lua 5.1) in THIRD_PARTY.md / licenses/.")
                .is_some()
        );
    }

    #[test]
    fn active_dialog_resizable_classification_matches_content() {
        assert!(!ActiveDialog::UnsavedChangesPrompt.is_resizable());
        assert!(!ActiveDialog::JumpTo.is_resizable());
        assert!(!ActiveDialog::ShiftTimes.is_resizable());
        assert!(!ActiveDialog::TimingPostProcessor.is_resizable());
        assert!(ActiveDialog::StyleManager.is_resizable());
        assert!(ActiveDialog::Preferences.is_resizable());
        assert!(ActiveDialog::Export.is_resizable());
        assert!(!ActiveDialog::Find.is_resizable());
        assert!(!ActiveDialog::FindReplace.is_resizable());
        assert!(!ActiveDialog::Resample.is_resizable());
        assert!(ActiveDialog::StylingAssistant.is_resizable());
        assert!(ActiveDialog::TranslationAssistant.is_resizable());
        assert!(ActiveDialog::Help(HelpTopic::Export).is_resizable());
    }

    fn assert_vi_dialog_labels(dlg: ActiveDialog, expected: &[&str], leaked: &[&str]) {
        let pal = theme::palette(ThemeSpec::Dark);
        let cmds = CommandRegistry::new_default();
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
        let cat_vi = Catalog::for_locale(Locale::Vi);

        let mut host = DialogHostState::new();
        host.open = Some(dlg);
        let mut settings = AppSettings::default();
        let mut inited = false;
        let mut harness = Harness::builder()
            .with_size(Vec2::new(560.0, 320.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                if !inited {
                    ui.ctx().set_fonts(fonts.clone());
                    inited = true;
                }
                let _ =
                    show_active_dialog(ui, &mut host, &mut settings, &cmds, None, &pal, &cat_vi);
            });
        harness.run();
        for lbl in expected {
            assert!(
                harness.query_by_label(lbl).is_some(),
                "missing Vietnamese label {lbl:?} in {dlg:?}"
            );
        }
        for lbl in leaked {
            assert!(
                harness.query_by_label(lbl).is_none(),
                "English leak {lbl:?} still present in Vietnamese {dlg:?}"
            );
        }
    }

    #[test]
    fn find_replace_localizes_in_vi() {
        assert_vi_dialog_labels(
            ActiveDialog::FindReplace,
            &[
                "Tìm nội dung:",
                "Thay bằng:",
                "Trong trường",
                "Giới hạn",
                "Tất cả các dòng",
                "Các dòng đang chọn",
                "Nội dung",
                "Kiểu (Style)",
                "Nhân vật",
                "Hiệu ứng",
                "Phân biệt hoa/thường",
                "Dùng biểu thức chính quy (Regex)",
                "Bỏ qua dòng ghi chú",
                "Bỏ qua thẻ override",
                "Tìm tiếp",
                "Thay tiếp",
                "Thay tất cả",
                "Hủy",
            ],
            &[
                "Find what:",
                "Replace with:",
                "In Field",
                "Limit to",
                "All rows",
                "Selected rows",
                "Style",
                "Actor",
                "Effect",
                "Match case",
                "Use regular expressions",
                "Skip Comments",
                "Skip Override Tags",
                "Find next",
                "Replace Next",
                "Replace all",
                "Cancel",
            ],
        );
    }

    #[test]
    fn find_dialog_only_shows_find_next_and_cancel_and_localizes_in_vi() {
        assert_vi_dialog_labels(
            ActiveDialog::Find,
            &[
                "Tìm nội dung:",
                "Trong trường",
                "Giới hạn",
                "Phân biệt hoa/thường",
                "Dùng biểu thức chính quy (Regex)",
                "Bỏ qua dòng ghi chú",
                "Bỏ qua thẻ override",
                "Tìm tiếp",
                "Hủy",
            ],
            &[
                "Find what:",
                "Replace with:",
                "Thay bằng:",
                "Replace Next",
                "Thay tiếp",
                "Replace all",
                "Thay tất cả",
                "Cancel",
            ],
        );
    }

    #[test]
    fn resample_manual_symmetrical_and_help_actions_work() {
        use std::rc::Rc;

        let pal = theme::palette(ThemeSpec::Dark);
        let cmds = CommandRegistry::new_default();
        let cat = Catalog::for_locale(Locale::En);
        let state = Rc::new(RefCell::new((
            DialogHostState::new(),
            AppSettings::default(),
            None::<DialogAction>,
        )));
        {
            let mut g = state.borrow_mut();
            g.0.open = Some(ActiveDialog::Resample);
            g.0.models.resample.margin_left = 12;
            g.0.models.resample.margin_top = 8;
        }
        let state_ui = Rc::clone(&state);
        let mut harness = Harness::builder()
            .with_size(Vec2::new(560.0, 440.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let mut g = state_ui.borrow_mut();
                let (ref mut h, ref mut s, ref mut last) = *g;
                if let Some(act) = show_active_dialog(ui, h, s, &cmds, None, &pal, &cat) {
                    *last = Some(act);
                }
            });
        harness.run();
        harness.get_by_label("Manual").click();
        harness.run();
        assert!(state.borrow().0.resample_extra.manual_ar);
        harness.get_by_label("Help").click();
        harness.run();
        assert_eq!(
            state.borrow().2,
            Some(DialogAction::OpenHelp(HelpTopic::ResampleResolution))
        );
    }

    #[test]
    fn styling_assistant_and_translation_assistant_emit_actions_and_localize() {
        use std::rc::Rc;

        let pal = theme::palette(ThemeSpec::Dark);
        let cmds = CommandRegistry::new_default();
        let cat = Catalog::for_locale(Locale::En);

        let sa_state = Rc::new(RefCell::new((
            DialogHostState::new(),
            AppSettings::default(),
            None::<DialogAction>,
        )));
        {
            let mut g = sa_state.borrow_mut();
            g.0.open = Some(ActiveDialog::StylingAssistant);
            g.0.styling_assistant.available_styles = vec!["Default".to_owned(), "Sign".to_owned()];
            g.0.styling_assistant.current_line_text = "Sample line".to_owned();
        }
        let sa_ui = Rc::clone(&sa_state);
        let pal_sa = pal.clone();
        let cmds_sa = cmds.clone();
        let cat_sa = cat.clone();
        let mut sa_harness = Harness::builder()
            .with_size(Vec2::new(560.0, 440.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let mut g = sa_ui.borrow_mut();
                let (ref mut h, ref mut s, ref mut last) = *g;
                if let Some(act) = show_active_dialog(ui, h, s, &cmds_sa, None, &pal_sa, &cat_sa) {
                    *last = Some(act);
                }
            });
        sa_harness.run();
        sa_harness.get_by_label("Sign").click();
        sa_harness.run();
        assert_eq!(sa_state.borrow().0.styling_assistant.set_style_buf, "Sign");
        sa_harness.get_by_label("Play Audio").click();
        sa_harness.run();
        assert_eq!(sa_state.borrow().2, Some(DialogAction::StylingPlayAudio));
        sa_harness.get_by_label("Help").click();
        sa_harness.run();
        assert_eq!(
            sa_state.borrow().2,
            Some(DialogAction::OpenHelp(HelpTopic::StylingAssistant))
        );

        let ta_state = Rc::new(RefCell::new((
            DialogHostState::new(),
            AppSettings::default(),
            None::<DialogAction>,
        )));
        {
            let mut g = ta_state.borrow_mut();
            g.0.open = Some(ActiveDialog::TranslationAssistant);
            g.0.translation_assistant.original_text = r"{\pos(100,200)}Hello".to_owned();
            g.0.translation_assistant.plain_original = "Hello".to_owned();
        }
        let ta_ui = Rc::clone(&ta_state);
        let mut ta_harness = Harness::builder()
            .with_size(Vec2::new(560.0, 460.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let mut g = ta_ui.borrow_mut();
                let (ref mut h, ref mut s, ref mut last) = *g;
                if let Some(act) = show_active_dialog(ui, h, s, &cmds, None, &pal, &cat) {
                    *last = Some(act);
                }
            });
        ta_harness.run();
        ta_harness.get_by_label("Play Video").click();
        ta_harness.run();
        assert_eq!(
            ta_state.borrow().2,
            Some(DialogAction::TranslationPlayVideo)
        );

        assert_vi_dialog_labels(
            ActiveDialog::TranslationAssistant,
            &[
                "Bản gốc",
                "Bản dịch",
                "Phím tắt",
                "Bật xem trước",
                "Phát âm thanh",
                "Phát video",
            ],
            &[
                "Original",
                "Translation",
                "Keys",
                "Enable preview",
                "Play Audio",
                "Play Video",
            ],
        );

        assert_eq!(
            split_leading_override_tags(r"{\pos(100,200)}{\fad(10,10)}Hello {\i1}world"),
            (r"{\pos(100,200)}{\fad(10,10)}", r"Hello {\i1}world")
        );
        assert_eq!(split_leading_override_tags("{unclosed"), ("", "{unclosed"));
    }

    #[test]
    fn find_and_replace_match_compact_sizes_horizontal_radios_and_hide_idle_hint() {
        use egui_kittest::kittest::Queryable as _;
        let find_sz = ActiveDialog::Find.default_size();
        let rep_sz = ActiveDialog::FindReplace.default_size();
        assert!((find_sz.x - 476.0).abs() < f32::EPSILON);
        assert!((find_sz.y - 205.0).abs() < f32::EPSILON);
        assert!((rep_sz.x - 476.0).abs() < f32::EPSILON);
        assert!((rep_sz.y - 235.0).abs() < f32::EPSILON);
        assert!((ActiveDialog::StyleManager.default_size().x - 848.0).abs() < f32::EPSILON);
        assert!((ActiveDialog::StyleManager.default_size().y - 477.0).abs() < f32::EPSILON);
        assert!(!ActiveDialog::DummyVideo.is_resizable());

        let pal = theme::palette(ThemeSpec::Dark);
        let cmds = CommandRegistry::new_default();
        let cat = Catalog::for_locale(Locale::En);
        assert_eq!(
            ActiveDialog::HlouisSelectByStyle.title(&cat),
            "Select Lines by Style"
        );
        assert_eq!(
            ActiveDialog::HlouisCleanWhitespace.title(&cat),
            "Clean Text & Punctuation"
        );
        let mut host = DialogHostState::new();
        host.open = Some(ActiveDialog::Find);
        let mut settings = AppSettings::default();
        let mut h = Harness::builder()
            .with_size(find_sz)
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let _ = show_active_dialog(ui, &mut host, &mut settings, &cmds, None, &pal, &cat);
            });
        h.run();
        assert!(
            h.query_by_label("Enter search text to find.").is_none(),
            "idle Find dialog must not show permanent bottom hint"
        );
        assert!(
            h.query_by_label("Enter search text to find or replace.")
                .is_none(),
            "idle Find dialog must not show permanent bottom hint"
        );
        // Verify In Field (4 radios) and Limit to (2 radios) are visible horizontally.
        for lbl in [
            "Text",
            "Style",
            "Actor",
            "Effect",
            "All rows",
            "Selected rows",
        ] {
            assert!(h.query_by_label(lbl).is_some(), "missing radio `{lbl}`");
        }
    }

    #[test]
    fn dialog_host_state_defaults_kara_run_doctor_first_to_false() {
        assert!(
            !DialogHostState::default().kara_run_doctor_first,
            "Karaoke Templater must run without Template Doctor aborting by default"
        );
    }

    #[test]
    fn select_dialog_matches_aegisub_groups_footer_and_keep_open_apply() {
        use egui_kittest::kittest::Queryable as _;
        use std::cell::RefCell;
        use std::rc::Rc;

        let pal = theme::palette(ThemeSpec::Dark);
        let cmds = CommandRegistry::new_default();
        let cat = Catalog::for_locale(Locale::En);
        assert_eq!(ActiveDialog::SelectLines.title(&cat), "Select");
        let vi = Catalog::for_locale(Locale::Vi);
        assert_eq!(ActiveDialog::SelectLines.title(&vi), "Chọn dòng");
        assert!(!ActiveDialog::SelectLines.is_resizable());
        assert_eq!(
            ActiveDialog::SelectLines.default_size(),
            Vec2::new(360.0, 495.0)
        );

        let state = Rc::new(RefCell::new((
            DialogHostState::new(),
            AppSettings::default(),
            None::<DialogAction>,
        )));
        state.borrow_mut().0.open = Some(ActiveDialog::SelectLines);
        let state_ui = Rc::clone(&state);
        let mut h = Harness::builder()
            .with_size(ActiveDialog::SelectLines.default_size())
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let mut g = state_ui.borrow_mut();
                let (ref mut host, ref mut settings, ref mut last) = *g;
                if let Some(act) = show_active_dialog(ui, host, settings, &cmds, None, &pal, &cat) {
                    *last = Some(act);
                }
            });
        h.run();

        for group in [
            "Match",
            "Mode",
            "In Field",
            "Match dialogues/comments",
            "Action",
            "Matches",
            "Doesn't Match",
            "Match case",
            "Exact match",
            "Contains",
            "Regular Expression match",
            "Dialogues",
            "Comments",
            "Set selection",
            "Add to selection",
            "Subtract from selection",
            "Intersect with selection",
            "Apply",
            "Help",
        ] {
            assert!(
                h.query_by_label(group).is_some(),
                "missing Select label `{group}`"
            );
        }

        h.get_by_label("Apply").click();
        h.run();
        assert_eq!(
            state.borrow().2,
            Some(DialogAction::ApplySelectLinesKeepOpen)
        );
        assert_eq!(
            state.borrow().0.open,
            Some(ActiveDialog::SelectLines),
            "Apply must keep Select dialog open"
        );

        state.borrow_mut().2 = None;
        h.get_by_label("Help").click();
        h.run();
        assert_eq!(
            state.borrow().2,
            Some(DialogAction::OpenHelp(HelpTopic::SelectLines))
        );
    }

    #[test]
    fn transform_fps_frame_check_and_update_dialogs_emit_expected_actions() {
        use egui_kittest::kittest::Queryable as _;
        use std::cell::RefCell;
        use std::rc::Rc;

        let pal = theme::palette(ThemeSpec::Dark);
        let cmds = CommandRegistry::new_default();
        let cat = Catalog::for_locale(Locale::En);
        let state = Rc::new(RefCell::new((
            DialogHostState::new(),
            AppSettings::default(),
            None::<DialogAction>,
        )));
        let state_ui = Rc::clone(&state);
        let mut h = Harness::builder()
            .with_size(Vec2::new(620.0, 440.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let mut g = state_ui.borrow_mut();
                let (ref mut host, ref mut settings, ref mut last) = *g;
                if let Some(act) = show_active_dialog(ui, host, settings, &cmds, None, &pal, &cat) {
                    *last = Some(act);
                }
            });

        // 1. Transform Framerate
        state.borrow_mut().0.open = Some(ActiveDialog::TransformFramerate);
        h.run();
        h.get_by_label("Reverse (swap Input/Output)").click();
        h.run();
        assert!((state.borrow().0.transform_fps.input_fps - 25.0).abs() < 1e-4);
        h.get_by_label("OK").click();
        h.run();
        assert_eq!(
            state.borrow().2,
            Some(DialogAction::ApplyTransformFramerate)
        );

        // 2. Frame Check
        {
            let mut g = state.borrow_mut();
            g.2 = None;
            g.0.frame_check.video_loaded = true;
            g.0.open = Some(ActiveDialog::FrameCheck);
        }
        h.run();
        h.get_by_label("Run Check").click();
        h.run();
        assert_eq!(state.borrow().2, Some(DialogAction::RunFrameCheck));

        // 3. Update Checker (opt-in disabled initially -> enable -> Check Now)
        {
            let mut g = state.borrow_mut();
            g.2 = None;
            g.0.open = Some(ActiveDialog::UpdateChecker);
        }
        h.run();
        assert!(!state.borrow().0.update_checker.dialog.opt_in);
        h.get_by_label("Enable optional update checks (GitHub Releases)")
            .click();
        h.run();
        assert!(state.borrow().0.update_checker.dialog.opt_in);
        h.get_by_label("Check Now").click();
        h.run();
        assert_eq!(state.borrow().2, Some(DialogAction::CheckUpdatesNow));
    }

    #[test]
    fn find_and_replace_dialog_width_stays_bounded_across_20_frames() {
        use std::cell::RefCell;
        use std::rc::Rc;

        let pal = theme::palette(ThemeSpec::Dark);
        let cmds = CommandRegistry::new_default();
        for (dlg, locale, query, use_regex) in [
            (
                ActiveDialog::FindReplace,
                Locale::En,
                "([A-Za-z0-9_]+".repeat(8),
                true,
            ),
            (
                ActiveDialog::FindReplace,
                Locale::Vi,
                "Tìm chuỗi rất dài có thể làm giãn hộp thoại nếu không khóa chiều rộng".to_owned(),
                false,
            ),
            (
                ActiveDialog::Find,
                Locale::Vi,
                "chuỗi tìm kiếm".to_owned(),
                false,
            ),
        ] {
            let cat = Catalog::for_locale(locale);
            let mut host = DialogHostState::new();
            host.open = Some(dlg);
            host.models.find_replace.query = query;
            host.models.find_replace.replacement = "replacement".repeat(6);
            host.models.find_replace.use_regex = use_regex;
            let state = Rc::new(RefCell::new((
                host,
                AppSettings::default(),
                Vec::<f32>::new(),
            )));
            let state_ui = Rc::clone(&state);
            let def_sz = dlg.default_size();
            let pal_c = pal.clone();
            let cmds_c = cmds.clone();
            let font_defs = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
            let mut fonts_set = false;
            let mut h = Harness::builder()
                .with_size(Vec2::new(960.0, 540.0))
                .with_accessibility_check(false)
                .build_ui(move |ui| {
                    if !fonts_set {
                        ui.ctx().set_fonts(font_defs.clone());
                        fonts_set = true;
                    }
                    let mut g = state_ui.borrow_mut();
                    let (ref mut host, ref mut settings, ref mut widths) = *g;
                    let title = dlg.title(&cat).clone();
                    let (_, _) = ui_theme::show_modal_dialog_window(
                        ui.ctx(),
                        ui.make_persistent_id(("test_find_rep", dlg)),
                        &title,
                        "Close",
                        def_sz,
                        dlg.is_resizable(),
                        &pal_c,
                        |ui| {
                            widths.push(ui.available_width());
                            let _ =
                                show_active_dialog(ui, host, settings, &cmds_c, None, &pal_c, &cat);
                        },
                    );
                });
            for _ in 0..20 {
                h.run();
            }
            let widths = &state.borrow().2;
            let first = widths[0];
            let last = *widths.last().expect("at least 20 frames");
            assert!(
                last <= 460.0 && (last - first).abs() <= 4.0,
                "dialog {dlg:?} ({locale:?}) width drifted across frames: first={first}, last={last}, all={widths:?}"
            );
        }
    }

    #[test]
    fn p1_4_p1_5_dialog_caches_populate_and_partial_eq_ignores_caches() {
        let pal = theme::palette(ThemeSpec::Dark);
        let cmds = CommandRegistry::new_default();
        let cat = Catalog::for_locale(Locale::En);
        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(640.0, 480.0));

        let mut host = DialogHostState::new();
        host.transform_fps.input_fps = 24.0;
        host.transform_fps.output_fps = 25.0;
        host.frame_check.has_run = true;
        host.frame_check.checked_events = 10;
        host.frame_check.checked_boundaries = 20;
        host.frame_check.mismatches.push(FrameCheckRow {
            line_num: 1,
            boundary: "start".to_owned(),
            frame: 42,
            verdict: "mismatch".to_owned(),
        });
        host.styling_assistant.available_styles = vec!["Default".to_owned(), "Alt".to_owned()];
        host.styling_assistant.set_style_buf = "Al".to_owned();
        host.translation_assistant.original_text = r"{\pos(100,200)}Hello".to_owned();
        host.translation_assistant.plain_original = "Hello".to_owned();

        let reference = host.clone();
        let mut settings = AppSettings::default();
        for dlg in [
            ActiveDialog::TransformFramerate,
            ActiveDialog::FrameCheck,
            ActiveDialog::StylingAssistant,
            ActiveDialog::TranslationAssistant,
        ] {
            host.open = Some(dlg);
            for _ in 0..2 {
                let mut out = ctx.run_ui(
                    egui::RawInput {
                        screen_rect: Some(screen),
                        ..Default::default()
                    },
                    |ui| {
                        let _ = show_active_dialog(
                            ui,
                            &mut host,
                            &mut settings,
                            &cmds,
                            None,
                            &pal,
                            &cat,
                        );
                    },
                );
                out.textures_delta.clear();
            }
        }
        host.open = None;
        assert_eq!(host.transform_fps, reference.transform_fps);
        assert_eq!(host.frame_check, reference.frame_check);
        assert_eq!(host.styling_assistant, reference.styling_assistant);
        assert_eq!(host.translation_assistant, reference.translation_assistant);
    }

    #[test]
    fn focused_cancel_button_enter_closes_instead_of_applying() {
        use egui_kittest::Harness;
        use egui_kittest::kittest::Queryable as _;
        use std::cell::RefCell;
        use std::rc::Rc;

        let cat = Catalog::for_locale(Locale::En);
        let pal = theme::palette(ThemeSpec::Dark);
        let pal2 = pal.clone();
        let cmds = CommandRegistry::new_default();
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());

        // Shift Times: focus Cancel button via Tab / focus request and press Enter.
        {
            let mut host = DialogHostState::new();
            host.open = Some(ActiveDialog::ShiftTimes);
            let st = Rc::new(RefCell::new((
                host,
                AppSettings::default(),
                None::<DialogAction>,
            )));
            let st_ui = Rc::clone(&st);
            let cat_c = cat.clone();
            let cmds_c = cmds.clone();
            let mut inited = false;
            let mut h = Harness::builder()
                .with_size(Vec2::new(600.0, 400.0))
                .with_accessibility_check(false)
                .build_ui(move |ui| {
                    if !inited {
                        ui.ctx().set_fonts(fonts.clone());
                        inited = true;
                    }
                    let mut g = st_ui.borrow_mut();
                    let (ref mut host_ref, ref mut settings_ref, ref mut last) = *g;
                    if let Some(act) =
                        show_active_dialog(ui, host_ref, settings_ref, &cmds_c, None, &pal, &cat_c)
                    {
                        *last = Some(act);
                    }
                });
            h.run();
            h.get_by_label("Cancel").focus();
            h.run();
            h.key_press(egui::Key::Enter);
            h.run();
            assert_eq!(
                st.borrow().2,
                Some(DialogAction::Close),
                "Enter on focused Cancel button must emit Close, not ApplyShiftTimes"
            );
        }

        // Translation Assistant: focus Cancel button and press Enter -> Close, not TranslationCommitNext.
        {
            let mut host = DialogHostState::new();
            host.open = Some(ActiveDialog::TranslationAssistant);
            host.translation_assistant.original_text = "Line 1".to_owned();
            let st = Rc::new(RefCell::new((
                host,
                AppSettings::default(),
                None::<DialogAction>,
            )));
            let st_ui = Rc::clone(&st);
            let cat_c = cat;
            let mut h = Harness::builder()
                .with_size(Vec2::new(600.0, 440.0))
                .with_accessibility_check(false)
                .build_ui(move |ui| {
                    let mut g = st_ui.borrow_mut();
                    let (ref mut host_ref, ref mut settings_ref, ref mut last) = *g;
                    if let Some(act) =
                        show_active_dialog(ui, host_ref, settings_ref, &cmds, None, &pal2, &cat_c)
                    {
                        *last = Some(act);
                    }
                });
            h.run();
            h.get_by_label("Cancel").focus();
            h.run();
            h.key_press(egui::Key::Enter);
            h.run();
            assert_eq!(
                st.borrow().2,
                Some(DialogAction::Close),
                "Enter on focused Cancel button must emit Close, not TranslationCommitNext"
            );
        }
    }

    #[test]
    fn choose_audio_track_dialog_formats_tracks_supports_arrow_keys_double_click_ok_cancel_and_esc()
    {
        use std::cell::RefCell;
        use std::rc::Rc;

        let cat = Catalog::for_locale(Locale::En);
        let pal = theme::palette(ThemeSpec::Dark);
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());

        let mut host = DialogHostState::new();
        host.open = Some(ActiveDialog::ChooseAudioTrack);
        host.choose_audio_track = ChooseAudioTrackState {
            tracks: vec![
                ChooseAudioTrackItem {
                    stream_index: 1,
                    codec: "eac3".to_owned(),
                    language: "jpn".to_owned(),
                    title: String::new(),
                    fallback_label: String::new(),
                },
                ChooseAudioTrackItem {
                    stream_index: 2,
                    codec: "eac3".to_owned(),
                    language: "eng".to_owned(),
                    title: "Commentary".to_owned(),
                    fallback_label: String::new(),
                },
                ChooseAudioTrackItem {
                    stream_index: 3,
                    codec: String::new(),
                    language: String::new(),
                    title: String::new(),
                    fallback_label: "Fallback Track Label".to_owned(),
                },
            ],
            selected_idx: 0,
        };

        let st = Rc::new(RefCell::new((
            host,
            AppSettings::default(),
            None::<DialogAction>,
        )));
        let st_ui = Rc::clone(&st);
        let cat_c = cat.clone();
        let pal_c = pal.clone();
        let cmds_c = CommandRegistry::new_default();
        let fonts_c = fonts.clone();
        let mut inited = false;
        let mut harness = Harness::builder()
            .with_size(Vec2::new(460.0, 240.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                if !inited {
                    ui.ctx().set_fonts(fonts_c.clone());
                    inited = true;
                }
                let mut g = st_ui.borrow_mut();
                let (ref mut h, ref mut s, ref mut last) = *g;
                if let Some(act) = show_active_dialog(ui, h, s, &cmds_c, None, &pal_c, &cat_c) {
                    *last = Some(act);
                }
            });
        harness.run();
        assert!(harness.query_by_label("Track 01: eac3 - [jpn]").is_some());
        assert!(
            harness
                .query_by_label("Track 02: eac3 - [eng] - Commentary")
                .is_some()
        );
        assert!(harness.query_by_label("Fallback Track Label").is_some());

        // ArrowDown + Enter confirms Track 02 (stream_index 2).
        harness.key_press(egui::Key::ArrowDown);
        harness.run();
        assert_eq!(st.borrow().0.choose_audio_track.selected_idx, 1);
        harness.key_press(egui::Key::Enter);
        harness.run();
        assert_eq!(st.borrow().2, Some(DialogAction::ConfirmAudioTrack(2)));
        assert_eq!(st.borrow().0.open, None);

        // Esc emits CancelAudioTrack and closes dialog.
        {
            let mut g = st.borrow_mut();
            g.0.open = Some(ActiveDialog::ChooseAudioTrack);
            g.0.choose_audio_track.selected_idx = 0;
            g.2 = None;
        }
        harness.run();
        harness.key_press(egui::Key::Escape);
        harness.run();
        assert_eq!(st.borrow().2, Some(DialogAction::CancelAudioTrack));
        assert_eq!(st.borrow().0.open, None);
    }

    #[test]
    fn custom_aspect_ratio_parses_decimals_and_ratios_and_rejects_invalid_values() {
        assert!((parse_custom_aspect_ratio("2.39").expect("2.39") - 2.39).abs() < 1e-6);
        assert!((parse_custom_aspect_ratio("16:9").expect("16:9") - (16.0 / 9.0)).abs() < 1e-6);
        assert!((parse_custom_aspect_ratio("21/9").expect("21/9") - (21.0 / 9.0)).abs() < 1e-6);
        assert_eq!(parse_custom_aspect_ratio("0"), None);
        assert_eq!(parse_custom_aspect_ratio("-16:9"), None);
        assert_eq!(parse_custom_aspect_ratio("abc"), None);
        assert_eq!(parse_custom_aspect_ratio("16:0"), None);
    }

    #[test]
    fn parse_ass_time_ms_guards_non_ascii_and_i64_overflow() {
        // Non-ASCII multi-byte UTF-8 characters before separators must never panic on slicing.
        assert_eq!(parse_ass_time_ms("á:00:00.00"), None);
        assert_eq!(parse_ass_time_ms("0:á0:00.00"), None);
        assert_eq!(parse_ass_time_ms("0:00:á0.00"), None);
        assert_eq!(parse_ass_time_ms("0:00:00.0á"), None);
        assert_eq!(parse_ass_time_ms("12:34:56.\u{20AC}0"), None);

        // Overflowing hours must return None cleanly via checked arithmetic.
        assert_eq!(parse_ass_time_ms("9999999999999999:00:00.00"), None);
        assert_eq!(parse_ass_time_ms("2562047788015216:00:00.00"), None);

        // Standard and >= 10h timestamps parse cleanly.
        assert_eq!(parse_ass_time_ms("0:01:02.03"), Some(62_030));
        assert_eq!(
            parse_ass_time_ms("12:34:56.78"),
            Some(12 * 3_600_000 + 34 * 60_000 + 56 * 1_000 + 780)
        );
    }

    #[test]
    fn ass_time_overwrite_edit_supports_ten_plus_hour_timestamps() {
        let mut buf = "192:34:56.78".to_owned();
        let caret = apply_ass_time_overwrite_edit("12:34:56.78", &mut buf, Some((1, 1)));
        assert_eq!(buf, "19:34:56.78");
        // Overwriting byte 1 auto-advances past `:` onto minutes (index 3).
        assert_eq!(caret, 3);

        // Editing centiseconds digit inside an 11-char >=10h timestamp keeps full length.
        let mut buf_cs = "12:34:56.798".to_owned();
        let caret_cs = apply_ass_time_overwrite_edit("12:34:56.78", &mut buf_cs, Some((10, 10)));
        assert_eq!(buf_cs, "12:34:56.79");
        assert_eq!(caret_cs, 11);
    }

    #[test]
    fn jump_to_enter_with_invalid_input_stays_open_without_jumping() {
        use egui_kittest::Harness;
        use egui_kittest::kittest::Queryable as _;
        use std::cell::RefCell;
        use std::rc::Rc;

        let pal = theme::palette(ThemeSpec::Dark);
        let cat = Catalog::for_locale(Locale::En);
        let cmds = CommandRegistry::new_default();
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
        let mut host = DialogHostState::new();
        host.open = Some(ActiveDialog::JumpTo);
        host.models.jump_to.mode = dialogs_model::JumpToMode::Frame;
        host.models.jump_to.frame = 42;
        host.jump_to_synced_frame = 42;
        host.jump_to_frame_text = "42".to_owned();

        let state = Rc::new(RefCell::new((
            host,
            AppSettings::default(),
            None::<DialogAction>,
        )));
        let st_ui = Rc::clone(&state);
        let mut inited = false;
        let mut harness = Harness::builder()
            .with_size(Vec2::new(420.0, 260.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                if !inited {
                    ui.ctx().set_fonts(fonts.clone());
                    inited = true;
                }
                let mut g = st_ui.borrow_mut();
                let (ref mut h, ref mut s, ref mut act) = *g;
                if let Some(a) = show_active_dialog(ui, h, s, &cmds, None, &pal, &cat) {
                    *act = Some(a);
                }
            });
        harness.run();

        // Focus frame input, inject invalid text, and press Enter.
        let frame_input = harness.get_by_role_and_label(egui::accesskit::Role::TextInput, "Frame:");
        frame_input.click();
        harness.run();
        {
            let mut g = state.borrow_mut();
            g.0.jump_to_frame_text = "abc".to_owned();
        }
        harness.key_press(egui::Key::Enter);
        harness.run();
        {
            let g = state.borrow();
            assert_eq!(g.2, None, "invalid JumpTo Enter must not emit action");
            assert_eq!(g.0.open, Some(ActiveDialog::JumpTo));
        }

        // Empty time input on Enter must also stay open without jumping to frame 0.
        {
            let mut g = state.borrow_mut();
            g.0.models.jump_to.mode = dialogs_model::JumpToMode::Time;
            g.0.jump_to_time_text.clear();
        }
        harness.key_press(egui::Key::Enter);
        harness.run();
        {
            let g = state.borrow();
            assert_eq!(g.2, None, "empty JumpTo time Enter must not emit action");
            assert_eq!(g.0.open, Some(ActiveDialog::JumpTo));
        }
    }

    #[test]
    fn tpp_drag_accumulates_fractional_deltas() {
        let mut accum = 0.0_f32;
        let mut val = 100_u32;
        // Multiple small sub-1ms steps (0.4 * 5 = 2.0 -> +2 ms total instead of 0!).
        let mut any_changed = false;
        for _ in 0..5 {
            if accumulate_ms_drag(&mut accum, &mut val, 0.4_f32) {
                any_changed = true;
            }
        }
        assert!(any_changed);
        assert_eq!(val, 102);

        // Negative small steps subtract accurately across frames.
        for _ in 0..5 {
            let _ = accumulate_ms_drag(&mut accum, &mut val, -0.4_f32);
        }
        assert_eq!(val, 100);
    }

    #[test]
    fn style_editor_localizes_apply_and_empty_name_warning_in_vi() {
        use egui_kittest::Harness;
        use egui_kittest::kittest::Queryable as _;
        use std::cell::RefCell;
        use std::rc::Rc;

        let pal = theme::palette(ThemeSpec::Dark);
        let cat_vi = Catalog::for_locale(Locale::Vi);
        let cmds = CommandRegistry::new_default();
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
        let mut host = DialogHostState::new();
        host.open = Some(ActiveDialog::StyleEditor);
        host.style_editor.name.clear();

        let state = Rc::new(RefCell::new((host, AppSettings::default())));
        let st_ui = Rc::clone(&state);
        let cat_c = cat_vi.clone();
        let mut inited = false;
        let mut harness = Harness::builder()
            .with_size(Vec2::new(620.0, 560.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                if !inited {
                    ui.ctx().set_fonts(fonts.clone());
                    inited = true;
                }
                let mut g = st_ui.borrow_mut();
                let (ref mut h, ref mut s) = *g;
                let _ = show_active_dialog(ui, h, s, &cmds, None, &pal, &cat_c);
            });
        harness.run();

        let vi_apply = cat_vi.get("btn-apply").unwrap_or("Áp dụng");
        assert!(harness.query_by_label("Apply").is_none());
        harness.get_by_label(vi_apply).click();
        harness.run();

        let expected_err = cat_vi
            .get("dlg-style-ed-invalid-name")
            .unwrap_or("Tên kiểu không được để trống.");
        assert!(harness.query_by_label(expected_err).is_some());
    }

    #[test]
    fn g7_resample_ycbcr_none_displays_localized_text_but_keeps_ass_tokens() {
        use egui_kittest::kittest::By;
        use std::cell::RefCell;
        use std::rc::Rc;

        for (locale, display) in [(Locale::En, "None"), (Locale::Vi, "Không chỉ định")] {
            let pal = theme::palette(ThemeSpec::Dark);
            let cat = Catalog::for_locale(locale);
            let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
            let mut host = DialogHostState::new();
            host.resample_extra.source_ycbcr_matrix.clear();
            host.models.resample.ycbcr_matrix = Some("None".to_owned());
            let model = Rc::new(RefCell::new(host));
            let model_ui = Rc::clone(&model);
            let mut inited = false;
            let mut h = Harness::builder()
                .with_size(Vec2::new(740.0, 660.0))
                .with_accessibility_check(false)
                .build_ui(move |ui| {
                    if !inited {
                        ui.ctx().set_fonts(fonts.clone());
                        inited = true;
                    }
                    let _ = assistants::show_resample_dialog(
                        ui,
                        &mut model_ui.borrow_mut(),
                        &pal,
                        &cat,
                    );
                });
            h.run_steps(6);

            let localized = h
                .query_all(
                    By::new()
                        .role(egui::accesskit::Role::ComboBox)
                        .value(display),
                )
                .count();
            assert_eq!(localized, 2, "both YCbCr boxes must display {display:?}");
            assert_eq!(model.borrow().resample_extra.source_ycbcr_matrix, "");
            assert_eq!(
                model.borrow().models.resample.ycbcr_matrix.as_deref(),
                Some("None")
            );
        }
    }

    #[test]
    fn crash_recovery_selects_second_candidate_and_stays_open_on_recover() {
        use egui_kittest::Harness;
        use egui_kittest::kittest::Queryable as _;
        use std::cell::RefCell;
        use std::rc::Rc;

        let pal = theme::palette(ThemeSpec::Dark);
        let cat = Catalog::for_locale(Locale::En);
        let cmds = CommandRegistry::new_default();
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
        let mut host = DialogHostState::new();
        host.open = Some(ActiveDialog::CrashRecovery);
        host.recovery_files = vec![
            "main.autosave.ass (2026-01-01 10:00, 12 lines)".to_owned(),
            "second.autosave.ass (2026-01-01 10:05, 8 lines)".to_owned(),
        ];
        assert_eq!(host.recovery_selected_idx, 0);

        let state = Rc::new(RefCell::new((
            host,
            AppSettings::default(),
            Vec::<DialogAction>::new(),
        )));
        let st_ui = Rc::clone(&state);
        let cat_c = cat.clone();
        let mut inited = false;
        let mut harness = Harness::builder()
            .with_size(Vec2::new(620.0, 420.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                if !inited {
                    ui.ctx().set_fonts(fonts.clone());
                    inited = true;
                }
                let mut g = st_ui.borrow_mut();
                let (ref mut h, ref mut s, ref mut actions) = *g;
                if let Some(act) = show_active_dialog(ui, h, s, &cmds, None, &pal, &cat_c) {
                    actions.push(act);
                }
            });
        harness.run();

        harness
            .get_by_label("second.autosave.ass (2026-01-01 10:05, 8 lines)")
            .click();
        harness.run();
        assert_eq!(state.borrow().0.recovery_selected_idx, 1);

        let rec_lbl = cat.get("dlg-recovery-btn-recover").unwrap_or("Recover");
        harness.get_by_label(rec_lbl).click();
        harness.run();

        let g = state.borrow();
        assert_eq!(g.0.recovery_selected_idx, 1);
        assert_eq!(g.2.as_slice(), &[DialogAction::RecoverCrashFiles]);
        assert_eq!(
            g.0.open,
            Some(ActiveDialog::CrashRecovery),
            "dialog should stay open until caller removes remaining candidates or closes"
        );
    }

    fn collect_recovery_text_shapes(
        shapes: &[egui::epaint::ClippedShape],
    ) -> Vec<(String, egui::Rect, usize)> {
        fn visit(shape: &egui::Shape, out: &mut Vec<(String, egui::Rect, usize)>) {
            match shape {
                egui::Shape::Text(ts) => {
                    let rect = egui::Rect::from_min_size(ts.pos, ts.galley.size());
                    out.push((ts.galley.text().to_owned(), rect, ts.galley.rows.len()));
                }
                egui::Shape::Vec(v) => {
                    for s in v {
                        visit(s, out);
                    }
                }
                _ => {}
            }
        }
        let mut out = Vec::new();
        for cs in shapes {
            visit(&cs.shape, &mut out);
        }
        out
    }

    #[test]
    fn w23_live_qa_d09_crash_recovery_removes_duplicate_heading_and_elides_long_paths() {
        let pal = theme::palette(ThemeSpec::Dark);
        let cat = Catalog::for_locale(Locale::Vi);
        let cmds = CommandRegistry::new_default();
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());

        let long_tail = "z".repeat(72);
        let long_entry = format!(
            "C:\\Users\\alice\\AppData\\Local\\HLouisSub\\autosave\\very_long_episode_01_{long_tail}.AUTOSAVE.ass (2026-12-17 10:05, 128 lines)"
        );
        let short_entry = "short.autosave.ass (2026-12-17 10:00, 10 lines)".to_owned();

        let mut host = DialogHostState::new();
        host.open = Some(ActiveDialog::CrashRecovery);
        host.recovery_files = vec![long_entry.clone(), short_entry.clone()];
        let mut settings = AppSettings::default();

        let ctx = egui::Context::default();
        ctx.set_fonts(fonts);
        ctx.global_style_mut(|s| s.interaction.tooltip_delay = 0.0);
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                Vec2::new(500.0, 380.0),
            )),
            ..Default::default()
        };

        let mut out = ctx.run_ui(raw, |ui| {
            ui.set_max_width(480.0);
            let _ = show_active_dialog(ui, &mut host, &mut settings, &cmds, None, &pal, &cat);
        });
        let rendered = collect_recovery_text_shapes(&out.shapes);
        out.textures_delta.clear();

        let dup_heading = cat
            .get("prompt-recovery-title")
            .unwrap_or("Khôi phục sau sự cố");
        assert!(
            !rendered.iter().any(|(t, _, _)| t == dup_heading),
            "CrashRecovery card body must not repeat outer modal title `{dup_heading}`: {rendered:?}"
        );
        assert!(
            rendered.iter().any(|(t, _, _)| t == &short_entry),
            "short recovery label must remain intact: {rendered:?}"
        );

        let long_row = rendered
            .iter()
            .find(|(t, _, _)| t.contains("very_long_episode_01") || t.contains("128 lines"))
            .expect("long recovery row should render");
        assert!(
            long_row.0.chars().count() < long_entry.chars().count()
                && (long_row.0.contains("...") || long_row.0.contains('\u{2026}')),
            "long recovery path must be middle-elided cleanly: {:?}",
            long_row.0
        );
        assert!(
            long_row.2 <= 2,
            "middle-elided recovery row should fit cleanly in 1-2 lines, got {} rows: {:?}",
            long_row.2,
            long_row.0
        );

        let hover_pos = long_row.1.center();
        let mut hover_rendered = Vec::new();
        for t_sec in [0.1_f64, 0.8_f64, 1.5_f64] {
            let hover_raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    Vec2::new(500.0, 380.0),
                )),
                time: Some(t_sec),
                events: vec![egui::Event::PointerMoved(hover_pos)],
                ..Default::default()
            };
            let mut hover_out = ctx.run_ui(hover_raw, |ui| {
                ui.set_max_width(480.0);
                let _ = show_active_dialog(ui, &mut host, &mut settings, &cmds, None, &pal, &cat);
            });
            hover_rendered = collect_recovery_text_shapes(&hover_out.shapes);
            hover_out.textures_delta.clear();
        }
        assert!(
            hover_rendered.iter().any(|(t, _, _)| t == &long_entry
                || (t.contains("very_long_episode_01") && t.contains(&long_tail))),
            "hovering elided CrashRecovery entry must display full path tooltip `{long_entry}`, got {hover_rendered:?}"
        );
    }

    #[test]
    fn disabled_modal_underneath_does_not_steal_enter_or_escape() {
        use egui_kittest::Harness;
        use std::cell::RefCell;
        use std::rc::Rc;

        let pal = theme::palette(ThemeSpec::Dark);
        let cat = Catalog::for_locale(Locale::En);
        let cmds = CommandRegistry::new_default();
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
        let mut host = DialogHostState::new();
        host.open = Some(ActiveDialog::CrashRecovery);
        host.recovery_files = vec!["snap.autosave.ass".to_owned()];

        let state = Rc::new(RefCell::new((
            host,
            AppSettings::default(),
            Vec::<DialogAction>::new(),
            true,
        )));
        let st_ui = Rc::clone(&state);
        let cat_c = cat.clone();
        let mut inited = false;
        let mut harness = Harness::builder()
            .with_size(Vec2::new(620.0, 420.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                if !inited {
                    ui.ctx().set_fonts(fonts.clone());
                    inited = true;
                }
                let mut g = st_ui.borrow_mut();
                let (ref mut h, ref mut s, ref mut actions, ref mut notice_open) = *g;
                ui.add_enabled_ui(false, |ui| {
                    if let Some(act) = show_active_dialog(ui, h, s, &cmds, None, &pal, &cat_c) {
                        actions.push(act);
                    }
                });
                if *notice_open
                    && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Enter))
                {
                    *notice_open = false;
                }
            });
        harness.run();
        harness.key_press(egui::Key::Enter);
        harness.run();
        let g = state.borrow();
        assert!(
            g.2.is_empty(),
            "disabled CrashRecovery must not handle Enter"
        );
        assert!(!g.3, "topmost modal must receive Enter unconsumed");

        drop(g);
        harness.key_press(egui::Key::Escape);
        harness.run();
        let g = state.borrow();
        assert!(
            g.2.is_empty(),
            "disabled CrashRecovery must not handle Escape"
        );
        assert_eq!(g.0.open, Some(ActiveDialog::CrashRecovery));
    }

    #[test]
    fn w15_hlouis_clean_dialog_defaults_all_checked_and_select_deselect_all() {
        use std::cell::RefCell;
        use std::rc::Rc;

        assert_eq!(
            DialogHostState::new().hlouis_clean_opts,
            CleanOptions::all_checked()
        );
        let sz = ActiveDialog::HlouisCleanWhitespace.default_size();
        assert!((sz.x - 540.0).abs() < f32::EPSILON);
        assert!((sz.y - 240.0).abs() < f32::EPSILON);

        let pal = theme::palette(ThemeSpec::Dark);
        let cmds = CommandRegistry::new_default();
        let cat = Catalog::for_locale(Locale::En);
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());

        let mut host = DialogHostState::new();
        host.open = Some(ActiveDialog::HlouisCleanWhitespace);
        host.hlouis_clean_preview = Some(CleanPreview {
            changed_count: 4,
            diffs: Vec::new(),
        });

        let state = Rc::new(RefCell::new((
            host,
            AppSettings::default(),
            None::<DialogAction>,
        )));
        let st_ui = Rc::clone(&state);
        let mut inited = false;
        let mut harness = Harness::builder()
            .with_size(sz)
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                if !inited {
                    ui.ctx().set_fonts(fonts.clone());
                    inited = true;
                }
                let mut g = st_ui.borrow_mut();
                let (ref mut h, ref mut s, ref mut last) = *g;
                if let Some(act) = show_active_dialog(ui, h, s, &cmds, None, &pal, &cat) {
                    *last = Some(act);
                }
            });
        harness.run_steps(2);

        // Verify 2-column layout and single-row footer alignment with zero overlap.
        let r_sel = harness.get_by_label("Selected lines only").rect();
        let r_ell = harness
            .get_by_label("Fix ellipsis (.. / .... -> ...)")
            .rect();
        let r_fw = harness
            .get_by_label("Normalize fullwidth punctuation")
            .rect();
        assert!(
            r_ell.min.x > r_sel.min.x + 120.0 && r_fw.min.x > r_sel.min.x + 120.0,
            "right column must sit right of left column: sel={r_sel:?} ell={r_ell:?} fw={r_fw:?}"
        );

        let r_sel_all = harness.get_by_label("Select All").rect();
        let r_desel_all = harness.get_by_label("Deselect All").rect();
        let r_clean = harness.get_by_label("Clean").rect();
        let r_cancel = harness.get_by_label("Cancel").rect();
        assert!(
            (r_sel_all.center().y - r_cancel.center().y).abs() < 2.0
                && (r_desel_all.center().y - r_clean.center().y).abs() < 2.0,
            "footer buttons must share one row"
        );
        assert!(
            r_sel_all.max.x < r_desel_all.min.x
                && r_desel_all.max.x < r_clean.min.x
                && r_clean.max.x < r_cancel.min.x,
            "footer buttons must not overlap: sel={r_sel_all:?} desel={r_desel_all:?} clean={r_clean:?} cancel={r_cancel:?}"
        );

        harness.get_by_label("Deselect All").click();
        harness.run();
        assert_eq!(
            state.borrow().0.hlouis_clean_opts,
            CleanOptions::none_checked()
        );

        harness.get_by_label("Select All").click();
        harness.run();
        assert_eq!(
            state.borrow().0.hlouis_clean_opts,
            CleanOptions::all_checked()
        );

        harness
            .get_by_label("Fix ellipsis (.. / .... -> ...)")
            .click();
        harness.run();
        harness
            .get_by_label("Normalize fullwidth punctuation")
            .click();
        harness.run();
        let expected_opts = CleanOptions {
            fix_ellipsis: false,
            normalize_fullwidth_punctuation: false,
            ..CleanOptions::all_checked()
        };
        assert_eq!(state.borrow().0.hlouis_clean_opts, expected_opts);

        harness.get_by_label("Clean").click();
        harness.run();
        assert_eq!(
            state.borrow().2,
            Some(DialogAction::ApplyHlouisClean(expected_opts))
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn stacked_help_overlay_preserves_underlying_dialog_and_focus_on_close_and_esc() {
        use std::cell::RefCell;
        use std::rc::Rc;

        let cat = Catalog::for_locale(Locale::En);
        let pal = theme::palette(ThemeSpec::Dark);
        let cmds = CommandRegistry::new_default();

        // 1. Opening open_help while Preferences is active keeps Preferences open; Close and Esc dismiss ONLY open_help.
        {
            let state = Rc::new(RefCell::new(DialogHostState::new()));
            {
                let mut h = state.borrow_mut();
                h.open = Some(ActiveDialog::Preferences);
                h.open_help = Some(HelpTopic::PrefsGeneral);
            }
            let state_ui = Rc::clone(&state);
            let cat_c = cat.clone();
            let pal_c = pal.clone();
            let cmds_c = cmds.clone();
            let mut harness = Harness::builder()
                .with_size(Vec2::new(880.0, 560.0))
                .with_accessibility_check(false)
                .build_ui(move |ui| {
                    let mut h = state_ui.borrow_mut();
                    let mut s = AppSettings::default();
                    let _ = show_active_dialog(ui, &mut h, &mut s, &cmds_c, None, &pal_c, &cat_c);
                });
            harness.run();
            assert!(
                harness
                    .query_by_label_contains("General Preferences Help")
                    .is_some()
            );

            harness.get_by_label("Close").click();
            harness.run();
            assert_eq!(state.borrow().open_help, None);
            assert_eq!(state.borrow().open, Some(ActiveDialog::Preferences));

            // Re-open stacked Help and dismiss with Escape -> only open_help closes!
            state.borrow_mut().open_help = Some(HelpTopic::PrefsAudio);
            harness.run();
            assert!(
                harness
                    .query_by_label_contains("Audio & Timing Preferences Help")
                    .is_some()
            );
            harness.key_press(egui::Key::Escape);
            harness.run();
            assert_eq!(state.borrow().open_help, None);
            assert_eq!(state.borrow().open, Some(ActiveDialog::Preferences));
        }

        // 2. Clicking [Help] inside a dialog (Properties / ShiftTimes) sets open_help without replacing open,
        //    and restores underlying focus when closed.
        {
            let state = Rc::new(RefCell::new((
                DialogHostState::new(),
                AppSettings::default(),
                None::<DialogAction>,
            )));
            state.borrow_mut().0.open = Some(ActiveDialog::ShiftTimes);
            let state_ui = Rc::clone(&state);
            let cat_c = cat.clone();
            let pal_c = pal.clone();
            let cmds_c = cmds.clone();
            let mut harness = Harness::builder()
                .with_size(Vec2::new(720.0, 480.0))
                .with_accessibility_check(false)
                .build_ui(move |ui| {
                    let mut g = state_ui.borrow_mut();
                    let (ref mut h, ref mut s, ref mut last) = *g;
                    if let Some(act) = show_active_dialog(ui, h, s, &cmds_c, None, &pal_c, &cat_c) {
                        *last = Some(act);
                    }
                });
            harness.run();
            harness.get_by_label("Help").click();
            harness.run();
            assert_eq!(
                state.borrow().0.open,
                Some(ActiveDialog::ShiftTimes),
                "clicking Help must not close or replace ShiftTimes"
            );
            assert_eq!(state.borrow().0.open_help, Some(HelpTopic::ShiftTimes));
            assert!(
                harness
                    .query_by_label_contains("Shift Times Help")
                    .is_some()
            );

            // Pressing Escape while stacked Help is open must NOT close ShiftTimes!
            harness.key_press(egui::Key::Escape);
            harness.run();
            assert_eq!(state.borrow().0.open_help, None);
            assert_eq!(state.borrow().0.open, Some(ActiveDialog::ShiftTimes));
        }

        // 3. All 6 HelpTopic::Prefs* topics render non-empty localized titles & bodies in EN & VI.
        let prefs_topics = [
            HelpTopic::PrefsGeneral,
            HelpTopic::PrefsAudio,
            HelpTopic::PrefsVideo,
            HelpTopic::PrefsInterface,
            HelpTopic::PrefsSpelling,
            HelpTopic::PrefsAdvanced,
        ];
        let vi = Catalog::for_locale(Locale::Vi);
        for topic in prefs_topics {
            for c in [&cat, &vi] {
                let title = ActiveDialog::Help(topic).title(c);
                assert!(!title.trim().is_empty(), "empty title for {topic:?}");
                let mut h = DialogHostState::new();
                h.open = Some(ActiveDialog::Help(topic));
                let h_rc = Rc::new(RefCell::new(h));
                let h_ui = Rc::clone(&h_rc);
                let c_c = c.clone();
                let pal_c = pal.clone();
                let cmds_c = cmds.clone();
                let mut harness = Harness::builder()
                    .with_size(Vec2::new(560.0, 420.0))
                    .with_accessibility_check(false)
                    .build_ui(move |ui| {
                        ui.ctx()
                            .set_missing_glyph_policy(egui::MissingGlyphPolicy::Tofu);
                        let mut host = h_ui.borrow_mut();
                        let mut s = AppSettings::default();
                        let _ =
                            show_active_dialog(ui, &mut host, &mut s, &cmds_c, None, &pal_c, &c_c);
                    });
                harness.run();
                assert!(
                    harness.query_by_label("Close").is_some()
                        || harness.query_by_label("Đóng").is_some()
                );
            }
        }
    }

    #[test]
    fn translation_assistant_skip_whitespace_steps_over_blank_segments_and_lines() {
        let mut ta = TranslationAssistantState::default();
        assert!(ta.skip_whitespace);

        let raw = r"{\pos(10,20)}   {\i1}First{\i0}   {\b1}Second";
        ta.load_line_text(0, 3, raw);
        assert_eq!(ta.block_index, 1);
        assert_eq!(ta.leading_tags, r"{\i1}");
        assert_eq!(ta.plain_original, "First");

        // Advancing forward skips segment 2 ("   ") and lands on segment 3 ("Second").
        assert!(ta.step_segment(true));
        assert_eq!(ta.block_index, 3);
        assert_eq!(ta.leading_tags, r"{\b1}");
        assert_eq!(ta.plain_original, "Second");
        assert!(!ta.step_segment(true));

        // Stepping backward skips segment 2 ("   ") back to segment 1 ("First").
        assert!(ta.step_segment(false));
        assert_eq!(ta.block_index, 1);
        assert_eq!(ta.plain_original, "First");
        assert!(!ta.step_segment(false));

        // With skip_whitespace = false, whitespace-only segments are visited.
        ta.skip_whitespace = false;
        ta.load_line_text(0, 3, raw);
        assert_eq!(ta.block_index, 0);
        assert_eq!(ta.plain_original, "   ");
        assert!(ta.step_segment(true));
        assert_eq!(ta.block_index, 1);
        assert!(ta.step_segment(true));
        assert_eq!(ta.block_index, 2);
        assert_eq!(ta.plain_original, "   ");

        // Line-level helper skips tag-only / whitespace-only lines when enabled.
        let lines = [r"{\pos(1,2)}One", r"{\i1}  {\i0}", "   ", "Two"];
        ta.skip_whitespace = true;
        assert_eq!(
            ta.next_translatable_line(lines.len(), 0, true, |i| lines.get(i).copied()),
            Some(3)
        );
        ta.skip_whitespace = false;
        assert_eq!(
            ta.next_translatable_line(lines.len(), 0, true, |i| lines.get(i).copied()),
            Some(1)
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn tpp_shift_times_resample_jump_to_find_replace_and_assistants_w17_regressions() {
        let pal = theme::palette(ThemeSpec::Dark);
        let cat = Catalog::for_locale(Locale::En);
        let cat_vi = Catalog::for_locale(Locale::Vi);
        let cmds = CommandRegistry::new_default();
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());

        // 1. H10A-02: TPP clears stuck selected_only when nothing selected & prunes stale styles_filter.
        let mut host = DialogHostState::new();
        host.open = Some(ActiveDialog::TimingPostProcessor);
        host.tpp_none_selected = true;
        host.tpp_selected_only = true;
        host.script_styles = vec!["Default".to_owned()];
        host.models.tpp.styles_filter = vec!["Default".to_owned(), "OldScriptStyle".to_owned()];
        {
            let state = std::rc::Rc::new(std::cell::RefCell::new((host, AppSettings::default())));
            let state_ui = std::rc::Rc::clone(&state);
            let fonts_c = fonts.clone();
            let cmds_c = cmds.clone();
            let pal_c = pal.clone();
            let cat_c = cat.clone();
            let mut inited = false;
            let mut h = Harness::builder()
                .with_size(ActiveDialog::TimingPostProcessor.default_size())
                .with_accessibility_check(false)
                .build_ui(move |ui| {
                    if !inited {
                        ui.ctx().set_fonts(fonts_c.clone());
                        inited = true;
                    }
                    let mut g = state_ui.borrow_mut();
                    let (ref mut host, ref mut settings) = *g;
                    let _ = show_active_dialog(ui, host, settings, &cmds_c, None, &pal_c, &cat_c);
                });
            h.run();
            assert!(!state.borrow().0.tpp_selected_only);
            assert_eq!(
                state.borrow().0.models.tpp.styles_filter,
                vec!["Default".to_owned()]
            );
            h.get_by_label("Cancel").click();
            h.run();
            TPP_UI_CACHE.with(|c| {
                let b = c.borrow();
                assert_eq!(b.editing_mask, 0);
                assert_eq!(b.focus_edit_slot, None);
            });
        }

        // 2. H10A-06: ShiftTimes falls back from Frames -> Time when video_loaded == false.
        let mut st_host = DialogHostState::new();
        st_host.open = Some(ActiveDialog::ShiftTimes);
        st_host.video_loaded = false;
        st_host.models.shift_times.mode = ShiftModeKind::Frames;
        st_host.sync_shift_times_video_state();
        assert_eq!(st_host.models.shift_times.mode, ShiftModeKind::Time);

        // 3. H10A-07: Resample Cancel restores pre-open snapshot.
        let mut res_host = DialogHostState::new();
        res_host.open = Some(ActiveDialog::Resample);
        res_host.resample_extra.reset_from_script(
            1280,
            720,
            "TV.601",
            &mut res_host.models.resample,
        );
        res_host.snapshot_resample_on_open();
        res_host.resample_extra.source_override_active = true;
        res_host.models.resample.dest_x = 1920;
        {
            let state =
                std::rc::Rc::new(std::cell::RefCell::new((res_host, AppSettings::default())));
            let state_ui = std::rc::Rc::clone(&state);
            let fonts_c = fonts.clone();
            let cmds_c = cmds.clone();
            let pal_c = pal.clone();
            let cat_c = cat.clone();
            let mut inited = false;
            let mut h = Harness::builder()
                .with_size(ActiveDialog::Resample.default_size())
                .with_accessibility_check(false)
                .build_ui(move |ui| {
                    if !inited {
                        ui.ctx().set_fonts(fonts_c.clone());
                        inited = true;
                    }
                    let mut g = state_ui.borrow_mut();
                    let (ref mut host, ref mut settings) = *g;
                    let _ = show_active_dialog(ui, host, settings, &cmds_c, None, &pal_c, &cat_c);
                });
            h.run();
            h.get_by_label("Cancel").click();
            h.run();
            let g = state.borrow();
            assert!(!g.0.resample_extra.source_override_active);
            assert_eq!(g.0.models.resample.dest_x, 1280);
        }

        // 4. H10A-09: JumpTo 60fps formats frame 600 as 0:00:10.00 & Cancel clears stale invalid text.
        let mut j_host = DialogHostState::new();
        j_host.models.jump_to.frame = 600;
        j_host.sync_jump_to_open(Some(60.0));
        assert_eq!(j_host.jump_to_time_text, "0:00:10.00");
        j_host.open = Some(ActiveDialog::JumpTo);
        j_host.jump_to_frame_text = "invalid_num".to_owned();
        {
            let state = std::rc::Rc::new(std::cell::RefCell::new((j_host, AppSettings::default())));
            let state_ui = std::rc::Rc::clone(&state);
            let fonts_c = fonts.clone();
            let cmds_c = cmds.clone();
            let pal_c = pal.clone();
            let cat_c = cat.clone();
            let mut inited = false;
            let mut h = Harness::builder()
                .with_size(ActiveDialog::JumpTo.default_size())
                .with_accessibility_check(false)
                .build_ui(move |ui| {
                    if !inited {
                        ui.ctx().set_fonts(fonts_c.clone());
                        inited = true;
                    }
                    let mut g = state_ui.borrow_mut();
                    let (ref mut host, ref mut settings) = *g;
                    let _ = show_active_dialog(ui, host, settings, &cmds_c, None, &pal_c, &cat_c);
                });
            h.run();
            // Clicking Cancel clears stale invalid input buffer when closing.
            h.get_by_label("Cancel").click();
            h.run();
            assert_eq!(state.borrow().0.jump_to_frame_text, "600");
        }

        // 5. H10A-08: FindReplace validation error overrides stale find_status_msg.
        let mut fr_host = DialogHostState::new();
        fr_host.open = Some(ActiveDialog::FindReplace);
        fr_host.models.find_replace.query = "[unclosed".to_owned();
        fr_host.models.find_replace.use_regex = true;
        fr_host.find_status_msg = Some("No more matches.".to_owned());
        {
            let state =
                std::rc::Rc::new(std::cell::RefCell::new((fr_host, AppSettings::default())));
            let state_ui = std::rc::Rc::clone(&state);
            let fonts_c = fonts.clone();
            let cmds_c = cmds.clone();
            let pal_c = pal.clone();
            let cat_c = cat.clone();
            let mut inited = false;
            let mut h = Harness::builder()
                .with_size(ActiveDialog::FindReplace.default_size())
                .with_accessibility_check(false)
                .build_ui(move |ui| {
                    if !inited {
                        ui.ctx().set_fonts(fonts_c.clone());
                        inited = true;
                    }
                    let mut g = state_ui.borrow_mut();
                    let (ref mut host, ref mut settings) = *g;
                    let _ = show_active_dialog(ui, host, settings, &cmds_c, None, &pal_c, &cat_c);
                });
            h.run();
            assert!(h.query_by_label("Invalid regular expression.").is_some());
            assert!(h.query_by_label("No more matches.").is_none());
        }

        // 6. H10A-03: StylingAssistant & TranslationAssistant keep Enter working after list/checkbox click.
        let mut styling_host = DialogHostState::new();
        styling_host.open = Some(ActiveDialog::StylingAssistant);
        styling_host.styling_assistant.available_styles =
            vec!["Default".to_owned(), "Sign".to_owned()];
        {
            let state = std::rc::Rc::new(std::cell::RefCell::new((
                styling_host,
                AppSettings::default(),
                Vec::<DialogAction>::new(),
            )));
            let state_ui = std::rc::Rc::clone(&state);
            let fonts_c = fonts.clone();
            let cmds_c = cmds.clone();
            let pal_c = pal.clone();
            let cat_c = cat.clone();
            let mut inited = false;
            let mut h = Harness::builder()
                .with_size(ActiveDialog::StylingAssistant.default_size())
                .with_accessibility_check(false)
                .build_ui(move |ui| {
                    if !inited {
                        ui.ctx().set_fonts(fonts_c.clone());
                        inited = true;
                    }
                    let mut g = state_ui.borrow_mut();
                    let (ref mut host, ref mut settings, ref mut acts) = *g;
                    if let Some(a) =
                        show_active_dialog(ui, host, settings, &cmds_c, None, &pal_c, &cat_c)
                    {
                        acts.push(a);
                    }
                });
            h.run();
            h.get_by_label("Sign").click();
            h.run();
            h.key_press(egui::Key::Enter);
            h.run();
            assert_eq!(
                state.borrow().2.last(),
                Some(&DialogAction::StylingSetStyle("Sign".to_owned()))
            );
        }

        let mut ta_host = DialogHostState::new();
        ta_host.open = Some(ActiveDialog::TranslationAssistant);
        ta_host.translation_assistant.translation_buf = "Xin chào".to_owned();
        {
            let state = std::rc::Rc::new(std::cell::RefCell::new((
                ta_host,
                AppSettings::default(),
                Vec::<DialogAction>::new(),
            )));
            let state_ui = std::rc::Rc::clone(&state);
            let fonts_c = fonts.clone();
            let cmds_c = cmds.clone();
            let pal_c = pal.clone();
            let cat_c = cat.clone();
            let mut inited = false;
            let mut h = Harness::builder()
                .with_size(ActiveDialog::TranslationAssistant.default_size())
                .with_accessibility_check(false)
                .build_ui(move |ui| {
                    if !inited {
                        ui.ctx().set_fonts(fonts_c.clone());
                        inited = true;
                    }
                    let mut g = state_ui.borrow_mut();
                    let (ref mut host, ref mut settings, ref mut acts) = *g;
                    if let Some(a) =
                        show_active_dialog(ui, host, settings, &cmds_c, None, &pal_c, &cat_c)
                    {
                        acts.push(a);
                    }
                });
            h.run();
            h.get_by_label("Enable preview").click();
            h.run();
            h.key_press(egui::Key::Enter);
            h.run();
            assert_eq!(
                state.borrow().2.last(),
                Some(&DialogAction::TranslationCommitNext("Xin chào".to_owned()))
            );
        }

        // 7. H10A-16 & H00-08 & W17-11 checks.
        assert_eq!(
            ActiveDialog::StyleEditor.default_size(),
            Vec2::new(700.0, 445.0)
        );
        let trk = ChooseAudioTrackItem {
            stream_index: 2,
            codec: String::new(),
            language: String::new(),
            title: String::new(),
            fallback_label: String::new(),
        };
        let lbl_vi = trk.format_label_localized(0, &cat_vi);
        assert!(lbl_vi.contains("01"));
        let mut mm_host = DialogHostState::new();
        mm_host.open = Some(ActiveDialog::MismatchPrompt);
        {
            let state = std::rc::Rc::new(std::cell::RefCell::new((
                mm_host,
                AppSettings::default(),
                Vec::<DialogAction>::new(),
            )));
            let state_ui = std::rc::Rc::clone(&state);
            let fonts_c = fonts;
            let mut inited = false;
            let mut h = Harness::builder()
                .with_size(ActiveDialog::MismatchPrompt.default_size())
                .with_accessibility_check(false)
                .build_ui(move |ui| {
                    if !inited {
                        ui.ctx().set_fonts(fonts_c.clone());
                        inited = true;
                    }
                    let mut g = state_ui.borrow_mut();
                    let (ref mut host, ref mut settings, ref mut acts) = *g;
                    if let Some(a) = show_active_dialog(ui, host, settings, &cmds, None, &pal, &cat)
                    {
                        acts.push(a);
                    }
                });
            h.run();
            assert!(h.query_by_label("Resample Script").is_some());
            assert!(h.query_by_label("Update Header Only").is_some());
            assert!(h.query_by_label("Keep As Is").is_some());
            h.get_by_label("Resample Script").click();
            h.run();
            assert_eq!(
                state.borrow().2.last(),
                Some(&DialogAction::ResolveMismatchResample)
            );
        }
    }

    #[test]
    fn lossy_encoding_prompt_renders_details_handles_save_utf8_enter_cancel_and_esc() {
        use std::cell::RefCell;
        use std::rc::Rc;

        let pal = theme::palette(ThemeSpec::Dark);
        let cat_en = Catalog::for_locale(Locale::En);
        let cat_vi = Catalog::for_locale(Locale::Vi);
        let cmds = CommandRegistry::new_default();
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());

        assert!(!ActiveDialog::LossyEncodingPrompt.is_resizable());
        assert_eq!(
            ActiveDialog::LossyEncodingPrompt.title(&cat_en),
            "Encoding Cannot Save All Characters"
        );
        assert_ne!(ActiveDialog::LossyEncodingPrompt.title(&cat_vi), "");

        let mut host = DialogHostState::new();
        host.open = Some(ActiveDialog::LossyEncodingPrompt);
        host.lossy_encoding_prompt = LossyEncodingPromptState {
            target: LossyEncodingTarget::Second,
            filename: "sub_second.ass".to_owned(),
            encoding: "Windows-1252".to_owned(),
            dest_path: Some(std::path::PathBuf::from("sub_second.ass")),
            unmappable_count: 2,
            unmappable_preview: "à, ♪".to_owned(),
        };

        let st = Rc::new(RefCell::new((
            host,
            AppSettings::default(),
            Vec::<DialogAction>::new(),
        )));
        let st_ui = Rc::clone(&st);
        let cmds_c = cmds.clone();
        let pal_c = pal.clone();
        let cat_c = cat_en.clone();
        let fonts_c = fonts.clone();
        let mut inited = false;
        let mut h = Harness::builder()
            .with_size(ActiveDialog::LossyEncodingPrompt.default_size())
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                if !inited {
                    ui.ctx().set_fonts(fonts_c.clone());
                    inited = true;
                }
                let mut g = st_ui.borrow_mut();
                let (ref mut host, ref mut settings, ref mut acts) = *g;
                if let Some(a) =
                    show_active_dialog(ui, host, settings, &cmds_c, None, &pal_c, &cat_c)
                {
                    acts.push(a);
                }
            });
        h.run();

        assert!(h.query_by_label("Save as UTF-8").is_some());
        assert!(h.query_by_label("Cancel").is_some());
        assert!(h.query_by_label("Second Subtitles").is_some());
        assert!(h.query_by_label("Windows-1252  ->  UTF-8").is_some());

        // Clicking Save as UTF-8 emits LossySaveAsUtf8, closes modal, and preserves host state
        // for app-core to complete Save.
        h.get_by_label("Save as UTF-8").click();
        h.run();
        assert_eq!(st.borrow().2.last(), Some(&DialogAction::LossySaveAsUtf8));
        assert_eq!(st.borrow().0.open, None);
        assert_eq!(
            st.borrow().0.lossy_encoding_prompt.dest_path,
            Some(std::path::PathBuf::from("sub_second.ass"))
        );

        // Re-open -> pressing Enter also emits LossySaveAsUtf8.
        st.borrow_mut().0.open = Some(ActiveDialog::LossyEncodingPrompt);
        st.borrow_mut().2.clear();
        h.run();
        h.key_press(egui::Key::Enter);
        h.run();
        assert_eq!(st.borrow().2.last(), Some(&DialogAction::LossySaveAsUtf8));
        assert_eq!(st.borrow().0.open, None);

        // Re-open -> pressing Escape emits LossyCancel, closes modal, and clears prompt state.
        st.borrow_mut().0.open = Some(ActiveDialog::LossyEncodingPrompt);
        st.borrow_mut().2.clear();
        h.run();
        h.key_press(egui::Key::Escape);
        h.run();
        assert_eq!(st.borrow().2.last(), Some(&DialogAction::LossyCancel));
        assert_eq!(st.borrow().0.open, None);
        assert_eq!(st.borrow().0.lossy_encoding_prompt.filename, "");
    }

    #[test]
    fn w18_choose_audio_track_and_stacked_help_snap_pixels_and_settle_springs() {
        let pal = theme::palette(ThemeSpec::AquaSplash);
        let cat = Catalog::for_locale(Locale::En);
        let cmds = CommandRegistry::new_default();
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());

        for &ppp in &[1.0_f32, 1.25, 1.5, 2.0] {
            let ctx = egui::Context::default();
            ctx.set_fonts(fonts.clone());
            ctx.set_pixels_per_point(ppp);

            let mut host = DialogHostState::new();
            host.open = Some(ActiveDialog::ChooseAudioTrack);
            host.open_help = Some(HelpTopic::Overview);
            host.choose_audio_track = ChooseAudioTrackState {
                tracks: vec![
                    ChooseAudioTrackItem {
                        stream_index: 1,
                        codec: "flac".to_owned(),
                        language: "jpn".to_owned(),
                        title: "Main Audio".to_owned(),
                        fallback_label: String::new(),
                    },
                    ChooseAudioTrackItem {
                        stream_index: 2,
                        codec: "aac".to_owned(),
                        language: "eng".to_owned(),
                        title: "Director".to_owned(),
                        fallback_label: String::new(),
                    },
                ],
                selected_idx: 0,
            };
            host.choose_audio_track_meta = vec![
                ChooseAudioTrackMeta {
                    channels: 6,
                    sample_rate: 48_000,
                    is_default: true,
                },
                ChooseAudioTrackMeta {
                    channels: 2,
                    sample_rate: 44_100,
                    is_default: false,
                },
            ];
            let mut settings = AppSettings::default();
            let mut needs_repaint = false;
            for step in 0..24 {
                let raw = egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1024.0, 640.0))),
                    time: Some(f64::from(step) * 0.016),
                    ..Default::default()
                };
                let mut out = ctx.run_ui(raw, |ui| {
                    egui::CentralPanel::default().show(ui, |ui| {
                        let _ = show_active_dialog(
                            ui,
                            &mut host,
                            &mut settings,
                            &cmds,
                            None,
                            &pal,
                            &cat,
                        );
                    });
                });
                out.textures_delta.clear();
                if step >= 18 {
                    needs_repaint = out.viewport_output[&egui::ViewportId::ROOT].repaint_delay
                        == std::time::Duration::ZERO;
                }
            }
            assert!(
                !needs_repaint,
                "modal/help open springs must settle with 0 idle repaints at ppp={ppp}"
            );
            let help_win_id = egui::Id::unique("hlouis_stacked_help_win");
            if let Some(r) = ctx.memory(|m| m.area_rect(help_win_id)) {
                // `egui::Area` rounds area positions with `round_to_pixels(ppp).round_ui()`
                // (1/32 pt grid), so fractional physical error is bounded by `GUI_ROUNDING * ppp`.
                let max_phys_err = egui::emath::GUI_ROUNDING * ppp + 1e-3;
                let phys_x = (r.min.x * ppp).fract();
                let phys_y = (r.min.y * ppp).fract();
                assert!(
                    phys_x.min(1.0 - phys_x) <= max_phys_err,
                    "stacked help origin x not snapped at ppp={ppp}: {r:?}"
                );
                assert!(
                    phys_y.min(1.0 - phys_y) <= max_phys_err,
                    "stacked help origin y not snapped at ppp={ppp}: {r:?}"
                );
                assert!(
                    (r.min.x - 268.0).abs() <= 4.0 && (r.min.y - 146.0).abs() <= 4.0,
                    "stacked help should remain centered-offset near (268, 146) at ppp={ppp}, got {r:?}"
                );
            }
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn w18_polish_find_resample_and_template_doctor_regressions() {
        use egui_kittest::kittest::Queryable as _;

        let pal = theme::palette(ThemeSpec::Dark);
        let cmds = CommandRegistry::new_default();
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());

        // 1. Find & FindReplace: In Field / Limit to headers stay cleanly ABOVE radios, zero width bloat.
        for dlg in [ActiveDialog::Find, ActiveDialog::FindReplace] {
            for loc in [Locale::En, Locale::Vi] {
                let cat = Catalog::for_locale(loc);
                let mut host = DialogHostState::new();
                host.open = Some(dlg);
                let mut settings = AppSettings::default();
                let mut h = Harness::builder()
                    .with_size(dlg.default_size())
                    .with_accessibility_check(false)
                    .build_ui({
                        let fonts = fonts.clone();
                        let pal = pal.clone();
                        let cat = cat.clone();
                        let cmds = cmds.clone();
                        let mut inited = false;
                        move |ui| {
                            if !inited {
                                ui.ctx().set_fonts(fonts.clone());
                                inited = true;
                            }
                            let _ = show_active_dialog(
                                ui,
                                &mut host,
                                &mut settings,
                                &cmds,
                                None,
                                &pal,
                                &cat,
                            );
                        }
                    });
                h.run();

                let field_hdr = cat.get("dlg-find-in-field").unwrap_or("In Field");
                let limit_hdr = cat.get("dlg-find-limit-to").unwrap_or("Limit to");
                let text_lbl = cat.get("dlg-field-text").unwrap_or("Text");
                let all_lbl = cat.get("dlg-find-all-rows").unwrap_or("All rows");

                let hdr_rect = h.get_by_label(field_hdr).rect();
                let radio_rect = h.get_by_label(text_lbl).rect();
                assert!(
                    hdr_rect.bottom() <= radio_rect.top() + 0.5,
                    "{dlg:?} ({loc:?}) In Field header {hdr_rect:?} must not overlap radio {radio_rect:?}"
                );
                let lhdr_rect = h.get_by_label(limit_hdr).rect();
                let lradio_rect = h.get_by_label(all_lbl).rect();
                assert!(
                    lhdr_rect.bottom() <= lradio_rect.top() + 0.5,
                    "{dlg:?} ({loc:?}) Limit to header {lhdr_rect:?} must not overlap radio {lradio_rect:?}"
                );
                assert!(
                    lradio_rect.right() <= dlg.default_size().x,
                    "{dlg:?} ({loc:?}) radio exceeded dialog width: {lradio_rect:?}"
                );
            }
        }

        // 2. Resample Resolution: widened dialog keeps "From script" & "From video" untruncated inside cards.
        {
            let cat = Catalog::for_locale(Locale::En);
            let mut host = DialogHostState::new();
            host.open = Some(ActiveDialog::Resample);
            host.resample_extra.video_loaded = true;
            host.resample_extra.video_width = 1920;
            host.resample_extra.video_height = 1080;
            let mut settings = AppSettings::default();
            let sz = ActiveDialog::Resample.default_size();
            assert!(sz.x >= 510.0);
            let mut h = Harness::builder()
                .with_size(sz)
                .with_accessibility_check(false)
                .build_ui({
                    let fonts = fonts.clone();
                    let pal = pal.clone();
                    let cat = cat.clone();
                    let cmds = cmds.clone();
                    let mut inited = false;
                    move |ui| {
                        if !inited {
                            ui.ctx().set_fonts(fonts.clone());
                            inited = true;
                        }
                        let _ = show_active_dialog(
                            ui,
                            &mut host,
                            &mut settings,
                            &cmds,
                            None,
                            &pal,
                            &cat,
                        );
                    }
                });
            h.run();
            let from_script_rect = h.get_by_label("From script").rect();
            let from_video_rect = h.get_by_label("From Video").rect();
            assert!(
                from_script_rect.width() >= 68.0
                    && from_script_rect.right() < from_video_rect.left(),
                "From script ({from_script_rect:?}) clipped or collided with From video ({from_video_rect:?})"
            );
            assert!(
                from_video_rect.width() >= 66.0 && from_video_rect.right() <= sz.x,
                "From video ({from_video_rect:?}) clipped outside dialog width {}",
                sz.x
            );
        }

        // 3. Template Doctor: empty diagnostics well preserves >= 140 dp height + muted placeholder.
        {
            let cat = Catalog::for_locale(Locale::En);
            let mut host = DialogHostState::new();
            host.open = Some(ActiveDialog::TemplateDoctor);
            let mut settings = AppSettings::default();
            let mut h = Harness::builder()
                .with_size(ActiveDialog::TemplateDoctor.default_size())
                .with_accessibility_check(false)
                .build_ui({
                    let cat = cat.clone();
                    let mut inited = false;
                    move |ui| {
                        if !inited {
                            ui.ctx().set_fonts(fonts.clone());
                            inited = true;
                        }
                        let _ = show_active_dialog(
                            ui,
                            &mut host,
                            &mut settings,
                            &cmds,
                            None,
                            &pal,
                            &cat,
                        );
                    }
                });
            h.run();
            let empty_rect = h.get_by_label("No diagnostics found.").rect();
            let close_rect = h.get_by_label("Close").rect();
            assert!(
                close_rect.top() - empty_rect.top() >= 140.0,
                "empty Template Doctor diagnostics well collapsed: empty={empty_rect:?} close={close_rect:?}"
            );
        }
    }

    #[test]
    fn w19_r23_modal_reveal_resets_when_dialog_closes_without_idle_call() {
        let ctx = egui::Context::default();
        let mut host = DialogHostState::new();
        host.open = Some(ActiveDialog::About);
        let mut settings = AppSettings::default();
        let cmds = CommandRegistry::new_default();
        let pal = theme::palette(ThemeSpec::Dark);
        let cat = Catalog::for_locale(Locale::En);

        // Advance time until modal reveal settles for ActiveDialog::About.
        let mut t = 0.0_f64;
        for _ in 0..30 {
            t += 0.05;
            let ri = egui::RawInput {
                time: Some(t),
                ..Default::default()
            };
            let mut out = ctx.run_ui(ri, |ui| {
                let _ = show_active_dialog(ui, &mut host, &mut settings, &cmds, None, &pal, &cat);
            });
            out.textures_delta.clear();
            if host.modal_reveal_settled == Some(ActiveDialog::About) {
                break;
            }
        }
        assert_eq!(host.modal_reveal_settled, Some(ActiveDialog::About));

        // Close via Escape inside show_active_dialog (AppShell never calls show_active_dialog
        // again while host.open is None).
        t += 0.05;
        let mut ri = egui::RawInput {
            time: Some(t),
            ..Default::default()
        };
        ri.events.push(egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        });
        let mut out = ctx.run_ui(ri, |ui| {
            let _ = show_active_dialog(ui, &mut host, &mut settings, &cmds, None, &pal, &cat);
        });
        out.textures_delta.clear();
        assert_eq!(host.open, None, "Escape must close About dialog");
        assert_eq!(
            host.modal_reveal_settled, None,
            "modal_reveal_settled must reset immediately on close so reopen plays reveal spring"
        );

        // cleanup_on_close must also reset jump_to_was_open and JumpTo buffers.
        host.open = Some(ActiveDialog::JumpTo);
        host.jump_to_was_open = true;
        host.models.jump_to.frame = 12;
        host.jump_to_frame_text = "9999".to_owned();
        host.cleanup_on_close(Some(&ctx), None);
        assert!(!host.jump_to_was_open);
        assert_eq!(host.jump_to_frame_text, "12");
    }
}
