//! Aegisub 3.5.1 Attachments Manager (`[Fonts]` and `[Graphics]` embedded ASS attachments):
//! lossless ASS uuencode/uudecode, list, attach, extract, and delete.

use ass_core::{AttachmentSectionChange, EditCommand, RawSection, ScriptFile, Section};
use egui::{
    Color32, CornerRadius, Galley, ScrollArea, Sense, Shape, TextStyle, Ui, Vec2, epaint::RectShape,
};
use i18n_catalog::{Catalog, Locale};
use std::cell::RefCell;
use std::collections::HashSet;
use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use ui_theme::GalleyEpoch;

/// Supported font attachment file extensions (matching Aegisub 3.5.1).
pub const FONT_EXTENSIONS: &[&str] = &["ttf", "otf", "ttc"];

/// Supported graphic attachment file extensions (matching Aegisub 3.5.1).
pub const GRAPHIC_EXTENSIONS: &[&str] = &["bmp", "jpg", "jpeg", "gif", "png", "ico"];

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
    /// Zero-based occurrence index among attachments with the same `(kind, filename)` (`Opus #56`).
    pub occurrence: usize,
}

/// Zero-allocation ASCII case-insensitive prefix strip.
#[inline]
fn strip_prefix_ignore_ascii_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    s.get(..prefix.len())
        .filter(|head| head.eq_ignore_ascii_case(prefix))
        .map(|_| &s[prefix.len()..])
}

const ATTACHMENT_LINE_WIDTH: usize = 80;

/// Encodes raw binary bytes using ASS uuencoding (Aegisub `libaegisub/ass/uuencode.cpp`):
/// 3 bytes -> 4 ASCII characters (`value + 33`), wrapped at 80 characters per line.
#[must_use]
#[allow(clippy::cast_possible_truncation)]
pub fn ass_uuencode(data: &[u8]) -> Vec<String> {
    if data.is_empty() {
        return Vec::new();
    }
    let total_chars = (data.len() * 4).div_ceil(3);
    let mut lines = Vec::with_capacity(total_chars.div_ceil(ATTACHMENT_LINE_WIDTH));
    let mut line = String::with_capacity(ATTACHMENT_LINE_WIDTH);
    let push_byte = |b: u8, lines: &mut Vec<String>, line: &mut String| {
        if line.len() == ATTACHMENT_LINE_WIDTH {
            lines.push(std::mem::replace(
                line,
                String::with_capacity(ATTACHMENT_LINE_WIDTH),
            ));
        }
        line.push(char::from(b + 33));
    };

    let (chunks, rem) = data.as_chunks::<3>();
    for c in chunks {
        let v = (u32::from(c[0]) << 16) | (u32::from(c[1]) << 8) | u32::from(c[2]);
        push_byte(((v >> 18) & 0x3F) as u8, &mut lines, &mut line);
        push_byte(((v >> 12) & 0x3F) as u8, &mut lines, &mut line);
        push_byte(((v >> 6) & 0x3F) as u8, &mut lines, &mut line);
        push_byte((v & 0x3F) as u8, &mut lines, &mut line);
    }
    match rem.len() {
        1 => {
            let v = u32::from(rem[0]) << 16;
            push_byte(((v >> 18) & 0x3F) as u8, &mut lines, &mut line);
            push_byte(((v >> 12) & 0x3F) as u8, &mut lines, &mut line);
        }
        2 => {
            let v = (u32::from(rem[0]) << 16) | (u32::from(rem[1]) << 8);
            push_byte(((v >> 18) & 0x3F) as u8, &mut lines, &mut line);
            push_byte(((v >> 12) & 0x3F) as u8, &mut lines, &mut line);
            push_byte(((v >> 6) & 0x3F) as u8, &mut lines, &mut line);
        }
        _ => {}
    }
    if !line.is_empty() {
        lines.push(line);
    }
    lines
}

#[allow(clippy::cast_possible_truncation)]
fn ass_uudecode_lines<'a, I>(lines: I, capacity_hint: usize) -> Result<Vec<u8>, String>
where
    I: IntoIterator<Item = &'a str>,
{
    let mut out = Vec::with_capacity((capacity_hint * 3) / 4);
    let mut group = [0u8; 4];
    let mut g_len = 0usize;

    for line in lines {
        for b in line.trim().bytes() {
            if !(33..=96).contains(&b) {
                return Err(format!("invalid ASS uuencode byte: {b}"));
            }
            group[g_len] = b - 33;
            g_len += 1;
            if g_len == 4 {
                let v = (u32::from(group[0]) << 18)
                    | (u32::from(group[1]) << 12)
                    | (u32::from(group[2]) << 6)
                    | u32::from(group[3]);
                out.push(((v >> 16) & 0xFF) as u8);
                out.push(((v >> 8) & 0xFF) as u8);
                out.push((v & 0xFF) as u8);
                g_len = 0;
            }
        }
    }
    match g_len {
        1 => return Err("truncated ASS uuencode stream (trailing 1-byte group)".to_owned()),
        2 => {
            let v = (u32::from(group[0]) << 18) | (u32::from(group[1]) << 12);
            out.push(((v >> 16) & 0xFF) as u8);
        }
        3 => {
            let v = (u32::from(group[0]) << 18)
                | (u32::from(group[1]) << 12)
                | (u32::from(group[2]) << 6);
            out.push(((v >> 16) & 0xFF) as u8);
            out.push(((v >> 8) & 0xFF) as u8);
        }
        _ => {}
    }
    Ok(out)
}

/// Decodes ASS uuencoded lines back into raw binary bytes in a single pass.
///
/// # Errors
/// Returns an error if any character falls outside the valid ASS uuencode range (`33..=96`)
/// or if the encoded stream has a truncated trailing 1-character remainder.
pub fn ass_uudecode(lines: &[String]) -> Result<Vec<u8>, String> {
    let total_chars: usize = lines.iter().map(|l| l.trim().len()).sum();
    ass_uudecode_lines(lines.iter().map(String::as_str), total_chars)
}

fn is_ignored_attachment_line(trimmed: &str) -> bool {
    // Semicolon is a valid ASS uuencode digit. Inside an attachment, prefer
    // data when the line fits the payload alphabet and wrapping. Ordinary
    // comments such as "; note" cannot be uuencoded data.
    trimmed.is_empty()
        || (trimmed.starts_with(';')
            && (!(2..=ATTACHMENT_LINE_WIDTH).contains(&trimmed.len())
                || trimmed.len() % 4 == 1
                || !trimmed.bytes().all(|b| (33..=96).contains(&b))))
}

/// Parses a `[Fonts]` or `[Graphics]` raw section into `(filename, line_slice)` entries
/// borrowing directly from `raw.lines` without cloning data lines.
///
/// Skips comments and ignores blank header filenames (`fontname:` / `filename:`
/// with empty remainder), but preserves payload lines starting with a semicolon.
fn parse_section_slices(raw: &RawSection, kind: AttachmentKind) -> Vec<(&str, Vec<&str>)> {
    let prefix = kind.header_prefix();
    let mut entries: Vec<(&str, Vec<&str>)> = Vec::new();
    let mut active_header_valid = false;
    for line in &raw.lines {
        let trimmed = line.trim();
        if is_ignored_attachment_line(trimmed) {
            continue;
        }
        if let Some(rest) = strip_prefix_ignore_ascii_case(trimmed, prefix) {
            let name = rest.trim();
            if name.is_empty() {
                active_header_valid = false;
            } else {
                active_header_valid = true;
                entries.push((name, Vec::new()));
            }
        } else if active_header_valid && let Some((_, data_lines)) = entries.last_mut() {
            data_lines.push(trimmed);
        }
    }
    entries
}

/// Lists all embedded `[Fonts]` and `[Graphics]` attachments in `script` without cloning
/// any uuencoded payload lines.
#[must_use]
pub fn list_attachments(script: &ScriptFile) -> Vec<AttachmentEntry> {
    let mut out = Vec::new();
    list_attachments_into(script, &mut out);
    out
}

fn list_attachments_into(script: &ScriptFile, out: &mut Vec<AttachmentEntry>) {
    out.clear();
    for sec in &script.sections {
        let (kind, raw) = match sec {
            Section::Fonts(r) => (AttachmentKind::Font, r),
            Section::Graphics(r) => (AttachmentKind::Graphic, r),
            _ => continue,
        };
        let prefix = kind.header_prefix();
        let mut current: Option<AttachmentEntry> = None;
        for line in &raw.lines {
            let trimmed = line.trim();
            if is_ignored_attachment_line(trimmed) {
                continue;
            }
            if let Some(rest) = strip_prefix_ignore_ascii_case(trimmed, prefix) {
                if let Some(mut entry) = current.take() {
                    entry.decoded_bytes = (entry.encoded_bytes * 3) / 4;
                    out.push(entry);
                }
                let name = rest.trim();
                if !name.is_empty() {
                    let occurrence = out
                        .iter()
                        .filter(|e| e.kind == kind && e.filename == name)
                        .count();
                    current = Some(AttachmentEntry {
                        kind,
                        filename: name.to_owned(),
                        encoded_bytes: 0,
                        decoded_bytes: 0,
                        occurrence,
                    });
                }
            } else if let Some(ref mut entry) = current {
                entry.encoded_bytes += trimmed.len();
            }
        }
        if let Some(mut entry) = current {
            entry.decoded_bytes = (entry.encoded_bytes * 3) / 4;
            out.push(entry);
        }
    }
}

fn is_windows_reserved_dos_device(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).trim_end();
    let bytes = stem.as_bytes();
    matches!(
        bytes.len(),
        3 if bytes.eq_ignore_ascii_case(b"CON")
            || bytes.eq_ignore_ascii_case(b"PRN")
            || bytes.eq_ignore_ascii_case(b"AUX")
            || bytes.eq_ignore_ascii_case(b"NUL")
    ) || (bytes.len() == 4
        && (bytes[..3].eq_ignore_ascii_case(b"COM") || bytes[..3].eq_ignore_ascii_case(b"LPT"))
        && matches!(bytes[3], b'1'..=b'9'))
}

/// Sanitizes an untrusted attachment header filename down to a safe single-component basename,
/// blocking path traversal, Windows special characters, and reserved DOS device names
/// (`CON`, `PRN`, `AUX`, `NUL`, `COM1..9`, `LPT1..9`, even with extensions like `CON.ttf`).
#[must_use]
pub fn sanitize_attachment_filename(raw: &str) -> String {
    let trimmed = raw.trim().replace('\\', "/");
    let base = trimmed.rsplit('/').next().unwrap_or(&trimmed);
    let cleaned: String = base
        .chars()
        .map(|c| {
            if matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect();
    let trimmed_dots = cleaned.trim_matches(['.', ' ']);
    if trimmed_dots.is_empty() {
        "attachment.bin".to_owned()
    } else if is_windows_reserved_dos_device(trimmed_dots) {
        format!("_{trimmed_dots}")
    } else {
        trimmed_dots.to_owned()
    }
}

/// Attaches raw bytes under `[Fonts]` or `[Graphics]` inside `script`.
pub fn attach_bytes(script: &mut ScriptFile, kind: AttachmentKind, filename: &str, bytes: &[u8]) {
    let clean_name: String = filename
        .trim()
        .chars()
        .filter(|&c| !matches!(c, '\r' | '\n' | '\0'))
        .collect();
    if clean_name.is_empty() {
        return;
    }
    // Replace any existing attachment with the same name so newer versions never become shadowed.
    while delete_attachment(script, kind, &clean_name) {}
    let header_line = format!("{} {clean_name}", kind.header_prefix());
    let encoded = ass_uuencode(bytes);
    let mut new_lines = Vec::with_capacity(encoded.len() + 1);
    new_lines.push(header_line);
    new_lines.extend(encoded);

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

/// Extracts and uudecodes the first matching named attachment from `script`.
///
/// # Errors
/// Returns an error if the attachment is not found or fails ASS uudecoding.
pub fn extract_attachment_bytes(
    script: &ScriptFile,
    kind: AttachmentKind,
    filename: &str,
) -> Result<Vec<u8>, String> {
    extract_attachment_bytes_occurrence(script, kind, filename, 0)
}

/// Extracts and uudecodes the `occurrence`-th (0-based) matching attachment named `filename`
/// from `script` (`Opus #56`).
///
/// # Errors
/// Returns an error if that occurrence is not found or fails ASS uudecoding.
pub fn extract_attachment_bytes_occurrence(
    script: &ScriptFile,
    kind: AttachmentKind,
    filename: &str,
    occurrence: usize,
) -> Result<Vec<u8>, String> {
    let mut matched_seen = 0usize;
    for sec in &script.sections {
        let ((AttachmentKind::Font, Section::Fonts(raw))
        | (AttachmentKind::Graphic, Section::Graphics(raw))) = (kind, sec)
        else {
            continue;
        };
        for (name, data_lines) in parse_section_slices(raw, kind) {
            if name == filename {
                if matched_seen == occurrence {
                    let total: usize = data_lines.iter().map(|l| l.len()).sum();
                    return ass_uudecode_lines(data_lines, total);
                }
                matched_seen += 1;
            }
        }
    }
    Err(format!("attachment '{filename}' not found"))
}

/// Deletes the first matching attachment from `script`, removing the section if empty
/// while preserving `; comment` lines in sections that retain entries.
/// Returns `true` if an attachment was removed.
pub fn delete_attachment(script: &mut ScriptFile, kind: AttachmentKind, filename: &str) -> bool {
    delete_attachment_occurrence(script, kind, filename, 0)
}

/// Deletes the `occurrence`-th (0-based) matching attachment named `filename` from `script`,
/// preserving comments when other entries remain. Returns `true` if removed.
pub fn delete_attachment_occurrence(
    script: &mut ScriptFile,
    kind: AttachmentKind,
    filename: &str,
    occurrence: usize,
) -> bool {
    let prefix = kind.header_prefix();
    let mut removed = false;
    let mut remove_sec_idx = None;
    let mut matched_seen = 0usize;

    for (sec_idx, sec) in script.sections.iter_mut().enumerate() {
        let ((AttachmentKind::Font, Section::Fonts(raw))
        | (AttachmentKind::Graphic, Section::Graphics(raw))) = (kind, sec)
        else {
            continue;
        };

        let mut delete_range = None;
        let mut attachment_count = 0;
        for (idx, line) in raw.lines.iter().enumerate() {
            let Some(rest) = strip_prefix_ignore_ascii_case(line.trim(), prefix) else {
                continue;
            };
            // Any header, including an empty one, ends the previous payload.
            if let Some((_, end)) = &mut delete_range
                && *end == raw.lines.len()
            {
                *end = idx;
            }
            let name = rest.trim();
            if !name.is_empty() {
                attachment_count += 1;
                if name == filename && delete_range.is_none() {
                    if matched_seen == occurrence {
                        delete_range = Some((idx, raw.lines.len()));
                    } else {
                        matched_seen += 1;
                    }
                }
            }
        }

        if let Some((start, end)) = delete_range {
            removed = true;
            if attachment_count == 1 {
                remove_sec_idx = Some(sec_idx);
            } else {
                // Keep other attachments and ordinary comments verbatim.
                let mut idx = 0;
                raw.lines.retain(|line| {
                    let keep = idx < start || idx >= end || is_ignored_attachment_line(line.trim());
                    idx += 1;
                    keep
                });
            }
            break;
        }
    }
    if let Some(idx) = remove_sec_idx {
        script.sections.remove(idx);
    }
    removed
}

/// How a confirmed attachment batch handles conflicting names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachmentConflictChoice {
    Replace,
    KeepBoth,
}

fn stored_attachment_name(filename: &str) -> String {
    filename
        .trim()
        .chars()
        .filter(|&c| !matches!(c, '\r' | '\n' | '\0'))
        .collect()
}

fn attachment_name_key(name: &str) -> String {
    // Ordinal case-insensitive matching: fold one character at a time without converting a
    // single character into an unrelated multi-character filename (e.g. ß is not SS).
    name.chars()
        .map(|ch| {
            let mut upper = ch.to_uppercase();
            let first = upper.next().unwrap_or(ch);
            if upper.next().is_some() { ch } else { first }
        })
        .collect()
}

fn existing_attachment_keys(script: &ScriptFile, kind: AttachmentKind) -> HashSet<String> {
    list_attachments(script)
        .into_iter()
        .filter(|entry| entry.kind == kind)
        .map(|entry| attachment_name_key(&entry.filename))
        .collect()
}

/// Returns display names that collide with this document or earlier files in the same batch.
#[must_use]
pub fn conflicting_attachment_names(
    script: &ScriptFile,
    kind: AttachmentKind,
    items: &[(String, Vec<u8>)],
) -> Vec<String> {
    let mut used = existing_attachment_keys(script, kind);
    let mut shown = HashSet::new();
    items
        .iter()
        .map(|(name, _)| stored_attachment_name(name))
        .filter(|name| {
            if name.is_empty() {
                return false;
            }
            let key = attachment_name_key(name);
            !used.insert(key.clone()) && shown.insert(key)
        })
        .collect()
}

fn unused_attachment_name(
    name: &str,
    used: &mut HashSet<String>,
    incoming: &HashSet<String>,
) -> String {
    let (stem, extension) = name
        .rsplit_once('.')
        .map_or((name, ""), |(stem, extension)| {
            if stem.is_empty() {
                (name, "")
            } else {
                (stem, extension)
            }
        });
    for number in 2u64.. {
        let tail = if extension.is_empty() {
            format!(" ({number})")
        } else {
            format!(" ({number}).{extension}")
        };
        let mut units = tail.encode_utf16().count();
        let keepable: String = stem
            .chars()
            .take_while(|ch| {
                units += ch.len_utf16();
                units <= 255
            })
            .collect();
        let candidate = keepable + &tail;
        let key = attachment_name_key(&candidate);
        if !incoming.contains(&key) && used.insert(key) {
            return candidate;
        }
    }
    unreachable!("a finite attachment batch cannot occupy every filename")
}

fn attachment_batch_to_embed<'a>(
    script: &ScriptFile,
    kind: AttachmentKind,
    items: &'a [(String, Vec<u8>)],
    choice: AttachmentConflictChoice,
) -> Vec<(String, &'a [u8])> {
    let normalized: Vec<_> = items
        .iter()
        .filter_map(|(name, bytes)| {
            let name = stored_attachment_name(name);
            (!name.is_empty()).then_some((name, bytes.as_slice()))
        })
        .collect();
    match choice {
        AttachmentConflictChoice::Replace => {
            let mut seen = HashSet::new();
            let mut result: Vec<_> = normalized
                .into_iter()
                .rev()
                .filter(|(name, _)| seen.insert(attachment_name_key(name)))
                .collect();
            result.reverse();
            result
        }
        AttachmentConflictChoice::KeepBoth => {
            let mut used = existing_attachment_keys(script, kind);
            let incoming = normalized
                .iter()
                .map(|(name, _)| attachment_name_key(name))
                .collect();
            normalized
                .into_iter()
                .map(|(name, bytes)| {
                    if used.insert(attachment_name_key(&name)) {
                        (name, bytes)
                    } else {
                        (unused_attachment_name(&name, &mut used, &incoming), bytes)
                    }
                })
                .collect()
        }
    }
}

fn attachment_raw(section: &Section, kind: AttachmentKind) -> Option<&RawSection> {
    match (section, kind) {
        (Section::Fonts(raw), AttachmentKind::Font)
        | (Section::Graphics(raw), AttachmentKind::Graphic) => Some(raw),
        _ => None,
    }
}

fn attachment_section(raw: RawSection, kind: AttachmentKind) -> Section {
    match kind {
        AttachmentKind::Font => Section::Fonts(raw),
        AttachmentKind::Graphic => Section::Graphics(raw),
    }
}

fn drop_replaced_attachment_blocks(
    raw: &mut RawSection,
    kind: AttachmentKind,
    replaced: &HashSet<String>,
) {
    let mut dropping = false;
    raw.lines.retain(|line| {
        let line = line.trim();
        if let Some(name) = strip_prefix_ignore_ascii_case(line, kind.header_prefix()) {
            dropping = replaced.contains(&attachment_name_key(name.trim()));
        }
        !dropping || is_ignored_attachment_line(line)
    });
}

/// Builds a single undoable command after the caller asks about duplicates.
/// Unchanged sections and all event data are left out of the undo command.
#[must_use]
pub fn build_reviewed_attachment_command(
    script: &ScriptFile,
    kind: AttachmentKind,
    items: &[(String, Vec<u8>)],
    choice: AttachmentConflictChoice,
) -> Option<EditCommand> {
    let output = attachment_batch_to_embed(script, kind, items, choice);
    if output.is_empty() {
        return None;
    }

    let replaced: HashSet<_> = if choice == AttachmentConflictChoice::Replace {
        output
            .iter()
            .map(|(name, _)| attachment_name_key(name))
            .collect()
    } else {
        HashSet::new()
    };
    let mut new_lines = Vec::new();
    for (name, bytes) in output {
        new_lines.push(format!("{} {name}", kind.header_prefix()));
        new_lines.extend(ass_uuencode(bytes));
    }
    let mut changes = Vec::new();
    for (index, section) in script.sections.iter().enumerate() {
        let Some(before) = attachment_raw(section, kind) else {
            continue;
        };
        let has_replaced = !replaced.is_empty()
            && before.lines.iter().any(|line| {
                strip_prefix_ignore_ascii_case(line.trim(), kind.header_prefix())
                    .is_some_and(|name| replaced.contains(&attachment_name_key(name.trim())))
            });
        if new_lines.is_empty() && !has_replaced {
            continue;
        }
        let mut after = before.clone();
        if has_replaced {
            drop_replaced_attachment_blocks(&mut after, kind, &replaced);
        }
        if !new_lines.is_empty() {
            after.lines.append(&mut new_lines);
        }
        changes.push(AttachmentSectionChange {
            index,
            before: Some(section.clone()),
            after: attachment_section(after, kind),
        });
    }
    if !new_lines.is_empty() {
        let header = match kind {
            AttachmentKind::Font => "[Fonts]",
            AttachmentKind::Graphic => "[Graphics]",
        };
        changes.push(AttachmentSectionChange {
            index: script.sections.len(),
            before: None,
            after: attachment_section(
                RawSection {
                    header: header.to_owned(),
                    lines: new_lines,
                },
                kind,
            ),
        });
    }
    Some(EditCommand::EditAttachmentSections(changes))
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

fn build_attach_with(script: &ScriptFile, apply: impl FnOnce(&mut ScriptFile)) -> EditCommand {
    let (before_fonts, before_graphics) = snapshot_attachment_sections(script);
    let mut tmp = ScriptFile::new_default();
    if let Some(ref f) = before_fonts {
        tmp.sections.push(Section::Fonts(f.clone()));
    }
    if let Some(ref g) = before_graphics {
        tmp.sections.push(Section::Graphics(g.clone()));
    }
    apply(&mut tmp);
    let (after_fonts, after_graphics) = snapshot_attachment_sections(&tmp);
    EditCommand::ReplaceAttachments {
        before_fonts,
        after_fonts,
        before_graphics,
        after_graphics,
    }
}

/// Builds an atomic, undoable [`EditCommand::ReplaceAttachments`] attaching `bytes` to `script`.
#[must_use]
pub fn build_attach_command(
    script: &ScriptFile,
    kind: AttachmentKind,
    filename: &str,
    bytes: &[u8],
) -> EditCommand {
    build_attach_with(script, |tmp| attach_bytes(tmp, kind, filename, bytes))
}

/// Builds a single atomic [`EditCommand::ReplaceAttachments`] attaching all `items` in order,
/// so multi-file attach preserves every item in one undo step.
#[must_use]
pub fn build_attach_many_command(
    script: &ScriptFile,
    kind: AttachmentKind,
    items: &[(String, Vec<u8>)],
) -> EditCommand {
    build_attach_with(script, |tmp| {
        for (filename, bytes) in items {
            attach_bytes(tmp, kind, filename, bytes);
        }
    })
}

/// Builds an atomic, undoable [`EditCommand::ReplaceAttachments`] deleting the first
/// `filename` entry from `script`.
#[must_use]
pub fn build_delete_attachment_command(
    script: &ScriptFile,
    kind: AttachmentKind,
    filename: &str,
) -> Option<EditCommand> {
    build_delete_attachment_occurrence_command(script, kind, filename, 0)
}

/// Builds an atomic, undoable [`EditCommand::ReplaceAttachments`] deleting the `occurrence`-th
/// (0-based) `filename` entry from `script` (`Opus #56`).
#[must_use]
pub fn build_delete_attachment_occurrence_command(
    script: &ScriptFile,
    kind: AttachmentKind,
    filename: &str,
    occurrence: usize,
) -> Option<EditCommand> {
    let (before_fonts, before_graphics) = snapshot_attachment_sections(script);
    let mut tmp = ScriptFile::new_default();
    if let Some(ref f) = before_fonts {
        tmp.sections.push(Section::Fonts(f.clone()));
    }
    if let Some(ref g) = before_graphics {
        tmp.sections.push(Section::Graphics(g.clone()));
    }
    if !delete_attachment_occurrence(&mut tmp, kind, filename, occurrence) {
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
    /// Multi-file batch attach in a single command (`Opus #20`).
    AttachFiles {
        kind: AttachmentKind,
        items: Vec<(String, Vec<u8>)>,
    },
    /// Host should open an owner-parented multi-file open picker when no global hook is set.
    RequestAttachFiles {
        kind: AttachmentKind,
    },
    /// Host should open an owner-parented save picker for `(kind, filename, occurrence)`.
    RequestExtract {
        kind: AttachmentKind,
        filename: String,
        occurrence: usize,
    },
    Delete {
        kind: AttachmentKind,
        filename: String,
        occurrence: usize,
    },
    Help,
    Close,
}

#[derive(Debug, Clone)]
enum AttachmentsStatusDetail {
    Deleted { name: String },
    Extracted { name: String, path: String },
    ExtractFailed { error: String },
    InvalidFilename,
    ReadFailed { path: String, error: String },
}

impl AttachmentsStatusDetail {
    fn render(&self, catalog: &Catalog) -> String {
        let mut msg = String::new();
        match self {
            Self::Deleted { name } => {
                if !catalog.format_into(
                    "status-deleted-attachment",
                    &[("name", name.as_str())],
                    &mut msg,
                ) {
                    msg = format!("Deleted '{name}'.");
                }
            }
            Self::Extracted { name, path } => {
                if !catalog.format_into(
                    "status-extracted-attachment",
                    &[("name", name.as_str()), ("path", path.as_str())],
                    &mut msg,
                ) {
                    msg = format!("Extracted '{name}' to {path}");
                }
            }
            Self::ExtractFailed { error } => {
                if !catalog.format_into(
                    "err-extract-failed",
                    &[("error", error.as_str())],
                    &mut msg,
                ) {
                    msg = format!("Extract failed: {error}");
                }
            }
            Self::InvalidFilename => {
                catalog
                    .get("err-invalid-attachment-name")
                    .unwrap_or("invalid attachment filename")
                    .clone_into(&mut msg);
            }
            Self::ReadFailed { path, error } => {
                if !catalog.format_into(
                    "err-read-file",
                    &[("path", path.as_str()), ("error", error.as_str())],
                    &mut msg,
                ) {
                    msg = format!("failed to read {path}: {error}");
                }
            }
        }
        msg
    }
}

/// Opaque locale-aware status cache stored on [`AttachmentsDialogState`].
#[doc(hidden)]
#[derive(Debug, Clone, Default)]
pub struct AttachmentsStatusCache {
    detail: Option<(AttachmentsStatusDetail, String)>,
    last_ui_locale: Option<Locale>,
}

/// UI state for the Attachments Manager dialog.
#[derive(Debug, Clone, Default)]
pub struct AttachmentsDialogState {
    pub selected: Option<usize>,
    pub status_message: Option<String>,
    /// When `true` (headless/tests), disables spawning native `rfd` dialogs on button click.
    pub headless_no_rfd: bool,
    #[doc(hidden)]
    pub status_cache: AttachmentsStatusCache,
}

impl AttachmentsDialogState {
    /// Clears the current status banner and any cached localized status metadata.
    pub fn clear_status(&mut self) {
        self.status_message = None;
        self.status_cache.detail = None;
    }

    fn set_tracked_status(&mut self, detail: AttachmentsStatusDetail, catalog: &Catalog) {
        let rendered = detail.render(catalog);
        self.status_message = Some(rendered.clone());
        self.status_cache.detail = Some((detail, rendered));
        self.status_cache.last_ui_locale = Some(catalog.locale());
    }

    fn sync_locale_status(&mut self, catalog: &Catalog) {
        if let Some((_, ref expected)) = self.status_cache.detail
            && self.status_message.as_deref() != Some(expected.as_str())
        {
            self.status_cache.detail = None;
        }
        let locale = catalog.locale();
        if self
            .status_cache
            .last_ui_locale
            .is_some_and(|prev| prev != locale)
        {
            if let Some((ref detail, _)) = self.status_cache.detail {
                let rendered = detail.render(catalog);
                self.status_message = Some(rendered.clone());
                self.status_cache.detail = Some((detail.clone(), rendered));
            } else {
                // Untracked external status belongs to the previous UI locale.
                self.status_message = None;
            }
        }
        self.status_cache.last_ui_locale = Some(locale);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AttachmentsFingerprint {
    section_count: usize,
    total_lines: usize,
    hash_a: u64,
    hash_b: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct StaticAttKey {
    epoch: u64,
    locale: Locale,
    body_size_bits: u32,
    btn_size_bits: u32,
    pad_x_bits: u32,
    gap_bits: u32,
    strong_color: Color32,
    weak_color: Color32,
}

struct StaticAttGalleys {
    col_name: Arc<Galley>,
    col_size: Arc<Galley>,
    col_group: Arc<Galley>,
    group_font: Arc<Galley>,
    group_graphic: Arc<Galley>,
    empty_lbl: Arc<Galley>,
    btn_attach_font: Arc<Galley>,
    btn_attach_gfx: Arc<Galley>,
    btn_extract: Arc<Galley>,
    btn_delete: Arc<Galley>,
    btn_help: Arc<Galley>,
    btn_close: Arc<Galley>,
    left_w: f32,
    right_w: f32,
}

#[derive(Default)]
struct AttachmentsUiCache {
    epoch: GalleyEpoch,
    last_pass: u64,
    static_key: Option<StaticAttKey>,
    static_galleys: Option<StaticAttGalleys>,
    fp: Option<AttachmentsFingerprint>,
    entries: Vec<AttachmentEntry>,
    sizes: Vec<String>,
    row_galleys: Vec<(Arc<Galley>, Arc<Galley>)>,
    row_galleys_epoch: Option<u64>,
    row_galleys_body_bits: u32,
}

thread_local! {
    static ATTACHMENTS_UI_CACHE: RefCell<AttachmentsUiCache> = RefCell::new(AttachmentsUiCache::default());
}

#[inline]
fn mix_u64(h: u64, v: u64) -> u64 {
    h.rotate_left(7)
        .wrapping_add(v)
        .wrapping_mul(0x9E37_79B9_7F4A_7C15)
}

#[inline]
fn mix_sample_str(mut h: u64, s: &str) -> u64 {
    h = mix_u64(h, s.as_ptr() as usize as u64);
    h = mix_u64(h, s.len() as u64);
    let bytes = s.as_bytes();
    let sample = &bytes[..bytes.len().min(32)];
    for &b in sample {
        h = mix_u64(h, u64::from(b));
    }
    h
}

/// Computes an O(#sections), zero-allocation fingerprint of the `[Fonts]` and `[Graphics]`
/// sections so steady-state UI frames avoid re-scanning hundreds of uuencoded lines.
#[inline]
fn compute_attachments_fingerprint(script: &ScriptFile) -> AttachmentsFingerprint {
    let mut section_count = 0usize;
    let mut total_lines = 0usize;
    let mut hash_a = 0x517C_C1B7_2722_0A95u64;
    let mut hash_b = 0xA076_1D64_78BD_642Fu64;
    for sec in &script.sections {
        let (tag, raw) = match sec {
            Section::Fonts(r) => (1u64, r),
            Section::Graphics(r) => (2u64, r),
            _ => continue,
        };
        section_count += 1;
        let len = raw.lines.len();
        total_lines += len;
        hash_a = mix_u64(hash_a, tag);
        hash_a = mix_u64(hash_a, raw.lines.as_ptr() as usize as u64);
        hash_a = mix_u64(hash_a, len as u64);
        if let Some(first) = raw.lines.first() {
            hash_b = mix_sample_str(hash_b, first);
        }
        if len > 2 {
            hash_b = mix_sample_str(hash_b, &raw.lines[len / 2]);
        }
        if len > 1
            && let Some(last) = raw.lines.last()
        {
            hash_b = mix_sample_str(hash_b, last);
        }
    }
    AttachmentsFingerprint {
        section_count,
        total_lines,
        hash_a,
        hash_b,
    }
}

fn write_size(out: &mut String, bytes: usize) {
    if bytes >= 1024 * 1024 {
        let _ = write!(out, "{:.1} MB", bytes as f64 / (1024.0 * 1024.0));
    } else if bytes >= 1024 {
        let _ = write!(out, "{:.1} KB", bytes as f64 / 1024.0);
    } else {
        let _ = write!(out, "{bytes} B");
    }
}

fn build_static_att_galleys(
    mut layout: impl FnMut(&str, &egui::FontId, Color32) -> Arc<Galley>,
    catalog: &Catalog,
    body_font: &egui::FontId,
    btn_font: &egui::FontId,
    colors: (Color32, Color32),
    btn_metrics: (f32, f32),
) -> StaticAttGalleys {
    let (strong_color, weak_color) = colors;
    let (pad_x, gap) = btn_metrics;
    let ph = Color32::PLACEHOLDER;
    let mut build = |key: &str, fb: &str, font: &egui::FontId, col: Color32| {
        layout(catalog.get(key).unwrap_or(fb), font, col)
    };
    let col_name = build(
        "dlg-attach-col-name",
        "Attachment name",
        body_font,
        strong_color,
    );
    let col_size = build("dlg-attach-col-size", "Size", body_font, strong_color);
    let col_group = build("dlg-attach-col-group", "Group", body_font, strong_color);
    let group_font = build(
        "dlg-attach-group-font",
        AttachmentKind::Font.label(),
        body_font,
        ph,
    );
    let group_graphic = build(
        "dlg-attach-group-graphic",
        AttachmentKind::Graphic.label(),
        body_font,
        ph,
    );
    let empty_lbl = build(
        "dlg-attach-empty",
        "No embedded fonts or graphics in this script.",
        body_font,
        weak_color,
    );
    let btn_attach_font = build("dlg-attach-font", "Attach Font", btn_font, ph);
    let btn_attach_gfx = build("dlg-attach-graphics", "Attach Graphics", btn_font, ph);
    let btn_extract = build("dlg-attach-extract", "Extract", btn_font, ph);
    let btn_delete = build("btn-delete", "Delete", btn_font, ph);
    let btn_help = build("btn-help", "Help", btn_font, ph);
    let btn_close = build("btn-close", "Close", btn_font, ph);
    let left_w = (btn_attach_font.size().x + pad_x)
        + gap
        + (btn_attach_gfx.size().x + pad_x)
        + gap
        + (btn_extract.size().x + pad_x)
        + gap
        + (btn_delete.size().x + pad_x);
    let right_w =
        (btn_help.size().x + pad_x).max(78.0) + gap + (btn_close.size().x + pad_x).max(78.0);
    StaticAttGalleys {
        col_name,
        col_size,
        col_group,
        group_font,
        group_graphic,
        empty_lbl,
        btn_attach_font,
        btn_attach_gfx,
        btn_extract,
        btn_delete,
        btn_help,
        btn_close,
        left_w,
        right_w,
    }
}

impl AttachmentsUiCache {
    fn sync(&mut self, ui: &Ui, script: &ScriptFile, catalog: &Catalog) {
        let epoch_gen = self.epoch.sync(ui.ctx());
        let style = ui.style();
        let body_font = TextStyle::Body.resolve(style);
        let btn_font = TextStyle::Button.resolve(style);
        let pad_x = style.spacing.button_padding.x * 2.0;
        let gap = style.spacing.item_spacing.x;
        let visuals = ui.visuals();
        let strong_color = visuals.strong_text_color();
        let weak_color = visuals.weak_text_color();

        let sk = StaticAttKey {
            epoch: epoch_gen,
            locale: catalog.locale(),
            body_size_bits: body_font.size.to_bits(),
            btn_size_bits: btn_font.size.to_bits(),
            pad_x_bits: pad_x.to_bits(),
            gap_bits: gap.to_bits(),
            strong_color,
            weak_color,
        };
        let static_dirty = self.static_key != Some(sk) || self.static_galleys.is_none();

        let fp = compute_attachments_fingerprint(script);
        let data_dirty = self.fp != Some(fp);
        if data_dirty {
            list_attachments_into(script, &mut self.entries);
            self.sizes.clear();
            self.sizes.reserve(self.entries.len());
            for entry in &self.entries {
                let mut sz = String::with_capacity(16);
                write_size(&mut sz, entry.decoded_bytes);
                self.sizes.push(sz);
            }
            self.fp = Some(fp);
        }

        let rows_dirty = data_dirty
            || self.row_galleys_epoch != Some(epoch_gen)
            || self.row_galleys_body_bits != sk.body_size_bits
            || self.row_galleys.len() != self.entries.len();

        if !static_dirty && !rows_dirty {
            return;
        }

        ui.ctx().fonts_mut(|f| {
            if static_dirty {
                self.static_galleys = Some(build_static_att_galleys(
                    |text, font, color| f.layout_no_wrap(text.to_owned(), font.clone(), color),
                    catalog,
                    &body_font,
                    &btn_font,
                    (strong_color, weak_color),
                    (pad_x, gap),
                ));
                self.static_key = Some(sk);
            }

            if rows_dirty {
                self.row_galleys.clear();
                self.row_galleys.reserve(self.entries.len());
                for (entry, size_str) in self.entries.iter().zip(self.sizes.iter()) {
                    let name_g = f.layout_no_wrap(
                        entry.filename.clone(),
                        body_font.clone(),
                        Color32::PLACEHOLDER,
                    );
                    let size_g =
                        f.layout_no_wrap(size_str.clone(), body_font.clone(), Color32::PLACEHOLDER);
                    self.row_galleys.push((name_g, size_g));
                }
                self.row_galleys_epoch = Some(epoch_gen);
                self.row_galleys_body_bits = sk.body_size_bits;
            }
        });
    }
}

/// Paints a lightweight labeled button directly using a cached `Galley` without `add_enabled`
/// child `Ui` scopes or `WidgetText` re-wrapping.
#[inline]
fn fast_button(ui: &mut Ui, enabled: bool, galley: &Arc<Galley>, request_focus: bool) -> bool {
    let pad = ui.spacing().button_padding;
    let size = Vec2::new(
        galley.size().x + pad.x * 2.0,
        (galley.size().y + pad.y * 2.0).max(ui.spacing().interact_size.y),
    );
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, resp) = ui.allocate_exact_size(size, sense);
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, galley.text()));
    if request_focus {
        resp.request_focus();
    }
    if ui.is_rect_visible(rect) {
        let visuals = if enabled {
            ui.style().interact(&resp)
        } else {
            &ui.visuals().widgets.noninteractive
        };
        let painter = ui.painter();
        painter.rect(
            rect,
            visuals.corner_radius,
            visuals.weak_bg_fill,
            visuals.bg_stroke,
            egui::StrokeKind::Inside,
        );
        let text_pos = egui::pos2(
            rect.center().x - galley.size().x * 0.5,
            rect.center().y - galley.size().y * 0.5,
        );
        painter.galley(text_pos, Arc::clone(galley), visuals.text_color());
    }
    enabled && resp.clicked()
}

fn render_attachment_header(
    ui: &mut Ui,
    sg: &StaticAttGalleys,
    total_w: f32,
    row_h: f32,
    x_size: f32,
    x_group: f32,
) {
    let (hdr_rect, _) = ui.allocate_exact_size(Vec2::new(total_w, row_h), Sense::hover());
    if ui.is_rect_visible(hdr_rect) {
        let painter = ui.painter();
        let strong_col = ui.visuals().strong_text_color();
        let y_off = (row_h - sg.col_name.size().y) * 0.5;
        painter.galley(
            egui::pos2(hdr_rect.min.x + 4.0, hdr_rect.min.y + y_off),
            Arc::clone(&sg.col_name),
            strong_col,
        );
        painter.galley(
            egui::pos2(hdr_rect.min.x + x_size + 4.0, hdr_rect.min.y + y_off),
            Arc::clone(&sg.col_size),
            strong_col,
        );
        painter.galley(
            egui::pos2(hdr_rect.min.x + x_group + 4.0, hdr_rect.min.y + y_off),
            Arc::clone(&sg.col_group),
            strong_col,
        );
    }
}

type AttachmentListRows<'a> = (&'a [AttachmentEntry], &'a [(Arc<Galley>, Arc<Galley>)]);

fn render_attachment_list_rows(
    ui: &mut Ui,
    sg: &StaticAttGalleys,
    rows: AttachmentListRows<'_>,
    selected: &mut Option<usize>,
    row_h: f32,
    just_opened: bool,
) {
    let (entries, row_galleys) = rows;
    let total_w = ui.available_width().max(320.0);
    let col_name_w = (total_w * 0.56).max(160.0);
    let col_size_w = (total_w * 0.22).max(70.0);
    let x_size = col_name_w;
    let x_group = col_name_w + col_size_w;
    render_attachment_header(ui, sg, total_w, row_h, x_size, x_group);

    let visuals = ui.visuals();
    let sel_bg = visuals.selection.bg_fill;
    let sel_text = visuals.selection.stroke.color;
    let hover_bg = visuals.widgets.hovered.weak_bg_fill;
    let stripe_bg = visuals.faint_bg_color;
    let text_fg = visuals.text_color();

    for (i, (entry, (name_g, size_g))) in entries.iter().zip(row_galleys.iter()).enumerate() {
        let sel = *selected == Some(i);
        let (rect, resp) = ui.allocate_exact_size(Vec2::new(total_w, row_h), Sense::click());
        resp.widget_info(|| {
            egui::WidgetInfo::selected(egui::Role::Button, true, sel, entry.filename.as_str())
        });
        if just_opened && i == 0 {
            resp.request_focus();
        }
        if resp.clicked() {
            *selected = Some(i);
        }
        if ui.is_rect_visible(rect) {
            let painter = ui.painter();
            if sel {
                painter.rect_filled(rect, 2.0, sel_bg);
            } else if resp.hovered() {
                painter.rect_filled(rect, 2.0, hover_bg);
            } else if i % 2 == 1 {
                painter.rect_filled(rect, 0.0, stripe_bg);
            }
            let fg = if sel { sel_text } else { text_fg };
            let y_off = (row_h - name_g.size().y) * 0.5;
            let name_clip = egui::Rect::from_min_max(
                rect.min,
                egui::pos2((rect.min.x + x_size - 4.0).min(rect.max.x), rect.max.y),
            );
            painter.with_clip_rect(name_clip).galley(
                egui::pos2(rect.min.x + 4.0, rect.min.y + y_off),
                Arc::clone(name_g),
                fg,
            );
            painter.galley(
                egui::pos2(rect.min.x + x_size + 4.0, rect.min.y + y_off),
                Arc::clone(size_g),
                fg,
            );
            let group_g = match entry.kind {
                AttachmentKind::Font => &sg.group_font,
                AttachmentKind::Graphic => &sg.group_graphic,
            };
            painter.galley(
                egui::pos2(rect.min.x + x_group + 4.0, rect.min.y + y_off),
                Arc::clone(group_g),
                fg,
            );
        }
    }

    if entries.is_empty() {
        let (rect, resp) = ui.allocate_exact_size(sg.empty_lbl.size(), Sense::hover());
        resp.widget_info(|| {
            egui::WidgetInfo::labeled(egui::Role::Label, true, sg.empty_lbl.text())
        });
        if ui.is_rect_visible(rect) {
            ui.painter().galley(
                rect.min,
                Arc::clone(&sg.empty_lbl),
                ui.visuals().weak_text_color(),
            );
        }
    }
}

/// Renders the Aegisub 3.5.1 Attachment List dialog into `ui`.
#[allow(clippy::too_many_lines)]
pub fn show_attachments_manager(
    ui: &mut Ui,
    state: &mut AttachmentsDialogState,
    script: &ScriptFile,
    catalog: &Catalog,
) -> AttachmentsAction {
    state.sync_locale_status(catalog);
    let popup_was_open = egui::Popup::is_any_open(ui.ctx());
    ATTACHMENTS_UI_CACHE.with(|cell| {
        let mut cache = cell.borrow_mut();
        cache.sync(ui, script, catalog);

        let mut action = AttachmentsAction::None;
        let entry_count = cache.entries.len();
        if let Some(idx) = state.selected
            && idx >= entry_count
        {
            state.selected = if entry_count == 0 {
                None
            } else {
                Some(entry_count - 1)
            };
        }

        let cur_pass = ui.ctx().cumulative_pass_nr();
        let just_opened = cur_pass.saturating_sub(cache.last_pass) > 1;
        cache.last_pass = cur_pass;

        let Some(ref sg) = cache.static_galleys else {
            return AttachmentsAction::None;
        };

        let row_h = (ui.text_style_height(&TextStyle::Body) + 6.0).max(20.0);
        let avail_w = ui.available_width().max(320.0);
        let list_bg_slot = ui.painter().add(Shape::Noop);
        let list_top = ui.cursor().min;

        if cache.entries.len() <= 7 {
            render_attachment_list_rows(
                ui,
                sg,
                (&cache.entries, &cache.row_galleys),
                &mut state.selected,
                row_h,
                just_opened,
            );
            let min_bottom = list_top.y + 200.0;
            if ui.cursor().min.y < min_bottom {
                let _ = ui.allocate_exact_size(
                    Vec2::new(1.0, min_bottom - ui.cursor().min.y),
                    Sense::hover(),
                );
            }
        } else {
            ScrollArea::vertical()
                .id_salt("hlouis_attachments_list")
                .min_scrolled_height(200.0)
                .max_height(240.0)
                .show(ui, |ui| {
                    render_attachment_list_rows(
                        ui,
                        sg,
                        (&cache.entries, &cache.row_galleys),
                        &mut state.selected,
                        row_h,
                        just_opened,
                    );
                });
        }

        let ppp = ui.ctx().pixels_per_point().clamp(0.5, 16.0);
        let list_rect = ui_theme::snap_rect_px(
            egui::Rect::from_min_max(
                list_top,
                egui::pos2(
                    list_top.x + avail_w,
                    ui.cursor().min.y.max(list_top.y + 200.0),
                ),
            ),
            ppp,
        );
        let hud_colors = crate::hud::hud_colors_from_visuals(ui.visuals());
        ui.painter().set(
            list_bg_slot,
            Shape::Rect(RectShape::new(
                list_rect,
                CornerRadius::same(3),
                hud_colors.well_bg,
                ui.visuals().widgets.noninteractive.bg_stroke,
                egui::StrokeKind::Inside,
            )),
        );
        crate::hud::paint_visuals_elevation_edges(ui.painter(), list_rect, &hud_colors, 0, 3.0);

        ui.add_space(6.0);
        ui.separator();
        ui.add_space(6.0);
        let mut invalidate_fp = false;
        let gap = ui.spacing().item_spacing.x;
        let left_w = sg.left_w;
        let right_w = sg.right_w;
        ui.horizontal(|ui| {
            if fast_button(ui, true, &sg.btn_attach_font, false) {
                action =
                    trigger_attach_picker(AttachmentKind::Font, state, catalog, &mut invalidate_fp);
            }

            if fast_button(ui, true, &sg.btn_attach_gfx, false) {
                action = trigger_attach_picker(
                    AttachmentKind::Graphic,
                    state,
                    catalog,
                    &mut invalidate_fp,
                );
            }

            let has_sel = state.selected.is_some_and(|i| i < entry_count);
            if fast_button(ui, has_sel, &sg.btn_extract, false)
                && let Some(i) = state.selected
                && let Some(entry) = cache.entries.get(i)
            {
                action = trigger_extract_picker(entry, state, script, catalog);
            }

            if fast_button(ui, has_sel, &sg.btn_delete, false)
                && let Some(i) = state.selected
                && let Some(entry) = cache.entries.get(i)
            {
                state.set_tracked_status(
                    AttachmentsStatusDetail::Deleted {
                        name: entry.filename.clone(),
                    },
                    catalog,
                );
                let del_kind = entry.kind;
                let del_name = entry.filename.clone();
                let del_occ = entry.occurrence;
                invalidate_fp = true;
                action = AttachmentsAction::Delete {
                    kind: del_kind,
                    filename: del_name,
                    occurrence: del_occ,
                };
            }

            let spacer = (avail_w - left_w - right_w - gap * 2.0).max(0.0);
            if spacer > 0.0 {
                ui.add_space(spacer);
            }

            if ui_theme::fast_dialog_button(ui, true, &sg.btn_help, false).clicked() {
                action = AttachmentsAction::Help;
            }

            if ui_theme::fast_dialog_button(ui, true, &sg.btn_close, false).clicked() {
                action = AttachmentsAction::Close;
            }
        });
        if invalidate_fp {
            cache.fp = None;
        }

        if action == AttachmentsAction::None
            && ui_theme::modal::consume_dialog_key(ui, popup_was_open, egui::Key::Escape)
        {
            action = AttachmentsAction::Close;
        }
        if action == AttachmentsAction::Close {
            state.clear_status();
        }

        if let Some(ref msg) = state.status_message {
            ui.add(egui::Label::new(egui::RichText::new(msg).small()).wrap());
        }

        action
    })
}

fn trigger_attach_picker(
    kind: AttachmentKind,
    state: &mut AttachmentsDialogState,
    catalog: &Catalog,
    invalidate_fp: &mut bool,
) -> AttachmentsAction {
    if state.headless_no_rfd {
        return AttachmentsAction::None;
    }
    // Picking files does not attach them. The host owns the eventual commit or cancellation.
    state.clear_status();
    let Some(hook) = crate::native_file_dialog_hook() else {
        return AttachmentsAction::RequestAttachFiles { kind };
    };
    let (title, filter_label, exts) = match kind {
        AttachmentKind::Font => (
            catalog
                .get("dlg-pick-attach-font")
                .or_else(|| catalog.get("dlg-attach-font"))
                .unwrap_or("Attach Font"),
            catalog
                .get("dlg-fmt-fonts")
                .or_else(|| catalog.get("dlg-filter-fonts"))
                .unwrap_or("Fonts"),
            FONT_EXTENSIONS,
        ),
        AttachmentKind::Graphic => (
            catalog
                .get("dlg-pick-attach-graphics")
                .or_else(|| catalog.get("dlg-pick-attach-graphic"))
                .or_else(|| catalog.get("dlg-attach-graphics"))
                .unwrap_or("Attach Graphics"),
            catalog
                .get("dlg-fmt-graphics")
                .or_else(|| catalog.get("dlg-filter-graphics"))
                .unwrap_or("Graphics"),
            GRAPHIC_EXTENSIONS,
        ),
    };
    let paths = hook.pick_files(title, &[(filter_label, exts)]);
    if paths.is_empty() {
        return AttachmentsAction::None;
    }
    let mut items = Vec::with_capacity(paths.len());
    for path in &paths {
        match read_attachment_file(path) {
            Ok(pair) => items.push(pair),
            Err(detail) => {
                state.set_tracked_status(detail, catalog);
                return AttachmentsAction::None;
            }
        }
    }
    *invalidate_fp = true;
    if items.len() == 1
        && let Some((filename, bytes)) = items.pop()
    {
        AttachmentsAction::AttachFile {
            kind,
            filename,
            bytes,
        }
    } else {
        AttachmentsAction::AttachFiles { kind, items }
    }
}

fn trigger_extract_picker(
    entry: &AttachmentEntry,
    state: &mut AttachmentsDialogState,
    script: &ScriptFile,
    catalog: &Catalog,
) -> AttachmentsAction {
    if state.headless_no_rfd {
        return AttachmentsAction::None;
    }
    let Some(hook) = crate::native_file_dialog_hook() else {
        return AttachmentsAction::RequestExtract {
            kind: entry.kind,
            filename: entry.filename.clone(),
            occurrence: entry.occurrence,
        };
    };
    let title = catalog
        .get("dlg-pick-extract-attachment")
        .unwrap_or("Extract Attachment");
    let suggested = sanitize_attachment_filename(&entry.filename);
    let Some(dest) = hook.save_file(title, Some(&suggested), &[]) else {
        return AttachmentsAction::None;
    };
    match extract_attachment_bytes_occurrence(script, entry.kind, &entry.filename, entry.occurrence)
        .and_then(|bytes| crate::write_bytes_atomic(&dest, &bytes))
    {
        Ok(()) => {
            state.set_tracked_status(
                AttachmentsStatusDetail::Extracted {
                    name: entry.filename.clone(),
                    path: dest.display().to_string(),
                },
                catalog,
            );
        }
        Err(err) => {
            state.set_tracked_status(
                AttachmentsStatusDetail::ExtractFailed { error: err },
                catalog,
            );
        }
    }
    AttachmentsAction::None
}

fn read_attachment_file(path: &Path) -> Result<(String, Vec<u8>), AttachmentsStatusDetail> {
    let filename = path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or(AttachmentsStatusDetail::InvalidFilename)?
        .to_owned();
    let bytes = fs::read(path).map_err(|e| AttachmentsStatusDetail::ReadFailed {
        path: path.display().to_string(),
        error: e.to_string(),
    })?;
    Ok((filename, bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable;
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    #[test]
    fn attachments_cache_handles_direct_and_scroll_thresholds_and_locale_switch() {
        let mut script = ScriptFile::new_default();
        for i in 0..3 {
            attach_bytes(
                &mut script,
                AttachmentKind::Font,
                &format!("Font{i}.ttf"),
                b"ttfdata",
            );
        }
        let script_rc = Rc::new(RefCell::new(script));
        let locale = Rc::new(Cell::new(Locale::En));
        let st_rc = Rc::new(RefCell::new(AttachmentsDialogState {
            headless_no_rfd: true,
            ..AttachmentsDialogState::default()
        }));

        let script_ui = Rc::clone(&script_rc);
        let loc_ui = Rc::clone(&locale);
        let st_ui = Rc::clone(&st_rc);
        let cat_en = Catalog::for_locale(Locale::En);
        let cat_vi = Catalog::for_locale(Locale::Vi);
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
        let mut inited = false;

        let mut harness = Harness::builder()
            .with_size(Vec2::new(620.0, 380.0))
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
                let script = script_ui.borrow();
                let mut state = st_ui.borrow_mut();
                let _ = show_attachments_manager(ui, &mut state, &script, cat);
            });
        harness.run();
        assert!(harness.query_by_label("Font0.ttf").is_some());
        assert!(harness.query_by_label("Attach Font").is_some());

        // Cross > 7 threshold to exercise ScrollArea branch as well
        {
            let mut script = script_rc.borrow_mut();
            for i in 3..9 {
                attach_bytes(
                    &mut script,
                    AttachmentKind::Font,
                    &format!("Font{i}.ttf"),
                    b"ttfdata",
                );
            }
        }
        harness.run();
        assert!(harness.query_by_label("Font8.ttf").is_some());

        // Switching locale invalidates cached button galleys
        locale.set(Locale::Vi);
        harness.run();
        assert!(harness.query_by_label("Attach Font").is_none());
        assert!(harness.query_by_label("Đính kèm phông").is_some());
    }

    fn button_bg_fill_at(out: &egui::FullOutput, center: egui::Pos2) -> Option<egui::Color32> {
        let mut found = None;
        for clipped in &out.shapes {
            if let Shape::Rect(rs) = &clipped.shape
                && rs.rect.contains(center)
                && rs.rect.width() < 240.0
                && rs.rect.height() < 60.0
                && rs.fill != egui::Color32::TRANSPARENT
            {
                found = Some(rs.fill);
            }
        }
        found
    }

    #[test]
    fn attach_font_and_close_use_neutral_fills_even_when_empty() {
        let script = ScriptFile::new_default();
        let state = AttachmentsDialogState {
            headless_no_rfd: true,
            ..AttachmentsDialogState::default()
        };
        let cat = Catalog::for_locale(Locale::En);
        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        let pal = theme::palette(theme::ThemeSpec::Dark);
        let theme_ctrl =
            ui_theme::ThemeController::new(theme::ThemeSpec::Dark, ui_theme::FontConfig::default());
        theme_ctrl.apply_style(&ctx);

        let st_rc = Rc::new(RefCell::new(state));
        let st_ui = Rc::clone(&st_rc);
        let script_rc = Rc::new(script);
        let script_ui = Rc::clone(&script_rc);
        let cat_ui = cat.clone();
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
        let mut inited = false;
        let mut harness = Harness::builder()
            .with_size(Vec2::new(620.0, 380.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                if !inited {
                    ui.ctx().set_fonts(fonts.clone());
                    ui_theme::ThemeController::new(
                        theme::ThemeSpec::Dark,
                        ui_theme::FontConfig::default(),
                    )
                    .apply_style(ui.ctx());
                    inited = true;
                }
                let mut st = st_ui.borrow_mut();
                let _ = show_attachments_manager(ui, &mut st, &script_ui, &cat_ui);
            });
        harness.run();
        let font_center = harness.get_by_label("Attach Font").rect().center();
        let pic_center = harness.get_by_label("Attach Graphics").rect().center();
        let help_center = harness.get_by_label("Help").rect().center();
        let close_center = harness.get_by_label("Close").rect().center();

        // Render one fresh frame on empty script and check that Attach Font and Close
        // share the same neutral fill as Attach Graphics / Help rather than primary accent.
        let mut fresh_state = AttachmentsDialogState {
            headless_no_rfd: true,
            ..AttachmentsDialogState::default()
        };
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    Vec2::new(620.0, 380.0),
                )),
                ..Default::default()
            },
            |ui| {
                let _ = show_attachments_manager(ui, &mut fresh_state, &script_rc, &cat);
            },
        );
        out.textures_delta.clear();
        let accent = ui_theme::rgba(pal.selection_bg);
        let font_fill = button_bg_fill_at(&out, font_center).expect("Attach Font bg fill");
        let pic_fill = button_bg_fill_at(&out, pic_center).expect("Attach Picture bg fill");
        let help_fill = button_bg_fill_at(&out, help_center).expect("Help bg fill");
        let close_fill = button_bg_fill_at(&out, close_center).expect("Close bg fill");
        assert_ne!(font_fill, accent, "Attach Font must not use primary accent");
        assert_ne!(close_fill, accent, "Close must not use primary accent");
        assert_eq!(font_fill, pic_fill);
        assert_eq!(close_fill, help_fill);
    }

    #[test]
    fn w14_6b_ui_49_build_attach_many_command_preserves_three_fonts_in_one_undo() {
        let mut script = ScriptFile::new_default();
        let seed_cmd = build_attach_command(&script, AttachmentKind::Font, "existing.ttf", b"seed");
        seed_cmd.apply(&mut script).expect("apply seed");

        let items = vec![
            ("font_a.ttf".to_owned(), b"alpha font bytes".to_vec()),
            ("font_b.otf".to_owned(), b"beta font bytes".to_vec()),
            ("font_c.ttc".to_owned(), b"gamma font bytes".to_vec()),
        ];
        let cmd = build_attach_many_command(&script, AttachmentKind::Font, &items);
        cmd.apply(&mut script).expect("apply 3 fonts");

        let fonts: Vec<String> = list_attachments(&script)
            .into_iter()
            .filter(|e| e.kind == AttachmentKind::Font)
            .map(|e| e.filename)
            .collect();
        assert_eq!(
            fonts,
            vec![
                "existing.ttf".to_owned(),
                "font_a.ttf".to_owned(),
                "font_b.otf".to_owned(),
                "font_c.ttc".to_owned(),
            ],
            "all 3 attached fonts must coexist with pre-existing font in one command"
        );

        cmd.revert(&mut script).expect("revert 3 fonts");
        let reverted: Vec<String> = list_attachments(&script)
            .into_iter()
            .filter(|e| e.kind == AttachmentKind::Font)
            .map(|e| e.filename)
            .collect();
        assert_eq!(
            reverted,
            vec!["existing.ttf".to_owned()],
            "1 undo step must revert all 3 attached fonts while keeping pre-existing attachment"
        );
    }

    #[test]
    fn attachments_guard_dos_device_names_skip_comments_empty_headers_and_preserve_comments() {
        for bad in ["CON.ttf", "nul", "LPT1.png", "prn", "COM9.otf", "AUX.ico"] {
            let safe = sanitize_attachment_filename(bad);
            assert!(
                !is_windows_reserved_dos_device(&safe),
                "DOS device stem {bad:?} was not neutralized: got {safe:?}"
            );
            assert!(
                safe.starts_with('_'),
                "expected safe prefix for {bad:?}, got {safe:?}"
            );
        }
        assert_eq!(
            sanitize_attachment_filename("normal_CON.ttf"),
            "normal_CON.ttf"
        );

        let mut script = ScriptFile::new_default();
        let encoded_a = ass_uuencode(b"alpha");
        let encoded_b = ass_uuencode(b"beta");
        let mut lines = vec![
            "; header comment preserved".to_owned(),
            "fontname:   ".to_owned(),
            "fontname: Dup.ttf".to_owned(),
            "; inline payload comment ignored".to_owned(),
        ];
        lines.extend(encoded_a);
        lines.push("fontname: Dup.ttf".to_owned());
        lines.extend(encoded_b);
        script.sections.push(Section::Fonts(RawSection {
            header: "[Fonts]".to_owned(),
            lines,
        }));

        let list = list_attachments(&script);
        assert_eq!(list.len(), 2);
        assert_eq!(
            extract_attachment_bytes(&script, AttachmentKind::Font, "Dup.ttf")
                .expect("comment line ignored during uudecode"),
            b"alpha"
        );

        assert!(delete_attachment_occurrence(
            &mut script,
            AttachmentKind::Font,
            "Dup.ttf",
            1
        ));
        let fonts_sec = script
            .sections
            .iter()
            .find_map(|s| match s {
                Section::Fonts(r) => Some(r),
                _ => None,
            })
            .expect("fonts section kept");
        assert_eq!(
            fonts_sec.lines.first().map(String::as_str),
            Some("; header comment preserved")
        );
        assert_eq!(
            extract_attachment_bytes(&script, AttachmentKind::Font, "Dup.ttf")
                .expect("remaining attachment still valid"),
            b"alpha"
        );
    }

    #[test]
    fn attachments_semicolon_payload_roundtrips_fonts_and_graphics_after_save_reopen() {
        let mut script = ScriptFile::new_default();
        let cases = [
            (AttachmentKind::Font, "fixture.ttf", 121),
            (AttachmentKind::Graphic, "fixture.png", 122),
        ];
        for (kind, name, len) in cases {
            // Two full 60-byte chunks and a 1- or 2-byte tail. Encoding
            // (0x68 >> 2) + 33 yields a leading semicolon.
            let bytes = vec![0x68; len];
            attach_bytes(&mut script, kind, name, &bytes);
            let raw = script
                .sections
                .iter_mut()
                .find_map(|sec| match (kind, sec) {
                    (AttachmentKind::Font, Section::Fonts(raw))
                    | (AttachmentKind::Graphic, Section::Graphics(raw)) => Some(raw),
                    _ => None,
                })
                .expect("attachment section");
            assert_eq!(
                raw.lines[1..].iter().map(String::len).collect::<Vec<_>>(),
                [80, 80, len - 119]
            );
            assert!(raw.lines[1..].iter().all(|line| line.starts_with(';')));
            raw.lines[1] = format!("  {}\t", raw.lines[1]);
            raw.lines.insert(0, "; comment before header".to_owned());
            raw.lines.insert(3, "  ; COMMENT INSIDE PAYLOAD".to_owned());
            raw.lines
                .push(";lowercase comment after payload".to_owned());
        }

        let dir = tempfile::tempdir().expect("temp directory");
        let path = dir.path().join("attachment-payload.ass");
        fs::write(&path, ass_core::serialize_ass(&script)).expect("save synthetic ASS");
        let persisted = fs::read_to_string(&path).expect("read synthetic ASS");
        let reopened = ass_core::parse_ass(&persisted).value;
        let list = list_attachments(&reopened);
        assert_eq!(list.len(), cases.len());
        for ((kind, name, len), entry) in cases.into_iter().zip(list) {
            assert_eq!(entry.kind, kind);
            assert_eq!(entry.filename, name);
            assert_eq!(entry.occurrence, 0);
            assert_eq!(entry.encoded_bytes, (len * 4).div_ceil(3));
            assert_eq!(entry.decoded_bytes, len);
            assert_eq!(
                extract_attachment_bytes(&reopened, kind, name).expect("extract after reopening"),
                vec![0x68; len]
            );
        }
    }

    #[test]
    fn attachments_delete_occurrence_keeps_surviving_semicolon_payload_and_comments() {
        let keep = vec![0x68; 61];
        let remove = b"second duplicate";
        let mut lines = vec![
            "  ; leading comment".to_owned(),
            "  FontName: Dup.ttf  ".to_owned(),
        ];
        let mut keep_encoded = ass_uuencode(&keep);
        keep_encoded[0] = format!("\t{} ", keep_encoded[0]);
        let inline = "; INLINE COMMENT KEPT".to_owned();
        lines.extend(keep_encoded);
        lines.insert(3, inline.clone());
        let original = lines.clone();
        lines.push("fontname: Dup.ttf".to_owned());
        lines.extend(ass_uuencode(remove));
        let trailing = "; trailing note on duplicate".to_owned();
        lines.push(trailing.clone());

        let mut script = ScriptFile::new_default();
        script.sections.push(Section::Fonts(RawSection {
            header: "[Fonts]".to_owned(),
            lines,
        }));
        let list = list_attachments(&script);
        assert_eq!(
            list.iter().map(|e| e.occurrence).collect::<Vec<_>>(),
            [0, 1]
        );
        assert_eq!(
            extract_attachment_bytes_occurrence(&script, AttachmentKind::Font, "Dup.ttf", 1)
                .expect("extract second occurrence"),
            remove
        );
        assert!(delete_attachment_occurrence(
            &mut script,
            AttachmentKind::Font,
            "Dup.ttf",
            1
        ));

        // Neither the surviving attachment bytes nor unrelated raw comments/formatting change.
        assert_eq!(
            extract_attachment_bytes(&script, AttachmentKind::Font, "Dup.ttf")
                .expect("extract surviving occurrence"),
            keep
        );
        let rest = list_attachments(&script);
        assert_eq!(rest.len(), 1);
        assert_eq!(rest[0].occurrence, 0);
        assert_eq!(rest[0].decoded_bytes, keep.len());
        let raw = script
            .sections
            .iter()
            .find_map(|sec| match sec {
                Section::Fonts(raw) => Some(raw),
                _ => None,
            })
            .expect("fonts section");
        let mut expected = original;
        expected.push(trailing);
        assert_eq!(raw.lines, expected);
    }

    struct TestDialogHook {
        pick: Vec<std::path::PathBuf>,
        save: Option<std::path::PathBuf>,
    }

    impl crate::NativeFileDialogHook for TestDialogHook {
        fn pick_files(&self, _: &str, _: &[(&str, &[&str])]) -> Vec<std::path::PathBuf> {
            self.pick.clone()
        }
        fn save_file(
            &self,
            _: &str,
            _: Option<&str>,
            _: &[(&str, &[&str])],
        ) -> Option<std::path::PathBuf> {
            self.save.clone()
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn opus_56_duplicate_filename_ui_targets_selected_occurrence_for_delete_and_extract() {
        let mut script = ScriptFile::new_default();
        let mut lines = vec!["fontname: Dup.ttf".to_owned()];
        lines.extend(ass_uuencode(b"first-dup-bytes"));
        lines.push("fontname: Dup.ttf".to_owned());
        lines.extend(ass_uuencode(b"second-dup-bytes"));
        script.sections.push(Section::Fonts(RawSection {
            header: "[Fonts]".to_owned(),
            lines,
        }));

        let list = list_attachments(&script);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].occurrence, 0);
        assert_eq!(list[1].occurrence, 1);
        assert_eq!(
            extract_attachment_bytes_occurrence(&script, AttachmentKind::Font, "Dup.ttf", 0)
                .expect("occ 0"),
            b"first-dup-bytes"
        );
        assert_eq!(
            extract_attachment_bytes_occurrence(&script, AttachmentKind::Font, "Dup.ttf", 1)
                .expect("occ 1"),
            b"second-dup-bytes"
        );

        let dir = tempfile::tempdir().expect("tempdir");
        let extract_dest = dir.path().join("Dup_occ1.ttf");

        let hook: Arc<dyn crate::NativeFileDialogHook> = Arc::new(TestDialogHook {
            pick: Vec::new(),
            save: Some(extract_dest.clone()),
        });
        let cat = Catalog::for_locale(Locale::En);
        let script_rc = Rc::new(RefCell::new(script));
        let st_rc = Rc::new(RefCell::new((
            AttachmentsDialogState::default(),
            Vec::<AttachmentsAction>::new(),
        )));

        let script_ui = Rc::clone(&script_rc);
        let state_ui = Rc::clone(&st_rc);
        let cat_ui = cat.clone();
        let hook_ui = Arc::clone(&hook);
        let mut h = Harness::builder()
            .with_size(Vec2::new(620.0, 380.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let s_ref = script_ui.borrow();
                let mut g = state_ui.borrow_mut();
                let (ref mut st, ref mut acts) = *g;
                let act = crate::with_thread_native_file_dialog_hook(Arc::clone(&hook_ui), || {
                    show_attachments_manager(ui, st, &s_ref, &cat_ui)
                });
                if act != AttachmentsAction::None {
                    acts.push(act);
                }
            });
        h.run();

        // Click the 2nd row ("Dup.ttf", occurrence 1), extract it, then delete it.
        let mut dup_rows: Vec<_> = h.get_all_by_label("Dup.ttf").collect();
        assert_eq!(dup_rows.len(), 2);
        dup_rows.pop().expect("second row").click();
        h.run();
        assert_eq!(st_rc.borrow().0.selected, Some(1));

        h.get_by_label("Extract").click();
        h.run();
        assert_eq!(
            fs::read(&extract_dest).expect("extracted occurrence 1"),
            b"second-dup-bytes"
        );

        h.get_by_label("Delete").click();
        h.run();
        assert_eq!(
            st_rc.borrow().1.last(),
            Some(&AttachmentsAction::Delete {
                kind: AttachmentKind::Font,
                filename: "Dup.ttf".to_owned(),
                occurrence: 1,
            })
        );

        let cmd = build_delete_attachment_occurrence_command(
            &script_rc.borrow(),
            AttachmentKind::Font,
            "Dup.ttf",
            1,
        )
        .expect("delete occ 1 command");
        cmd.apply(&mut script_rc.borrow_mut()).expect("apply");
        assert_eq!(list_attachments(&script_rc.borrow()).len(), 1);
        assert_eq!(
            extract_attachment_bytes(&script_rc.borrow(), AttachmentKind::Font, "Dup.ttf")
                .expect("occ 0 must remain untouched"),
            b"first-dup-bytes"
        );
    }

    #[test]
    fn f12_picker_must_not_announce_success_before_review_or_commit() {
        let dir = tempfile::tempdir().expect("tempdir");
        let f1 = dir.path().join("first.png");
        let f2 = dir.path().join("second.png");
        fs::write(&f1, b"original").expect("write first fixture");
        fs::write(&f2, b"new").expect("write second fixture");
        let catalog = Catalog::for_locale(Locale::En);
        for files in [vec![], vec![f1.clone()], vec![f1, f2]] {
            let expected = files.len();
            let hook: Arc<dyn crate::NativeFileDialogHook> = Arc::new(TestDialogHook {
                pick: files,
                save: None,
            });
            let mut changed = false;
            let mut state = AttachmentsDialogState {
                status_message: Some("Attached graphic 'earlier.png'.".to_owned()),
                ..AttachmentsDialogState::default()
            };
            let action = crate::with_thread_native_file_dialog_hook(hook, || {
                trigger_attach_picker(AttachmentKind::Graphic, &mut state, &catalog, &mut changed)
            });
            assert_eq!(changed, expected != 0);
            match action {
                AttachmentsAction::None => assert_eq!(expected, 0),
                AttachmentsAction::AttachFile { .. } => assert_eq!(expected, 1),
                AttachmentsAction::AttachFiles { items, .. } => assert_eq!(items.len(), expected),
                other => panic!("unexpected picker action: {other:?}"),
            }
            assert!(
                state.status_message.is_none(),
                "{expected} selections still display an old or premature success: {:?}",
                state.status_message
            );
        }
    }

    #[test]
    fn opus_20_multi_select_attach_hook_and_request_fallbacks_work() {
        let dir = tempfile::tempdir().expect("tempdir");
        let f1 = dir.path().join("MultiA.ttf");
        let f2 = dir.path().join("MultiB.otf");
        fs::write(&f1, b"font-one").expect("write f1");
        fs::write(&f2, b"font-two").expect("write f2");

        let script = ScriptFile::new_default();
        let cat = Catalog::for_locale(Locale::En);
        let hook: Option<Arc<dyn crate::NativeFileDialogHook>> = Some(Arc::new(TestDialogHook {
            pick: vec![f1, f2],
            save: None,
        }));
        let st_rc = Rc::new(RefCell::new((
            AttachmentsDialogState::default(),
            Vec::<AttachmentsAction>::new(),
            hook,
        )));

        let st_ui = Rc::clone(&st_rc);
        let cat_ui = cat.clone();
        let mut h = Harness::builder()
            .with_size(Vec2::new(620.0, 380.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let mut g = st_ui.borrow_mut();
                let hook_opt = g.2.clone();
                let (ref mut st, ref mut acts, _) = *g;
                let act = if let Some(hk) = hook_opt {
                    crate::with_thread_native_file_dialog_hook(hk, || {
                        show_attachments_manager(ui, st, &script, &cat_ui)
                    })
                } else {
                    show_attachments_manager(ui, st, &script, &cat_ui)
                };
                if act != AttachmentsAction::None {
                    acts.push(act);
                }
            });
        h.run();

        h.get_by_label("Attach Font").click();
        h.run();
        assert_eq!(
            st_rc.borrow().1.last(),
            Some(&AttachmentsAction::AttachFiles {
                kind: AttachmentKind::Font,
                items: vec![
                    ("MultiA.ttf".to_owned(), b"font-one".to_vec()),
                    ("MultiB.otf".to_owned(), b"font-two".to_vec()),
                ],
            })
        );

        // Without hook registered (and headless_no_rfd == false), requests host owner picker.
        st_rc.borrow_mut().2 = None;
        h.get_by_label("Attach Graphics").click();
        h.run();
        assert_eq!(
            st_rc.borrow().1.last(),
            Some(&AttachmentsAction::RequestAttachFiles {
                kind: AttachmentKind::Graphic,
            })
        );
    }

    #[test]
    fn file_new08_attachments_status_retranslates_on_locale_switch_and_clears_on_close() {
        let mut script = ScriptFile::new_default();
        attach_bytes(&mut script, AttachmentKind::Graphic, "sample.png", b"PNG");

        let cat_en = Catalog::for_locale(Locale::En);
        let cat_vi = Catalog::for_locale(Locale::Vi);
        let shared = Rc::new(RefCell::new((
            AttachmentsDialogState::default(),
            cat_en.clone(),
            AttachmentsAction::None,
        )));
        let ui_shared = Rc::clone(&shared);
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
        let mut fonts_set = false;
        let mut h = Harness::builder()
            .with_size(Vec2::new(620.0, 380.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                if !fonts_set {
                    ui.ctx().set_fonts(fonts.clone());
                    fonts_set = true;
                }
                let mut g = ui_shared.borrow_mut();
                let cat = g.1.clone();
                let act = show_attachments_manager(ui, &mut g.0, &script, &cat);
                if act != AttachmentsAction::None {
                    g.2 = act;
                }
            });
        h.run();

        h.get_by_label("sample.png").click();
        h.run();
        h.get_by_label("Delete").click();
        h.run();

        let en_msg = shared
            .borrow()
            .0
            .status_message
            .clone()
            .expect("delete status in EN");
        assert!(en_msg.contains("sample.png"), "{en_msg}");

        // Switch UI catalog EN -> VI while dialog remains open: status must re-translate cleanly.
        shared.borrow_mut().1 = cat_vi.clone();
        h.run();
        let vi_msg = shared
            .borrow()
            .0
            .status_message
            .clone()
            .expect("delete status in VI");
        assert_ne!(
            vi_msg, en_msg,
            "AttachmentsDialogState.status_message stayed frozen in old locale: {vi_msg}"
        );
        let mut expected_vi = String::new();
        assert!(cat_vi.format_into(
            "status-deleted-attachment",
            &[("name", "sample.png")],
            &mut expected_vi,
        ));
        assert_eq!(vi_msg, expected_vi);

        // Closing Attachments clears stale feedback for subsequent open.
        let close_lbl = cat_vi.get("btn-close").unwrap_or("Close").to_owned();
        h.get_by_label(&close_lbl).click();
        h.run();
        assert_eq!(shared.borrow().2, AttachmentsAction::Close);
        assert!(
            shared.borrow().0.status_message.is_none(),
            "closing Attachments left stale status: {:?}",
            shared.borrow().0.status_message
        );
    }
}
