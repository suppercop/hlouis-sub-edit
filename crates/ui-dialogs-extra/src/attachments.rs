//! Aegisub Attachments Manager (`[Fonts]` and `[Graphics]` embedded ASS attachments):
//! lossless ASS uuencode/uudecode, list, attach, extract, and delete.

use ass_core::{EditCommand, RawSection, ScriptFile, Section};
use egui::{RichText, ScrollArea, Ui};
use i18n_catalog::Catalog;
use std::fs;
use std::path::Path;

/// Kind of embedded ASS attachment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachmentKind {
    /// Entry in `[Fonts]` (`fontname: <name>`).
    Font,
    /// Entry in `[Graphics]` (`filename: <name>`).
    Graphic,
}

impl AttachmentKind {
    /// Display label for the table column.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Font => "Font",
            Self::Graphic => "Graphic",
        }
    }

    const fn header_prefix(self) -> &'static str {
        match self {
            Self::Font => "fontname:",
            Self::Graphic => "filename:",
        }
    }
}

/// Summary row for one embedded attachment inside a [`ScriptFile`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentEntry {
    pub kind: AttachmentKind,
    pub filename: String,
    pub encoded_bytes: usize,
    pub decoded_bytes: usize,
}

/// Encodes raw binary bytes using ASS uuencoding (Aegisub `libaegisub/ass/uuencode.cpp`):
/// 3 bytes -> 4 ASCII characters (`value + 33`), wrapped at 80 characters per line.
#[must_use]
pub fn ass_uuencode(data: &[u8]) -> Vec<String> {
    let mut encoded = String::with_capacity((data.len() * 4).div_ceil(3));
    let (chunks, rem) = data.as_chunks::<3>();
    for c in chunks {
        let v = (u32::from(c[0]) << 16) | (u32::from(c[1]) << 8) | u32::from(c[2]);
        encoded.push(char::from(((v >> 18) & 0x3F) as u8 + 33));
        encoded.push(char::from(((v >> 12) & 0x3F) as u8 + 33));
        encoded.push(char::from(((v >> 6) & 0x3F) as u8 + 33));
        encoded.push(char::from((v & 0x3F) as u8 + 33));
    }
    match rem.len() {
        1 => {
            let v = u32::from(rem[0]) << 16;
            encoded.push(char::from(((v >> 18) & 0x3F) as u8 + 33));
            encoded.push(char::from(((v >> 12) & 0x3F) as u8 + 33));
        }
        2 => {
            let v = (u32::from(rem[0]) << 16) | (u32::from(rem[1]) << 8);
            encoded.push(char::from(((v >> 18) & 0x3F) as u8 + 33));
            encoded.push(char::from(((v >> 12) & 0x3F) as u8 + 33));
            encoded.push(char::from(((v >> 6) & 0x3F) as u8 + 33));
        }
        _ => {}
    }

    let mut lines = Vec::with_capacity(encoded.len().div_ceil(80));
    let bytes = encoded.as_bytes();
    for chunk in bytes.chunks(80) {
        if let Ok(s) = std::str::from_utf8(chunk) {
            lines.push(s.to_owned());
        }
    }
    lines
}

/// Decodes ASS uuencoded lines back into raw binary bytes.
///
/// # Errors
/// Returns an error if any character falls outside the valid ASS uuencode range (`33..=96`).
pub fn ass_uudecode(lines: &[String]) -> Result<Vec<u8>, String> {
    let total_chars: usize = lines.iter().map(|l| l.trim().len()).sum();
    let mut vals = Vec::with_capacity(total_chars);
    for line in lines {
        for b in line.trim().bytes() {
            if !(33..=96).contains(&b) {
                return Err(format!("invalid ASS uuencode byte: {b}"));
            }
            vals.push(b - 33);
        }
    }
    let mut out = Vec::with_capacity((vals.len() * 3) / 4);
    let (chunks, rem) = vals.as_chunks::<4>();
    for c in chunks {
        let v = (u32::from(c[0]) << 18)
            | (u32::from(c[1]) << 12)
            | (u32::from(c[2]) << 6)
            | u32::from(c[3]);
        out.push(((v >> 16) & 0xFF) as u8);
        out.push(((v >> 8) & 0xFF) as u8);
        out.push((v & 0xFF) as u8);
    }
    match rem.len() {
        2 => {
            let v = (u32::from(rem[0]) << 18) | (u32::from(rem[1]) << 12);
            out.push(((v >> 16) & 0xFF) as u8);
        }
        3 => {
            let v =
                (u32::from(rem[0]) << 18) | (u32::from(rem[1]) << 12) | (u32::from(rem[2]) << 6);
            out.push(((v >> 16) & 0xFF) as u8);
            out.push(((v >> 8) & 0xFF) as u8);
        }
        _ => {}
    }
    Ok(out)
}

fn parse_section_entries(raw: &RawSection, kind: AttachmentKind) -> Vec<(String, Vec<String>)> {
    let prefix = kind.header_prefix();
    let mut entries: Vec<(String, Vec<String>)> = Vec::new();
    for line in &raw.lines {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(rest) = trimmed
            .strip_prefix(prefix)
            .or_else(|| trimmed.strip_prefix(&prefix.to_ascii_uppercase()))
        {
            entries.push((rest.trim().to_owned(), Vec::new()));
        } else if let Some((_, data_lines)) = entries.last_mut() {
            data_lines.push(trimmed.to_owned());
        }
    }
    entries
}

/// Lists all embedded `[Fonts]` and `[Graphics]` attachments in `script`.
#[must_use]
pub fn list_attachments(script: &ScriptFile) -> Vec<AttachmentEntry> {
    let mut out = Vec::new();
    for sec in &script.sections {
        let (kind, raw) = match sec {
            Section::Fonts(r) => (AttachmentKind::Font, r),
            Section::Graphics(r) => (AttachmentKind::Graphic, r),
            _ => continue,
        };
        for (filename, data_lines) in parse_section_entries(raw, kind) {
            let encoded_bytes: usize = data_lines.iter().map(String::len).sum();
            let decoded_bytes = (encoded_bytes * 3) / 4;
            out.push(AttachmentEntry {
                kind,
                filename,
                encoded_bytes,
                decoded_bytes,
            });
        }
    }
    out
}

/// Attaches raw bytes under `[Fonts]` or `[Graphics]` inside `script`.
pub fn attach_bytes(script: &mut ScriptFile, kind: AttachmentKind, filename: &str, bytes: &[u8]) {
    let clean_name = filename.trim();
    if clean_name.is_empty() {
        return;
    }
    let header_line = format!("{} {clean_name}", kind.header_prefix());
    let mut new_lines = Vec::new();
    new_lines.push(header_line);
    new_lines.extend(ass_uuencode(bytes));

    for sec in &mut script.sections {
        let target = match (kind, sec) {
            (AttachmentKind::Font, Section::Fonts(r))
            | (AttachmentKind::Graphic, Section::Graphics(r)) => Some(r),
            _ => None,
        };
        if let Some(raw) = target {
            raw.lines.extend(new_lines);
            return;
        }
    }

    let raw = RawSection {
        header: match kind {
            AttachmentKind::Font => "[Fonts]".to_owned(),
            AttachmentKind::Graphic => "[Graphics]".to_owned(),
        },
        lines: new_lines,
    };
    script.sections.push(match kind {
        AttachmentKind::Font => Section::Fonts(raw),
        AttachmentKind::Graphic => Section::Graphics(raw),
    });
}

/// Extracts and uudecodes the named attachment from `script`.
///
/// # Errors
/// Returns an error if the attachment is not found or fails ASS uudecoding.
pub fn extract_attachment_bytes(
    script: &ScriptFile,
    kind: AttachmentKind,
    filename: &str,
) -> Result<Vec<u8>, String> {
    for sec in &script.sections {
        let ((AttachmentKind::Font, Section::Fonts(raw))
        | (AttachmentKind::Graphic, Section::Graphics(raw))) = (kind, sec)
        else {
            continue;
        };
        for (name, data_lines) in parse_section_entries(raw, kind) {
            if name == filename {
                return ass_uudecode(&data_lines);
            }
        }
    }
    Err(format!("attachment '{filename}' not found"))
}

/// Deletes the first matching attachment from `script`, removing the section if empty.
/// Returns `true` if an attachment was removed.
pub fn delete_attachment(script: &mut ScriptFile, kind: AttachmentKind, filename: &str) -> bool {
    let mut removed = false;
    let mut remove_sec_idx = None;
    for (sec_idx, sec) in script.sections.iter_mut().enumerate() {
        let ((AttachmentKind::Font, Section::Fonts(raw))
        | (AttachmentKind::Graphic, Section::Graphics(raw))) = (kind, sec)
        else {
            continue;
        };
        let mut entries = parse_section_entries(raw, kind);
        if let Some(pos) = entries.iter().position(|(n, _)| n == filename) {
            entries.remove(pos);
            removed = true;
            if entries.is_empty() {
                remove_sec_idx = Some(sec_idx);
            } else {
                raw.lines.clear();
                for (n, data_lines) in entries {
                    raw.lines.push(format!("{} {n}", kind.header_prefix()));
                    raw.lines.extend(data_lines);
                }
            }
            break;
        }
    }
    if let Some(idx) = remove_sec_idx {
        script.sections.remove(idx);
    }
    removed
}

fn snapshot_attachment_sections(script: &ScriptFile) -> (Option<RawSection>, Option<RawSection>) {
    let mut fonts = None;
    let mut graphics = None;
    for sec in &script.sections {
        match sec {
            Section::Fonts(r) => fonts = Some(r.clone()),
            Section::Graphics(r) => graphics = Some(r.clone()),
            _ => {}
        }
    }
    (fonts, graphics)
}

/// Builds an atomic, undoable [`EditCommand::ReplaceAttachments`] attaching `bytes` to `script`.
#[must_use]
pub fn build_attach_command(
    script: &ScriptFile,
    kind: AttachmentKind,
    filename: &str,
    bytes: &[u8],
) -> EditCommand {
    let (before_fonts, before_graphics) = snapshot_attachment_sections(script);
    let mut tmp = ScriptFile::new_default();
    if let Some(ref f) = before_fonts {
        tmp.sections.push(Section::Fonts(f.clone()));
    }
    if let Some(ref g) = before_graphics {
        tmp.sections.push(Section::Graphics(g.clone()));
    }
    attach_bytes(&mut tmp, kind, filename, bytes);
    let (after_fonts, after_graphics) = snapshot_attachment_sections(&tmp);
    EditCommand::ReplaceAttachments {
        before_fonts,
        after_fonts,
        before_graphics,
        after_graphics,
    }
}

/// Builds an atomic, undoable [`EditCommand::ReplaceAttachments`] deleting `filename` from `script`.
#[must_use]
pub fn build_delete_attachment_command(
    script: &ScriptFile,
    kind: AttachmentKind,
    filename: &str,
) -> Option<EditCommand> {
    let (before_fonts, before_graphics) = snapshot_attachment_sections(script);
    let mut tmp = ScriptFile::new_default();
    if let Some(ref f) = before_fonts {
        tmp.sections.push(Section::Fonts(f.clone()));
    }
    if let Some(ref g) = before_graphics {
        tmp.sections.push(Section::Graphics(g.clone()));
    }
    if !delete_attachment(&mut tmp, kind, filename) {
        return None;
    }
    let (after_fonts, after_graphics) = snapshot_attachment_sections(&tmp);
    Some(EditCommand::ReplaceAttachments {
        before_fonts,
        after_fonts,
        before_graphics,
        after_graphics,
    })
}

/// Outcome emitted by [`show_attachments_manager`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachmentsAction {
    None,
    AttachFile {
        kind: AttachmentKind,
        filename: String,
        bytes: Vec<u8>,
    },
    Delete {
        kind: AttachmentKind,
        filename: String,
    },
    Close,
}

/// UI state for the Attachments Manager dialog.
#[derive(Debug, Clone, Default)]
pub struct AttachmentsDialogState {
    pub selected: Option<usize>,
    pub status_message: Option<String>,
    /// When `true` (headless/tests), disables spawning native `rfd` dialogs on button click.
    pub headless_no_rfd: bool,
}

fn format_size(bytes: usize) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

/// Renders the Attachments Manager dialog into `ui`.
#[allow(clippy::too_many_lines)]
pub fn show_attachments_manager(
    ui: &mut Ui,
    state: &mut AttachmentsDialogState,
    script: &ScriptFile,
    catalog: &Catalog,
) -> AttachmentsAction {
    let mut action = AttachmentsAction::None;
    let entries = list_attachments(script);
    if let Some(idx) = state.selected
        && idx >= entries.len()
    {
        state.selected = if entries.is_empty() {
            None
        } else {
            Some(entries.len() - 1)
        };
    }

    ui.label(
        RichText::new(format!(
            "Embedded Fonts & Graphics ({} attachment(s))",
            entries.len()
        ))
        .strong(),
    );

    ScrollArea::vertical()
        .id_salt("hlouis_attachments_list")
        .max_height(220.0)
        .show(ui, |ui| {
            if entries.is_empty() {
                ui.weak("No embedded fonts or graphics in this script.");
            } else {
                for (i, entry) in entries.iter().enumerate() {
                    let sel = state.selected == Some(i);
                    let row = format!(
                        "[{}]  {}  ({})",
                        entry.kind.label(),
                        entry.filename,
                        format_size(entry.decoded_bytes)
                    );
                    if ui.selectable_label(sel, row).clicked() {
                        state.selected = Some(i);
                    }
                }
            }
        });

    ui.separator();
    ui.horizontal_wrapped(|ui| {
        if ui.button("Attach Font...").clicked()
            && !state.headless_no_rfd
            && let Some(path) = rfd::FileDialog::new()
                .set_title("Attach Font")
                .add_filter("Fonts", &["ttf", "otf", "ttc", "woff", "woff2"])
                .pick_file()
        {
            match read_attachment_file(&path) {
                Ok((filename, bytes)) => {
                    state.status_message = Some(format!("Attached font '{filename}'."));
                    action = AttachmentsAction::AttachFile {
                        kind: AttachmentKind::Font,
                        filename,
                        bytes,
                    };
                }
                Err(err) => state.status_message = Some(err),
            }
        }
        if ui.button("Attach Graphic...").clicked()
            && !state.headless_no_rfd
            && let Some(path) = rfd::FileDialog::new()
                .set_title("Attach Graphic")
                .add_filter("Images", &["png", "jpg", "jpeg", "bmp", "gif", "ico"])
                .pick_file()
        {
            match read_attachment_file(&path) {
                Ok((filename, bytes)) => {
                    state.status_message = Some(format!("Attached graphic '{filename}'."));
                    action = AttachmentsAction::AttachFile {
                        kind: AttachmentKind::Graphic,
                        filename,
                        bytes,
                    };
                }
                Err(err) => state.status_message = Some(err),
            }
        }

        let has_sel = state.selected.is_some_and(|i| i < entries.len());
        if ui
            .add_enabled(has_sel, egui::Button::new("Extract..."))
            .clicked()
            && let Some(i) = state.selected
            && let Some(entry) = entries.get(i)
            && !state.headless_no_rfd
            && let Some(dest) = rfd::FileDialog::new()
                .set_title("Extract Attachment")
                .set_file_name(&entry.filename)
                .save_file()
        {
            match extract_attachment_bytes(script, entry.kind, &entry.filename)
                .and_then(|bytes| fs::write(&dest, bytes).map_err(|e| e.to_string()))
            {
                Ok(()) => {
                    state.status_message = Some(format!(
                        "Extracted '{}' to {}",
                        entry.filename,
                        dest.display()
                    ));
                }
                Err(err) => state.status_message = Some(format!("Extract failed: {err}")),
            }
        }

        if ui
            .add_enabled(has_sel, egui::Button::new("Delete"))
            .clicked()
            && let Some(i) = state.selected
            && let Some(entry) = entries.get(i)
        {
            state.status_message = Some(format!("Deleted '{}'.", entry.filename));
            action = AttachmentsAction::Delete {
                kind: entry.kind,
                filename: entry.filename.clone(),
            };
        }

        if ui
            .button(catalog.get("btn-close").unwrap_or("Close"))
            .clicked()
        {
            action = AttachmentsAction::Close;
        }
    });

    if let Some(ref msg) = state.status_message {
        ui.small(msg);
    }

    action
}

fn read_attachment_file(path: &Path) -> Result<(String, Vec<u8>), String> {
    let filename = path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| "invalid attachment filename".to_owned())?
        .to_owned();
    let bytes = fs::read(path).map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    Ok((filename, bytes))
}
