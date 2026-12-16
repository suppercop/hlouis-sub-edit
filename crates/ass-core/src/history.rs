//! Command-based undo/redo history over [`ScriptFile`] with text-edit coalescing
//! and a bounded memory budget.

use crate::AssError;
use crate::model::{
    AssEvent, AssStyle, EventEntry, KeyValueEntry, LineEnding, RawSection, ScriptFile, Section,
    StyleEntry,
};
use crate::time::AssTime;
use std::collections::VecDeque;

/// Default memory cap for undo + redo stacks (256 MiB).
pub const DEFAULT_MAX_HISTORY_BYTES: usize = 256 * 1024 * 1024;

/// Minimum number of most-recent undo steps guaranteed never to be evicted by the byte budget.
pub const DEFAULT_MIN_HISTORY_STEPS: usize = 10;

/// Compact timestamp change record for bulk timing operations (`Shift Times`, `TPP`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EventTimeChange {
    pub index: usize,
    pub before_start: AssTime,
    pub before_end: AssTime,
    pub after_start: AssTime,
    pub after_end: AssTime,
}

/// A single indexed attachment block edit. Existing unrelated sections and event data stay in place.
#[derive(Debug, Clone, PartialEq)]
pub struct AttachmentSectionChange {
    pub index: usize,
    /// Absent only when appending a new attachment section.
    pub before: Option<Section>,
    pub after: Section,
}

/// Atomic, reversible edit operation on a [`ScriptFile`].
#[derive(Debug, Clone, PartialEq)]
pub enum EditCommand {
    /// Insert an event at logical event index `index`.
    InsertEvent { index: usize, event: AssEvent },
    /// Insert multiple events at sorted strictly-ascending resulting logical indices `(index, event)`.
    InsertEvents(Vec<(usize, AssEvent)>),
    /// Delete an event at logical event index `index`.
    DeleteEvent { index: usize, event: AssEvent },
    /// Delete multiple events at sorted strictly-ascending logical indices `(index, event)`.
    DeleteEvents(Vec<(usize, AssEvent)>),
    /// Reorder events according to permutation `order` (`after[dst] = before[order[dst]]`).
    PermuteEvents(Vec<usize>),
    /// Zero-allocation single-event start/end timestamp change.
    ModifyEventTime(EventTimeChange),
    /// Bulk start/end timestamp changes without cloning event strings or heap-boxing events.
    ModifyEventTimes(Vec<EventTimeChange>),
    /// Replace an entire event at logical event index `index`.
    ModifyEvent {
        index: usize,
        before: Box<AssEvent>,
        after: Box<AssEvent>,
    },
    /// Lightweight text-only modification on event `index` (eligible for coalescing).
    ModifyEventText {
        index: usize,
        before: String,
        after: String,
    },
    /// Insert a style at logical style index `index`.
    InsertStyle { index: usize, style: Box<AssStyle> },
    /// Delete a style at logical style index `index`.
    DeleteStyle { index: usize, style: Box<AssStyle> },
    /// Replace a style at logical style index `index`.
    ModifyStyle {
        index: usize,
        before: Box<AssStyle>,
        after: Box<AssStyle>,
    },
    /// Set, update, or remove a `[Script Info]` key.
    SetScriptInfo {
        key: String,
        before: Option<String>,
        after: Option<String>,
    },
    /// Atomically replace the `[Fonts]` and `[Graphics]` attachment sections.
    ReplaceAttachments {
        before_fonts: Option<RawSection>,
        after_fonts: Option<RawSection>,
        before_graphics: Option<RawSection>,
        after_graphics: Option<RawSection>,
    },
    /// Replace or append indexed attachment blocks in one reversible operation.
    EditAttachmentSections(Vec<AttachmentSectionChange>),
    /// Atomically synchronize `_aegi_folddata` folds in `[Aegisub Extradata]` and event `{=<id>}` prefixes.
    SyncFolds(Box<crate::extradata::FoldEdit>),
    /// Group multiple commands into a single undo/redo step.
    Batch(Vec<EditCommand>),
}

#[cold]
#[inline(never)]
fn set_text_preserving_extradata_slow(ev: &mut AssEvent, prefix_len: usize, text: &str) {
    let text_prefix_len = if text.as_bytes().starts_with(b"{=") {
        crate::extradata::event_extradata_prefix_len(text)
    } else {
        0
    };
    let cur = ev.text();
    let cur_prefix = &cur[..prefix_len];
    if cur_prefix.as_bytes() == &text.as_bytes()[..text_prefix_len] {
        ev.set_text_str(text);
        return;
    }
    let body = &text[text_prefix_len..];
    let mut combined = String::with_capacity(prefix_len + body.len());
    combined.push_str(cur_prefix);
    combined.push_str(body);
    ev.set_text(combined);
}

#[cold]
#[inline(never)]
fn set_text_preserving_extradata_slow_check(ev: &mut AssEvent, text: &str) {
    let cur = ev.text();
    let prefix_len = crate::extradata::event_extradata_prefix_len(cur);
    if prefix_len > 0 {
        set_text_preserving_extradata_slow(ev, prefix_len, text);
    } else {
        ev.set_text_str(text);
    }
}

/// Sets `ev`'s text while preserving any live leading `{=<id>}` extradata prefix on `ev`.
#[inline(always)]
#[allow(clippy::inline_always)]
pub fn set_event_text_preserving_extradata(ev: &mut AssEvent, text: &str) {
    if (ev.clean_flags & crate::model::HAS_EXTRADATA_PREFIX) != 0 {
        set_text_preserving_extradata_slow_check(ev, text);
        return;
    }
    ev.set_text_str(text);
}

fn apply_modify_event(
    script: &mut ScriptFile,
    index: usize,
    target: &AssEvent,
) -> Result<(), AssError> {
    let ev = script
        .events_section_mut()
        .and_then(|sec| sec.get_event_mut(index))
        .ok_or(AssError::EventIndexOutOfRange(index))?;
    if (ev.clean_flags & crate::model::HAS_EXTRADATA_PREFIX) != 0 {
        let cur_text = ev.text();
        let prefix_len = crate::extradata::event_extradata_prefix_len(cur_text);
        if prefix_len > 0 {
            let target_text = target.text();
            let target_prefix_len = if target_text.as_bytes().starts_with(b"{=") {
                crate::extradata::event_extradata_prefix_len(target_text)
            } else {
                0
            };
            if cur_text.as_bytes()[..prefix_len] != target_text.as_bytes()[..target_prefix_len] {
                let body = &target_text[target_prefix_len..];
                let mut combined = String::with_capacity(prefix_len + body.len());
                combined.push_str(&cur_text[..prefix_len]);
                combined.push_str(body);
                ev.clone_from(target);
                ev.set_text(combined);
                return Ok(());
            }
        }
    }
    ev.clone_from(target);
    Ok(())
}

#[inline(always)]
#[allow(clippy::inline_always)]
fn apply_modify_event_text(
    script: &mut ScriptFile,
    index: usize,
    text: &str,
) -> Result<(), AssError> {
    let ev = script
        .events_section_mut()
        .and_then(|sec| sec.get_event_mut(index))
        .ok_or(AssError::EventIndexOutOfRange(index))?;
    set_event_text_preserving_extradata(ev, text);
    Ok(())
}

#[cold]
#[inline(never)]
fn set_event_text_with_known_extradata_slow(
    ev: &mut AssEvent,
    text: &str,
    target_has_extradata: u8,
) {
    if (ev.clean_flags & crate::model::HAS_EXTRADATA_PREFIX) != 0 {
        set_text_preserving_extradata_slow_check(ev, text);
    } else if target_has_extradata != 0 {
        ev.set_text_str_with_prefix_flag(text, crate::model::HAS_EXTRADATA_PREFIX);
    }
}

#[inline(always)]
#[allow(clippy::inline_always)]
fn apply_modify_event_text_fast(
    script: &mut ScriptFile,
    index: usize,
    text: &str,
    target_has_extradata: u8,
) -> Result<(), AssError> {
    let ev = script
        .events_section_mut()
        .and_then(|sec| sec.get_event_mut(index))
        .ok_or(AssError::EventIndexOutOfRange(index))?;
    if ((ev.clean_flags & crate::model::HAS_EXTRADATA_PREFIX) | target_has_extradata) != 0 {
        set_event_text_with_known_extradata_slow(ev, text, target_has_extradata);
    } else {
        ev.set_text_str_no_extradata(text);
    }
    Ok(())
}

#[inline]
fn apply_single_time_change(
    script: &mut ScriptFile,
    ch: EventTimeChange,
    forward: bool,
) -> Result<(), AssError> {
    let ev = script
        .events_section_mut()
        .and_then(|sec| sec.get_event_mut(ch.index))
        .ok_or(AssError::EventIndexOutOfRange(ch.index))?;
    let (s, e) = if forward {
        (ch.after_start, ch.after_end)
    } else {
        (ch.before_start, ch.before_end)
    };
    ev.start = s;
    ev.end = e;
    if ev.raw_line.is_some() {
        ev.raw_line = None;
    }
    Ok(())
}

impl EditCommand {
    /// Applies this command forward onto `script`.
    ///
    /// # Errors
    /// Returns [`AssError::EventIndexOutOfRange`], [`AssError::StyleIndexOutOfRange`], or
    /// [`AssError::InvalidPermutation`] if the command targets an out-of-range index or invalid permutation.
    #[allow(clippy::too_many_lines)]
    pub fn apply(&self, script: &mut ScriptFile) -> Result<(), AssError> {
        match self {
            Self::InsertEvent { index, event } => {
                let cur_count = script
                    .events_section()
                    .map_or(0, crate::model::EventsSection::event_count);
                if *index > cur_count {
                    return Err(AssError::EventIndexOutOfRange(*index));
                }
                let sec = script.ensure_events_section_mut();
                sec.insert_event(*index, event.clone());
                script.line_endings = None;
                Ok(())
            }
            Self::InsertEvents(items) => {
                if items.is_empty() {
                    return Ok(());
                }
                script
                    .ensure_events_section_mut()
                    .insert_events_sorted(items)?;
                script.line_endings = None;
                Ok(())
            }
            Self::DeleteEvent { index, .. } => {
                let removed = script
                    .events_section_mut()
                    .and_then(|sec| sec.remove_event(*index));
                if removed.is_none() {
                    return Err(AssError::EventIndexOutOfRange(*index));
                }
                script.line_endings = None;
                Ok(())
            }
            Self::DeleteEvents(items) => {
                if items.is_empty() {
                    return Ok(());
                }
                let indices: Vec<usize> = items.iter().map(|(i, _)| *i).collect();
                let sec = script
                    .events_section_mut()
                    .ok_or(AssError::EventIndexOutOfRange(indices[0]))?;
                sec.remove_events_by_sorted_indices(&indices)?;
                script.line_endings = None;
                Ok(())
            }
            Self::PermuteEvents(order) => {
                if order.is_empty() {
                    return Ok(());
                }
                let sec = script
                    .events_section_mut()
                    .ok_or(AssError::InvalidPermutation(order.len()))?;
                sec.permute_events(order)?;
                script.line_endings = None;
                Ok(())
            }
            Self::ModifyEventTime(ch) => apply_single_time_change(script, *ch, true),
            Self::ModifyEventTimes(changes) => {
                if changes.is_empty() {
                    return Ok(());
                }
                if changes.len() == 1 {
                    return apply_single_time_change(script, changes[0], true);
                }
                let sec = script
                    .events_section_mut()
                    .ok_or(AssError::EventIndexOutOfRange(changes[0].index))?;
                apply_time_changes(sec, changes, true)
            }
            Self::ModifyEvent { index, after, .. } => apply_modify_event(script, *index, after),
            Self::ModifyEventText { index, after, .. } => {
                apply_modify_event_text(script, *index, after)
            }
            Self::InsertStyle { index, style } => {
                let cur_count = script
                    .styles_section()
                    .map_or(0, crate::model::StylesSection::style_count);
                if *index > cur_count {
                    return Err(AssError::StyleIndexOutOfRange(*index));
                }
                let sec = script.ensure_styles_section_mut();
                sec.insert_style(*index, (**style).clone());
                script.line_endings = None;
                Ok(())
            }
            Self::DeleteStyle { index, .. } => {
                let removed = script
                    .styles_section_mut()
                    .and_then(|sec| sec.remove_style(*index));
                if removed.is_none() {
                    return Err(AssError::StyleIndexOutOfRange(*index));
                }
                script.line_endings = None;
                Ok(())
            }
            Self::ModifyStyle { index, after, .. } => {
                let st = script
                    .styles_section_mut()
                    .and_then(|sec| sec.get_style_mut(*index))
                    .ok_or(AssError::StyleIndexOutOfRange(*index))?;
                st.clone_from(after);
                Ok(())
            }
            Self::SetScriptInfo { key, after, .. } => {
                apply_script_info_value(script, key, after.as_deref());
                script.line_endings = None;
                Ok(())
            }
            Self::ReplaceAttachments {
                after_fonts,
                after_graphics,
                ..
            } => {
                apply_attachment_sections(script, after_fonts.as_ref(), after_graphics.as_ref());
                script.line_endings = None;
                Ok(())
            }
            Self::EditAttachmentSections(changes) => {
                replay_attachment_sections(script, changes, false)
            }
            Self::SyncFolds(change) => change.replay(script, false),
            Self::Batch(cmds) => {
                let start = if matches!(cmds.first(), Some(Self::ModifyEventText { .. })) {
                    let done = apply_modify_text_batch(script, cmds, true)?;
                    if done == cmds.len() {
                        return Ok(());
                    }
                    done
                } else {
                    0
                };
                apply_batch_range(script, cmds, start)
            }
        }
    }

    /// Reverses this command onto `script`.
    ///
    /// # Errors
    /// Returns [`AssError::EventIndexOutOfRange`], [`AssError::StyleIndexOutOfRange`], or
    /// [`AssError::InvalidPermutation`] if reversing the command encounters an out-of-range index or invalid permutation.
    #[allow(clippy::too_many_lines)]
    pub fn revert(&self, script: &mut ScriptFile) -> Result<(), AssError> {
        match self {
            Self::InsertEvent { index, .. } => {
                let removed = script
                    .events_section_mut()
                    .and_then(|sec| sec.remove_event(*index));
                if removed.is_none() {
                    return Err(AssError::EventIndexOutOfRange(*index));
                }
                script.line_endings = None;
                Ok(())
            }
            Self::InsertEvents(items) => {
                if items.is_empty() {
                    return Ok(());
                }
                let indices: Vec<usize> = items.iter().map(|(i, _)| *i).collect();
                let sec = script
                    .events_section_mut()
                    .ok_or(AssError::EventIndexOutOfRange(indices[0]))?;
                sec.remove_events_by_sorted_indices(&indices)?;
                script.line_endings = None;
                Ok(())
            }
            Self::DeleteEvent { index, event } => {
                let sec = script.ensure_events_section_mut();
                if *index > sec.event_count() {
                    return Err(AssError::EventIndexOutOfRange(*index));
                }
                sec.insert_event(*index, event.clone());
                script.line_endings = None;
                Ok(())
            }
            Self::DeleteEvents(items) => {
                if items.is_empty() {
                    return Ok(());
                }
                script
                    .ensure_events_section_mut()
                    .insert_events_sorted(items)?;
                script.line_endings = None;
                Ok(())
            }
            Self::PermuteEvents(order) => {
                if order.is_empty() {
                    return Ok(());
                }
                let inv = invert_permutation(order)?;
                let sec = script
                    .events_section_mut()
                    .ok_or(AssError::InvalidPermutation(order.len()))?;
                sec.permute_events(&inv)?;
                script.line_endings = None;
                Ok(())
            }
            Self::ModifyEventTime(ch) => apply_single_time_change(script, *ch, false),
            Self::ModifyEventTimes(changes) => {
                if changes.is_empty() {
                    return Ok(());
                }
                if changes.len() == 1 {
                    return apply_single_time_change(script, changes[0], false);
                }
                let sec = script
                    .events_section_mut()
                    .ok_or(AssError::EventIndexOutOfRange(changes[0].index))?;
                apply_time_changes(sec, changes, false)
            }
            Self::ModifyEvent { index, before, .. } => apply_modify_event(script, *index, before),
            Self::ModifyEventText { index, before, .. } => {
                apply_modify_event_text(script, *index, before)
            }
            Self::InsertStyle { index, .. } => {
                let removed = script
                    .styles_section_mut()
                    .and_then(|sec| sec.remove_style(*index));
                if removed.is_none() {
                    return Err(AssError::StyleIndexOutOfRange(*index));
                }
                script.line_endings = None;
                Ok(())
            }
            Self::DeleteStyle { index, style } => {
                let sec = script.ensure_styles_section_mut();
                if *index > sec.style_count() {
                    return Err(AssError::StyleIndexOutOfRange(*index));
                }
                sec.insert_style(*index, (**style).clone());
                script.line_endings = None;
                Ok(())
            }
            Self::ModifyStyle { index, before, .. } => {
                let st = script
                    .styles_section_mut()
                    .and_then(|sec| sec.get_style_mut(*index))
                    .ok_or(AssError::StyleIndexOutOfRange(*index))?;
                st.clone_from(before);
                Ok(())
            }
            Self::SetScriptInfo { key, before, .. } => {
                apply_script_info_value(script, key, before.as_deref());
                script.line_endings = None;
                Ok(())
            }
            Self::ReplaceAttachments {
                before_fonts,
                before_graphics,
                ..
            } => {
                apply_attachment_sections(script, before_fonts.as_ref(), before_graphics.as_ref());
                script.line_endings = None;
                Ok(())
            }
            Self::EditAttachmentSections(changes) => {
                replay_attachment_sections(script, changes, true)
            }
            Self::SyncFolds(change) => change.replay(script, true),
            Self::Batch(cmds) => {
                let rev_done = if matches!(cmds.last(), Some(Self::ModifyEventText { .. })) {
                    let done = apply_modify_text_batch(script, cmds, false)?;
                    if done == cmds.len() {
                        return Ok(());
                    }
                    done
                } else {
                    0
                };
                revert_batch_range(script, cmds, rev_done)
            }
        }
    }

    /// Approximate heap + stack memory footprint in bytes for bounded-history eviction.
    #[must_use]
    pub fn approx_bytes(&self) -> usize {
        let base = std::mem::size_of::<Self>();
        let extra = match self {
            Self::InsertEvent { event, .. } | Self::DeleteEvent { event, .. } => {
                event_heap_bytes(event)
            }
            Self::InsertEvents(items) | Self::DeleteEvents(items) => {
                items.capacity() * std::mem::size_of::<(usize, AssEvent)>()
                    + items
                        .iter()
                        .map(|(_, ev)| event_heap_bytes(ev))
                        .sum::<usize>()
            }
            Self::PermuteEvents(order) => order.capacity() * std::mem::size_of::<usize>(),
            Self::ModifyEventTime(_) => 0,
            Self::ModifyEventTimes(changes) => {
                changes.capacity() * std::mem::size_of::<EventTimeChange>()
            }
            Self::ModifyEvent { before, after, .. } => {
                2 * std::mem::size_of::<AssEvent>()
                    + event_heap_bytes(before)
                    + event_heap_bytes(after)
            }
            Self::ModifyEventText { before, after, .. } => before.capacity() + after.capacity(),
            Self::InsertStyle { style, .. } | Self::DeleteStyle { style, .. } => {
                std::mem::size_of::<AssStyle>() + style_heap_bytes(style)
            }
            Self::ModifyStyle { before, after, .. } => {
                2 * std::mem::size_of::<AssStyle>()
                    + style_heap_bytes(before)
                    + style_heap_bytes(after)
            }
            Self::SetScriptInfo { key, before, after } => {
                key.capacity()
                    + before.as_ref().map_or(0, String::capacity)
                    + after.as_ref().map_or(0, String::capacity)
            }
            Self::ReplaceAttachments {
                before_fonts,
                after_fonts,
                before_graphics,
                after_graphics,
            } => {
                raw_section_heap_bytes(before_fonts.as_ref())
                    + raw_section_heap_bytes(after_fonts.as_ref())
                    + raw_section_heap_bytes(before_graphics.as_ref())
                    + raw_section_heap_bytes(after_graphics.as_ref())
            }
            Self::EditAttachmentSections(changes) => {
                changes.capacity() * std::mem::size_of::<AttachmentSectionChange>()
                    + changes
                        .iter()
                        .map(|change| {
                            attachment_section_heap_bytes(&change.after)
                                + change
                                    .before
                                    .as_ref()
                                    .map_or(0, attachment_section_heap_bytes)
                        })
                        .sum::<usize>()
            }
            Self::SyncFolds(change) => change.heap_bytes(),
            Self::Batch(cmds) => cmds.iter().map(Self::approx_bytes).sum(),
        };
        base.saturating_add(extra)
    }
}

fn apply_attachment_sections(
    script: &mut ScriptFile,
    fonts: Option<&RawSection>,
    graphics: Option<&RawSection>,
) {
    replace_or_remove_raw_section(script, true, fonts);
    replace_or_remove_raw_section(script, false, graphics);
}

#[allow(clippy::cast_possible_truncation)]
fn ass_uuencode_bytes(data: &[u8], out: &mut Vec<String>) {
    if data.is_empty() {
        return;
    }
    let total_chars = (data.len() * 4).div_ceil(3);
    out.reserve(total_chars.div_ceil(80));
    let mut line = String::with_capacity(80);
    let push_byte = |b: u8, out: &mut Vec<String>, line: &mut String| {
        if line.len() == 80 {
            out.push(std::mem::replace(line, String::with_capacity(80)));
        }
        line.push(char::from(b + 33));
    };

    let (chunks, rem) = data.as_chunks::<3>();
    for c in chunks {
        let v = (u32::from(c[0]) << 16) | (u32::from(c[1]) << 8) | u32::from(c[2]);
        push_byte(((v >> 18) & 0x3F) as u8, out, &mut line);
        push_byte(((v >> 12) & 0x3F) as u8, out, &mut line);
        push_byte(((v >> 6) & 0x3F) as u8, out, &mut line);
        push_byte((v & 0x3F) as u8, out, &mut line);
    }
    match rem.len() {
        1 => {
            let v = u32::from(rem[0]) << 16;
            push_byte(((v >> 18) & 0x3F) as u8, out, &mut line);
            push_byte(((v >> 12) & 0x3F) as u8, out, &mut line);
        }
        2 => {
            let v = (u32::from(rem[0]) << 16) | (u32::from(rem[1]) << 8);
            push_byte(((v >> 18) & 0x3F) as u8, out, &mut line);
            push_byte(((v >> 12) & 0x3F) as u8, out, &mut line);
            push_byte(((v >> 6) & 0x3F) as u8, out, &mut line);
        }
        _ => {}
    }
    if !line.is_empty() {
        out.push(line);
    }
}

fn sanitize_font_attachment_name(filename: &str) -> String {
    filename
        .trim()
        .chars()
        .filter(|&c| !matches!(c, '\r' | '\n' | '\0'))
        .collect()
}

fn strip_ascii_prefix_icase_local<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    s.as_bytes()
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix.as_bytes()))
        .then(|| &s[prefix.len()..])
}

/// Coalesces multiple font attachments `(filename, raw_bytes)` into one atomic
/// [`EditCommand::ReplaceAttachments`] against `script`'s current `[Fonts]` and `[Graphics]`
/// sections, so attaching `K` fonts in a batch never drops the first `K - 1` fonts or clones
/// `[Fonts]` `O(K^2)` times in undo history.
#[must_use]
pub fn build_attach_many_command<N, B>(script: &ScriptFile, fonts: &[(N, B)]) -> EditCommand
where
    N: AsRef<str>,
    B: AsRef<[u8]>,
{
    let mut before_fonts: Option<RawSection> = None;
    let mut before_graphics: Option<RawSection> = None;
    for sec in &script.sections {
        match sec {
            Section::Fonts(r) => before_fonts = Some(r.clone()),
            Section::Graphics(r) => before_graphics = Some(r.clone()),
            _ => {}
        }
    }

    let mut clean_fonts: Vec<(String, &[u8])> = Vec::with_capacity(fonts.len());
    for (name, bytes) in fonts {
        let clean = sanitize_font_attachment_name(name.as_ref());
        if clean.is_empty() {
            continue;
        }
        if let Some(pos) = clean_fonts.iter().position(|(n, _)| *n == clean) {
            clean_fonts.remove(pos);
        }
        clean_fonts.push((clean, bytes.as_ref()));
    }

    if clean_fonts.is_empty() {
        return EditCommand::ReplaceAttachments {
            before_fonts: before_fonts.clone(),
            after_fonts: before_fonts,
            before_graphics: before_graphics.clone(),
            after_graphics: before_graphics,
        };
    }

    let mut raw = before_fonts.clone().unwrap_or_else(|| RawSection {
        header: "[Fonts]".to_owned(),
        lines: Vec::new(),
    });
    if !raw.lines.is_empty() {
        let mut kept: Vec<String> = Vec::with_capacity(raw.lines.len());
        let mut drop_block = false;
        for line in raw.lines {
            let trimmed = line.trim();
            if let Some(rest) = strip_ascii_prefix_icase_local(trimmed, "fontname:") {
                let existing_name = rest.trim();
                drop_block = clean_fonts.iter().any(|(n, _)| n == existing_name);
            }
            if !drop_block {
                kept.push(line);
            }
        }
        raw.lines = kept;
    }

    for (name, bytes) in clean_fonts {
        raw.lines.push(format!("fontname: {name}"));
        ass_uuencode_bytes(bytes, &mut raw.lines);
    }

    EditCommand::ReplaceAttachments {
        before_fonts,
        after_fonts: Some(raw),
        before_graphics: before_graphics.clone(),
        after_graphics: before_graphics,
    }
}

fn attachment_section_role(section: &Section) -> Option<bool> {
    match section {
        Section::Fonts(_) => Some(true),
        Section::Graphics(_) => Some(false),
        _ => None,
    }
}

fn attachment_section_heap_bytes(section: &Section) -> usize {
    match section {
        Section::Fonts(raw) | Section::Graphics(raw) => raw_section_heap_bytes(Some(raw)),
        _ => 0,
    }
}

fn replay_attachment_sections(
    script: &mut ScriptFile,
    changes: &[AttachmentSectionChange],
    reverting: bool,
) -> Result<(), AssError> {
    let mut previous = None;
    for (offset, change) in changes.iter().enumerate() {
        let role = attachment_section_role(&change.after);
        let ordered = previous.is_none_or(|index| index < change.index);
        let before = change.before.as_ref();
        let valid = match before {
            Some(section) => {
                let expected = if reverting { &change.after } else { section };
                attachment_section_role(section) == role
                    && script.sections.get(change.index) == Some(expected)
            }
            None => {
                offset + 1 == changes.len()
                    && if reverting {
                        change.index.checked_add(1) == Some(script.sections.len())
                            && script.sections.get(change.index) == Some(&change.after)
                    } else {
                        change.index == script.sections.len()
                    }
            }
        };
        if !ordered || role.is_none() || !valid {
            return Err(AssError::StaleAttachmentMetadata);
        }
        previous = Some(change.index);
    }
    for change in changes {
        if reverting {
            if let Some(before) = &change.before {
                script.sections[change.index].clone_from(before);
            } else {
                script.sections.pop();
            }
        } else if change.before.is_some() {
            script.sections[change.index].clone_from(&change.after);
        } else {
            script.sections.push(change.after.clone());
        }
    }
    script.line_endings = None;
    Ok(())
}

fn replace_or_remove_raw_section(
    script: &mut ScriptFile,
    is_fonts: bool,
    next: Option<&RawSection>,
) {
    let pos = script.sections.iter().position(|s| {
        if is_fonts {
            matches!(s, Section::Fonts(_))
        } else {
            matches!(s, Section::Graphics(_))
        }
    });
    match (pos, next) {
        (Some(i), Some(raw)) => {
            script.sections[i] = if is_fonts {
                Section::Fonts(raw.clone())
            } else {
                Section::Graphics(raw.clone())
            };
        }
        (Some(i), None) => {
            script.sections.remove(i);
        }
        (None, Some(raw)) => {
            script.sections.push(if is_fonts {
                Section::Fonts(raw.clone())
            } else {
                Section::Graphics(raw.clone())
            });
        }
        (None, None) => {}
    }
}

fn raw_section_heap_bytes(sec: Option<&RawSection>) -> usize {
    sec.map_or(0, |s| {
        s.header.capacity()
            + s.lines.capacity() * std::mem::size_of::<String>()
            + s.lines.iter().map(String::capacity).sum::<usize>()
    })
}

fn apply_batch_range(
    script: &mut ScriptFile,
    cmds: &[EditCommand],
    start: usize,
) -> Result<(), AssError> {
    let saved_endings = script.line_endings.clone();
    for (offset, cmd) in cmds[start..].iter().enumerate() {
        if let Err(err) = cmd.apply(script) {
            let applied = start + offset;
            for prev in cmds[..applied].iter().rev() {
                let _ = prev.revert(script);
            }
            script.line_endings = saved_endings;
            return Err(err);
        }
    }
    Ok(())
}

fn revert_batch_range(
    script: &mut ScriptFile,
    cmds: &[EditCommand],
    rev_done: usize,
) -> Result<(), AssError> {
    let saved_endings = script.line_endings.clone();
    let tail_end = cmds.len() - rev_done;
    for (offset, cmd) in cmds[..tail_end].iter().rev().enumerate() {
        if let Err(err) = cmd.revert(script) {
            let start = tail_end - offset;
            for prev in &cmds[start..] {
                let _ = prev.apply(script);
            }
            script.line_endings = saved_endings;
            return Err(err);
        }
    }
    Ok(())
}

#[inline]
fn script_has_extradata(script: &ScriptFile) -> bool {
    script.sections.iter().any(|sec| {
        matches!(
            sec,
            Section::Unknown(r) if r.header.trim().eq_ignore_ascii_case(crate::extradata::EXTRADATA_HEADER)
        )
    })
}

/// Applies/reverts a contiguous prefix (or reverse suffix) of `ModifyEventText` commands in a
/// single pass with zero `line_endings` churn, returning how many leading/trailing elements were
/// processed before hitting a non-`ModifyEventText` command (or `cmds.len()` if uniform).
fn apply_modify_text_batch(
    script: &mut ScriptFile,
    cmds: &[EditCommand],
    forward: bool,
) -> Result<usize, AssError> {
    let has_extradata = script_has_extradata(script);
    let Some(sec) = script.events_section_mut() else {
        let probe = if forward { cmds.first() } else { cmds.last() };
        let first_idx = match probe {
            Some(EditCommand::ModifyEventText { index, .. }) => *index,
            _ => 0,
        };
        return Err(AssError::EventIndexOutOfRange(first_idx));
    };
    if let Some(entries) = sec.entries_mut_dense() {
        if has_extradata {
            apply_modify_text_batch_dense::<true>(entries, cmds, forward)
        } else {
            apply_modify_text_batch_dense::<false>(entries, cmds, forward)
        }
    } else if has_extradata {
        apply_modify_text_batch_sparse::<true>(sec, cmds, forward)
    } else {
        apply_modify_text_batch_sparse::<false>(sec, cmds, forward)
    }
}

#[inline(always)]
#[allow(clippy::inline_always)]
fn set_event_text_maybe_preserve<const PRESERVE_EXTRADATA: bool>(ev: &mut AssEvent, text: &str) {
    if PRESERVE_EXTRADATA {
        set_event_text_preserving_extradata(ev, text);
    } else {
        ev.set_text_str(text);
    }
}

fn apply_modify_text_batch_dense<const PRESERVE_EXTRADATA: bool>(
    entries: &mut [EventEntry],
    cmds: &[EditCommand],
    forward: bool,
) -> Result<usize, AssError> {
    if forward {
        for (applied, cmd) in cmds.iter().enumerate() {
            let EditCommand::ModifyEventText { index, after, .. } = cmd else {
                return Ok(applied);
            };
            if let Some(EventEntry::Event(ev)) = entries.get_mut(*index) {
                set_event_text_maybe_preserve::<PRESERVE_EXTRADATA>(ev, after);
            } else {
                for prev in cmds[..applied].iter().rev() {
                    if let EditCommand::ModifyEventText {
                        index: pi, before, ..
                    } = prev
                        && let Some(EventEntry::Event(ev)) = entries.get_mut(*pi)
                    {
                        set_event_text_maybe_preserve::<PRESERVE_EXTRADATA>(ev, before);
                    }
                }
                return Err(AssError::EventIndexOutOfRange(*index));
            }
        }
    } else {
        for (reverted, cmd) in cmds.iter().rev().enumerate() {
            let EditCommand::ModifyEventText { index, before, .. } = cmd else {
                return Ok(reverted);
            };
            if let Some(EventEntry::Event(ev)) = entries.get_mut(*index) {
                set_event_text_maybe_preserve::<PRESERVE_EXTRADATA>(ev, before);
            } else {
                let start = cmds.len() - reverted;
                for prev in &cmds[start..] {
                    if let EditCommand::ModifyEventText {
                        index: pi, after, ..
                    } = prev
                        && let Some(EventEntry::Event(ev)) = entries.get_mut(*pi)
                    {
                        set_event_text_maybe_preserve::<PRESERVE_EXTRADATA>(ev, after);
                    }
                }
                return Err(AssError::EventIndexOutOfRange(*index));
            }
        }
    }
    Ok(cmds.len())
}

#[cold]
#[inline(never)]
fn apply_modify_text_batch_sparse<const PRESERVE_EXTRADATA: bool>(
    sec: &mut crate::model::EventsSection,
    cmds: &[EditCommand],
    forward: bool,
) -> Result<usize, AssError> {
    if forward {
        for (applied, cmd) in cmds.iter().enumerate() {
            let EditCommand::ModifyEventText { index, after, .. } = cmd else {
                return Ok(applied);
            };
            if let Some(ev) = sec.get_event_mut(*index) {
                set_event_text_maybe_preserve::<PRESERVE_EXTRADATA>(ev, after);
            } else {
                for prev in cmds[..applied].iter().rev() {
                    if let EditCommand::ModifyEventText {
                        index: pi, before, ..
                    } = prev
                        && let Some(ev) = sec.get_event_mut(*pi)
                    {
                        set_event_text_maybe_preserve::<PRESERVE_EXTRADATA>(ev, before);
                    }
                }
                return Err(AssError::EventIndexOutOfRange(*index));
            }
        }
    } else {
        for (reverted, cmd) in cmds.iter().rev().enumerate() {
            let EditCommand::ModifyEventText { index, before, .. } = cmd else {
                return Ok(reverted);
            };
            if let Some(ev) = sec.get_event_mut(*index) {
                set_event_text_maybe_preserve::<PRESERVE_EXTRADATA>(ev, before);
            } else {
                let start = cmds.len() - reverted;
                for prev in &cmds[start..] {
                    if let EditCommand::ModifyEventText {
                        index: pi, after, ..
                    } = prev
                        && let Some(ev) = sec.get_event_mut(*pi)
                    {
                        set_event_text_maybe_preserve::<PRESERVE_EXTRADATA>(ev, after);
                    }
                }
                return Err(AssError::EventIndexOutOfRange(*index));
            }
        }
    }
    Ok(cmds.len())
}

fn apply_time_changes(
    sec: &mut crate::model::EventsSection,
    changes: &[EventTimeChange],
    forward: bool,
) -> Result<(), AssError> {
    let count = sec.event_count();
    for ch in changes {
        if ch.index >= count {
            return Err(AssError::EventIndexOutOfRange(ch.index));
        }
    }
    if let Some(entries) = sec.entries_mut_dense() {
        for ch in changes {
            if let Some(EventEntry::Event(ev)) = entries.get_mut(ch.index) {
                let (s, e) = if forward {
                    (ch.after_start, ch.after_end)
                } else {
                    (ch.before_start, ch.before_end)
                };
                ev.set_start(s);
                ev.set_end(e);
            }
        }
        return Ok(());
    }
    for ch in changes {
        let Some(ev) = sec.get_event_mut(ch.index) else {
            return Err(AssError::EventIndexOutOfRange(ch.index));
        };
        let (s, e) = if forward {
            (ch.after_start, ch.after_end)
        } else {
            (ch.before_start, ch.before_end)
        };
        ev.set_start(s);
        ev.set_end(e);
    }
    Ok(())
}

fn apply_script_info_value(script: &mut ScriptFile, key: &str, value: Option<&str>) {
    match value {
        Some(v) => script.ensure_script_info_mut().set(key, v),
        None => {
            if let Some(info) = script.script_info_mut() {
                let _ = info.remove(key);
            }
        }
    }
}

fn invert_permutation(order: &[usize]) -> Result<Vec<usize>, AssError> {
    let n = order.len();
    let mut inv = vec![usize::MAX; n];
    for (dst, &src) in order.iter().enumerate() {
        if src >= n || inv[src] != usize::MAX {
            return Err(AssError::InvalidPermutation(n));
        }
        inv[src] = dst;
    }
    Ok(inv)
}

fn event_heap_bytes(ev: &AssEvent) -> usize {
    ev.style.heap_bytes()
        + ev.name.heap_bytes()
        + ev.effect.heap_bytes()
        + ev.text.capacity()
        + ev.raw_line.as_deref().map_or(0, str::len)
}

fn style_heap_bytes(st: &AssStyle) -> usize {
    st.name.capacity()
        + st.fontname.capacity()
        + st.primary_colour.capacity()
        + st.secondary_colour.capacity()
        + st.outline_colour.capacity()
        + st.back_colour.capacity()
        + st.raw_line.as_ref().map_or(0, String::capacity)
}

/// Approximates retained heap storage for an undoable complete-script edit.
#[must_use]
pub fn script_storage_bytes(script: &ScriptFile) -> usize {
    fn strings(values: &[String]) -> usize {
        std::mem::size_of_val(values) + values.iter().map(String::capacity).sum::<usize>()
    }
    fn styles(entries: &[StyleEntry]) -> usize {
        std::mem::size_of_val(entries)
            + entries
                .iter()
                .map(|entry| match entry {
                    StyleEntry::Style(style) => {
                        std::mem::size_of::<AssStyle>() + style_heap_bytes(style)
                    }
                    StyleEntry::Comment(line) | StyleEntry::Raw(line) => line.capacity(),
                    StyleEntry::Blank => 0,
                })
                .sum::<usize>()
    }
    fn events(entries: &[EventEntry]) -> usize {
        std::mem::size_of_val(entries)
            + entries
                .iter()
                .map(|entry| match entry {
                    EventEntry::Event(event) => event_heap_bytes(event),
                    EventEntry::Comment(line) | EventEntry::Raw(line) => line.capacity(),
                    EventEntry::Blank => 0,
                })
                .sum::<usize>()
    }
    // The snapshot is held in memory, not serialized. Count raw attachment lines and the
    // retained style/event allocations as well as text, otherwise the undo cap undercharges it.
    std::mem::size_of::<ScriptFile>()
        + script.sections.capacity() * std::mem::size_of::<Section>()
        + script.line_endings.as_ref().map_or(0, |terms| {
            terms.capacity() * std::mem::size_of::<LineEnding>()
        })
        + script
            .sections
            .iter()
            .map(|section| match section {
                Section::Preamble(lines) => strings(lines),
                Section::ScriptInfo(sec) | Section::AegisubGarbage(sec) => {
                    sec.header.capacity()
                        + sec.entries.capacity() * std::mem::size_of::<KeyValueEntry>()
                        + sec
                            .entries
                            .iter()
                            .map(|entry| match entry {
                                KeyValueEntry::KeyValue {
                                    key,
                                    separator,
                                    value,
                                } => key.capacity() + separator.capacity() + value.capacity(),
                                KeyValueEntry::Comment(line) | KeyValueEntry::Raw(line) => {
                                    line.capacity()
                                }
                                KeyValueEntry::Blank => 0,
                            })
                            .sum::<usize>()
                }
                Section::Styles(sec) => {
                    sec.header.capacity()
                        + strings(&sec.format)
                        + sec.raw_format_line.as_ref().map_or(0, String::capacity)
                        + styles(&sec.pre_format_entries)
                        + styles(&sec.entries)
                }
                Section::Events(sec) => {
                    sec.header.capacity()
                        + strings(&sec.format)
                        + sec.raw_format_line.as_ref().map_or(0, String::capacity)
                        + events(sec.pre_format_entries())
                        + events(sec.entries())
                        + sec.event_count() * std::mem::size_of::<u32>()
                }
                Section::Fonts(sec) | Section::Graphics(sec) | Section::Unknown(sec) => {
                    raw_section_heap_bytes(Some(sec))
                }
            })
            .sum::<usize>()
}

const ENTRY_BEFORE_EXTRADATA: u8 = 1 << 0;
const ENTRY_AFTER_EXTRADATA: u8 = 1 << 1;

#[derive(Debug, Clone)]
struct HistoryEntry {
    cmd: EditCommand,
    bytes: usize,
    text_prefix_flags: u8,
}

/// Bounded undo/redo stack with automatic text-edit coalescing.
#[derive(Debug, Clone)]
pub struct UndoHistory {
    entries: VecDeque<HistoryEntry>,
    cursor: usize,
    used_bytes: usize,
    max_bytes: usize,
    min_steps: usize,
    coalescing_open: bool,
}

impl Default for UndoHistory {
    fn default() -> Self {
        Self::with_budget(DEFAULT_MAX_HISTORY_BYTES, DEFAULT_MIN_HISTORY_STEPS)
    }
}

impl UndoHistory {
    /// Creates a new history capped at `max_bytes` approximate memory (retains at least 1 step).
    #[must_use]
    pub fn new(max_bytes: usize) -> Self {
        Self::with_budget(max_bytes, 1)
    }

    /// Creates a new history capped at `max_bytes` while always preserving at least `min_steps`.
    #[must_use]
    pub fn with_budget(max_bytes: usize, min_steps: usize) -> Self {
        Self {
            entries: VecDeque::new(),
            cursor: 0,
            used_bytes: 0,
            max_bytes: max_bytes.max(1024),
            min_steps: min_steps.max(1),
            coalescing_open: false,
        }
    }

    /// Updates the memory budget and minimum retained step count, immediately evicting oldest
    /// entries beyond `min_steps` if over budget.
    pub fn set_budget(&mut self, max_bytes: usize, min_steps: usize) {
        self.max_bytes = max_bytes.max(1024);
        self.min_steps = min_steps.max(1);
        self.evict_oldest_if_over_budget();
    }

    /// Configured memory budget in bytes.
    #[must_use]
    pub const fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    /// Minimum number of undo steps always retained regardless of byte budget.
    #[must_use]
    pub const fn min_steps(&self) -> usize {
        self.min_steps
    }

    /// Prevents the next text edit from merging with the previous undo entry (e.g. on focus loss).
    #[inline]
    pub fn break_coalescing(&mut self) {
        self.coalescing_open = false;
    }

    /// Number of steps currently on the undo stack.
    #[inline]
    #[must_use]
    pub const fn undo_len(&self) -> usize {
        self.cursor
    }

    /// Number of steps currently on the redo stack.
    #[inline]
    #[must_use]
    pub fn redo_len(&self) -> usize {
        self.entries.len().saturating_sub(self.cursor)
    }

    /// Approximate tracked memory usage in bytes.
    #[must_use]
    pub const fn used_bytes(&self) -> usize {
        self.used_bytes
    }

    /// Applies `cmd` to `script` and pushes it onto the undo stack, clearing the redo stack.
    /// Consecutive `ModifyEventText` commands targeting the same line coalesce in-place.
    ///
    /// # Errors
    /// Returns an [`AssError`] if [`EditCommand::apply`] fails on `script`.
    pub fn execute(&mut self, script: &mut ScriptFile, cmd: EditCommand) -> Result<(), AssError> {
        let (is_text, bytes, prefix_flags) = match &cmd {
            EditCommand::ModifyEventText {
                index,
                before,
                after,
            } => {
                let prefix_flags = u8::from(before.as_bytes().starts_with(b"{="))
                    | (u8::from(after.as_bytes().starts_with(b"{=")) << 1);
                apply_modify_event_text_fast(
                    script,
                    *index,
                    after,
                    prefix_flags & ENTRY_AFTER_EXTRADATA,
                )?;
                (
                    true,
                    std::mem::size_of::<EditCommand>()
                        .saturating_add(before.capacity() + after.capacity()),
                    prefix_flags,
                )
            }
            EditCommand::ModifyEventTime(ch) => {
                apply_single_time_change(script, *ch, true)?;
                (false, std::mem::size_of::<EditCommand>(), 0)
            }
            _ => {
                cmd.apply(script)?;
                (false, cmd.approx_bytes(), 0)
            }
        };
        self.clear_redo();

        if self.coalescing_open
            && is_text
            && self.cursor > 0
            && matches!(
                (self.entries.get(self.cursor - 1), &cmd),
                (
                    Some(HistoryEntry {
                        cmd: EditCommand::ModifyEventText { index: prev_i, .. },
                        ..
                    }),
                    EditCommand::ModifyEventText { index: new_i, .. }
                ) if *prev_i == *new_i
            )
        {
            if let EditCommand::ModifyEventText {
                after: new_after, ..
            } = cmd
                && let Some(last) = self.entries.get_mut(self.cursor - 1)
                && let EditCommand::ModifyEventText {
                    after: prev_after, ..
                } = &mut last.cmd
            {
                let old_bytes = last.bytes;
                *prev_after = new_after;
                last.text_prefix_flags = (last.text_prefix_flags & ENTRY_BEFORE_EXTRADATA)
                    | (prefix_flags & ENTRY_AFTER_EXTRADATA);
                let new_bytes = last.cmd.approx_bytes();
                last.bytes = new_bytes;
                self.used_bytes = self
                    .used_bytes
                    .saturating_sub(old_bytes)
                    .saturating_add(new_bytes);
                if self.used_bytes > self.max_bytes {
                    self.evict_oldest_if_over_budget();
                }
            }
            return Ok(());
        }

        self.coalescing_open = is_text;
        self.entries.push_back(HistoryEntry {
            cmd,
            bytes,
            text_prefix_flags: prefix_flags,
        });
        self.cursor = self.entries.len();
        self.used_bytes = self.used_bytes.saturating_add(bytes);
        if self.used_bytes > self.max_bytes {
            self.evict_oldest_if_over_budget();
        }
        Ok(())
    }

    /// Applies `cmd` and coalesces consecutive same-target `ModifyEvent` / `Batch(ModifyEvent)`
    /// edits in place while `coalescing_open` is set (`BUG-S2-3`, e.g. `Actor`/`Effect` typing).
    /// Returns `Ok(true)` if merged into the top undo entry, or `Ok(false)` if pushed as a new step.
    ///
    /// # Errors
    /// Returns an [`AssError`] if [`EditCommand::apply`] fails on `script`.
    pub fn execute_coalescable(
        &mut self,
        script: &mut ScriptFile,
        cmd: EditCommand,
    ) -> Result<bool, AssError> {
        cmd.apply(script)?;
        self.clear_redo();

        if self.coalescing_open
            && self.cursor > 0
            && let Some(last) = self.entries.get_mut(self.cursor - 1)
        {
            match (&mut last.cmd, &cmd) {
                (
                    EditCommand::ModifyEvent { index: prev_i, .. },
                    EditCommand::ModifyEvent { index: new_i, .. },
                ) if *prev_i == *new_i => {
                    if let EditCommand::ModifyEvent {
                        after: new_after, ..
                    } = cmd
                        && let EditCommand::ModifyEvent {
                            after: prev_after, ..
                        } = &mut last.cmd
                    {
                        let old_bytes = last.bytes;
                        *prev_after = new_after;
                        let new_bytes = last.cmd.approx_bytes();
                        last.bytes = new_bytes;
                        self.used_bytes = self
                            .used_bytes
                            .saturating_sub(old_bytes)
                            .saturating_add(new_bytes);
                        if self.used_bytes > self.max_bytes {
                            self.evict_oldest_if_over_budget();
                        }
                        return Ok(true);
                    }
                    unreachable!("matched ModifyEvent pair");
                }
                (EditCommand::Batch(prev_cmds), EditCommand::Batch(new_cmds))
                    if prev_cmds.len() == new_cmds.len()
                        && !prev_cmds.is_empty()
                        && prev_cmds.iter().zip(new_cmds.iter()).all(|pair| {
                            matches!(
                                pair,
                                (
                                    EditCommand::ModifyEvent { index: pi, .. },
                                    EditCommand::ModifyEvent { index: ni, .. }
                                ) if pi == ni
                            )
                        }) =>
                {
                    if let EditCommand::Batch(new_cmds) = cmd
                        && let EditCommand::Batch(prev_cmds) = &mut last.cmd
                    {
                        let old_bytes = last.bytes;
                        for (prev_c, new_c) in prev_cmds.iter_mut().zip(new_cmds) {
                            if let (
                                EditCommand::ModifyEvent {
                                    after: prev_after, ..
                                },
                                EditCommand::ModifyEvent {
                                    after: new_after, ..
                                },
                            ) = (prev_c, new_c)
                            {
                                *prev_after = new_after;
                            }
                        }
                        let new_bytes = last.cmd.approx_bytes();
                        last.bytes = new_bytes;
                        self.used_bytes = self
                            .used_bytes
                            .saturating_sub(old_bytes)
                            .saturating_add(new_bytes);
                        if self.used_bytes > self.max_bytes {
                            self.evict_oldest_if_over_budget();
                        }
                        return Ok(true);
                    }
                    unreachable!("matched Batch(ModifyEvent) pair");
                }
                _ => {}
            }
        }

        let bytes = cmd.approx_bytes();
        self.coalescing_open =
            matches!(cmd, EditCommand::ModifyEvent { .. } | EditCommand::Batch(_));
        self.entries.push_back(HistoryEntry {
            cmd,
            bytes,
            text_prefix_flags: 0,
        });
        self.cursor = self.entries.len();
        self.used_bytes = self.used_bytes.saturating_add(bytes);
        if self.used_bytes > self.max_bytes {
            self.evict_oldest_if_over_budget();
        }
        Ok(false)
    }

    /// Records an external, already accounted edit without changing the script itself.
    ///
    /// The document owns the inactive script and swaps it only when crossing this step.
    #[cold]
    #[inline(never)]
    pub fn push_accounted_noop(&mut self, bytes: usize) {
        self.coalescing_open = false;
        self.clear_redo();
        let bytes = Self::accounted_noop_charge(bytes);
        self.entries.push_back(HistoryEntry {
            cmd: EditCommand::Batch(Vec::new()),
            bytes,
            text_prefix_flags: 0,
        });
        self.cursor = self.entries.len();
        self.used_bytes = self.used_bytes.saturating_add(bytes);
        if self.used_bytes > self.max_bytes {
            self.evict_oldest_if_over_budget();
        }
    }

    /// Undoes the most recent command, returning `true` if a step was undone.
    ///
    /// # Errors
    /// Returns an [`AssError`] if reverting the command fails on `script`.
    #[inline]
    pub fn undo(&mut self, script: &mut ScriptFile) -> Result<bool, AssError> {
        self.coalescing_open = false;
        if self.cursor == 0 {
            return Ok(false);
        }
        let entry = &self.entries[self.cursor - 1];
        match &entry.cmd {
            EditCommand::ModifyEventText { index, before, .. } => {
                apply_modify_event_text_fast(
                    script,
                    *index,
                    before,
                    entry.text_prefix_flags & ENTRY_BEFORE_EXTRADATA,
                )?;
            }
            EditCommand::ModifyEventTime(ch) => {
                apply_single_time_change(script, *ch, false)?;
            }
            cmd => cmd.revert(script)?,
        }
        self.cursor -= 1;
        Ok(true)
    }

    /// Redoes the most recently undone command, returning `true` if a step was redone.
    ///
    /// # Errors
    /// Returns an [`AssError`] if re-applying the command fails on `script`.
    #[inline]
    pub fn redo(&mut self, script: &mut ScriptFile) -> Result<bool, AssError> {
        self.coalescing_open = false;
        if self.cursor >= self.entries.len() {
            return Ok(false);
        }
        let entry = &self.entries[self.cursor];
        match &entry.cmd {
            EditCommand::ModifyEventText { index, after, .. } => {
                apply_modify_event_text_fast(
                    script,
                    *index,
                    after,
                    entry.text_prefix_flags & ENTRY_AFTER_EXTRADATA,
                )?;
            }
            EditCommand::ModifyEventTime(ch) => {
                apply_single_time_change(script, *ch, true)?;
            }
            cmd => cmd.apply(script)?,
        }
        self.cursor += 1;
        Ok(true)
    }

    /// Byte charge for the document-owned payload of an accounted empty batch.
    #[doc(hidden)]
    #[must_use]
    pub const fn accounted_noop_charge(script_bytes: usize) -> usize {
        script_bytes.saturating_add(std::mem::size_of::<HistoryEntry>())
    }

    /// Inspect an empty batch *after* a successful stock undo/redo crossed it.
    ///
    /// Zero means a normal empty batch, while a nonzero charge includes both
    /// the external payload and the history entry. Other commands do not qualify.
    #[doc(hidden)]
    #[must_use]
    #[cold]
    #[inline(never)]
    pub fn crossed_empty_batch_charge(&self, expected_cursor: usize, redo: bool) -> Option<usize> {
        if self.cursor != expected_cursor {
            return None;
        }
        let index = self.cursor.checked_sub(usize::from(redo))?;
        let entry = self.entries.get(index)?;
        let HistoryEntry {
            cmd: EditCommand::Batch(commands),
            bytes,
            text_prefix_flags: 0,
        } = entry
        else {
            return None;
        };
        if !commands.is_empty() || self.used_bytes < *bytes {
            return None;
        }
        if commands.capacity() == 0 && *bytes >= Self::accounted_noop_charge(0) {
            Some(*bytes)
        } else if *bytes == entry.cmd.approx_bytes() {
            Some(0)
        } else {
            None
        }
    }

    /// Roll back a cursor-only transition after verifying the crossed marker and its charge.
    #[doc(hidden)]
    #[must_use]
    #[cold]
    #[inline(never)]
    pub fn rewind_crossed_accounted_noop(
        &mut self,
        expected_cursor: usize,
        redo: bool,
        charge: usize,
    ) -> bool {
        if charge == 0 || self.crossed_empty_batch_charge(expected_cursor, redo) != Some(charge) {
            return false;
        }
        if redo {
            self.cursor -= 1;
        } else {
            self.cursor += 1;
        }
        true
    }

    /// Document-specialized copy of the stock two-arm undo fast path.
    #[doc(hidden)]
    #[inline]
    pub fn undo_hot(&mut self, script: &mut ScriptFile) -> Result<bool, AssError> {
        self.coalescing_open = false;
        if self.cursor == 0 {
            return Ok(false);
        }
        let entry = &self.entries[self.cursor - 1];
        match &entry.cmd {
            EditCommand::ModifyEventText { index, before, .. } => {
                apply_modify_event_text_fast(
                    script,
                    *index,
                    before,
                    entry.text_prefix_flags & ENTRY_BEFORE_EXTRADATA,
                )?;
            }
            EditCommand::ModifyEventTime(ch) => {
                apply_single_time_change(script, *ch, false)?;
            }
            cmd => cmd.revert(script)?,
        }
        self.cursor -= 1;
        Ok(true)
    }

    /// Document-specialized copy of the stock two-arm redo fast path.
    #[doc(hidden)]
    #[inline]
    pub fn redo_hot(&mut self, script: &mut ScriptFile) -> Result<bool, AssError> {
        self.coalescing_open = false;
        if self.cursor >= self.entries.len() {
            return Ok(false);
        }
        let entry = &self.entries[self.cursor];
        match &entry.cmd {
            EditCommand::ModifyEventText { index, after, .. } => {
                apply_modify_event_text_fast(
                    script,
                    *index,
                    after,
                    entry.text_prefix_flags & ENTRY_AFTER_EXTRADATA,
                )?;
            }
            EditCommand::ModifyEventTime(ch) => {
                apply_single_time_change(script, *ch, true)?;
            }
            cmd => cmd.apply(script)?,
        }
        self.cursor += 1;
        Ok(true)
    }

    #[inline]
    fn clear_redo(&mut self) {
        while self.entries.len() > self.cursor {
            if let Some(entry) = self.entries.pop_back() {
                self.used_bytes = self.used_bytes.saturating_sub(entry.bytes);
            }
        }
    }

    #[cold]
    #[inline(never)]
    fn evict_oldest_if_over_budget(&mut self) {
        let floor = self.min_steps.max(1);
        while self.used_bytes > self.max_bytes && self.cursor > floor {
            if let Some(oldest) = self.entries.pop_front() {
                self.cursor -= 1;
                self.used_bytes = self.used_bytes.saturating_sub(oldest.bytes);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{AssEvent, AssStyle, EventEntry};
    use crate::time::AssTime;
    use std::time::Instant;

    #[test]
    fn accounted_noop_crossing_validates_cursor_charge_and_command() {
        let mut history = UndoHistory::default();
        let mut script = ScriptFile::new_default();
        let charge = UndoHistory::accounted_noop_charge(script_storage_bytes(&script));
        history.push_accounted_noop(script_storage_bytes(&script));
        let used = history.used_bytes();
        assert!(history.undo_hot(&mut script).expect("cross accounted undo"));
        assert_eq!(history.crossed_empty_batch_charge(0, false), Some(charge));
        assert!(!history.rewind_crossed_accounted_noop(1, false, charge));
        assert!(!history.rewind_crossed_accounted_noop(0, false, charge + 1));
        assert_eq!(
            (history.undo_len(), history.redo_len(), history.used_bytes()),
            (0, 1, used)
        );
        assert!(history.rewind_crossed_accounted_noop(0, false, charge));
        assert!(history.undo_hot(&mut script).expect("undo again"));
        assert!(history.redo_hot(&mut script).expect("cross accounted redo"));
        assert_eq!(history.crossed_empty_batch_charge(1, true), Some(charge));
        assert!(history.rewind_crossed_accounted_noop(1, true, charge));
        assert_eq!(
            (history.undo_len(), history.redo_len(), history.used_bytes()),
            (0, 1, used)
        );
        assert!(
            history
                .redo_hot(&mut script)
                .expect("restore accounted step")
        );

        for command in [
            EditCommand::Batch(Vec::new()),
            EditCommand::Batch(Vec::with_capacity(1)),
        ] {
            history
                .execute(&mut script, command)
                .expect("ordinary empty batch");
            let allocated = history.used_bytes();
            assert!(history.undo_hot(&mut script).expect("ordinary undo"));
            assert_eq!(history.crossed_empty_batch_charge(1, false), Some(0));
            assert!(!history.rewind_crossed_accounted_noop(1, false, 0));
            assert!(!history.rewind_crossed_accounted_noop(1, false, charge));
            assert_eq!(
                (history.undo_len(), history.redo_len(), history.used_bytes()),
                (1, 1, allocated)
            );
            assert!(history.redo_hot(&mut script).expect("ordinary redo"));
            assert_eq!(history.crossed_empty_batch_charge(2, true), Some(0));
            assert!(!history.rewind_crossed_accounted_noop(2, true, charge));
            assert!(history.undo_hot(&mut script).expect("reuse cursor"));
        }
    }

    #[test]
    fn coalesces_consecutive_text_edits_and_supports_undo_redo() {
        let mut script = ScriptFile::new_default();
        let mut history = UndoHistory::default();

        history
            .execute(
                &mut script,
                EditCommand::InsertEvent {
                    index: 0,
                    event: AssEvent {
                        stable_id: crate::model::next_event_id(),
                        text: "H".to_owned(),
                        ..AssEvent::default()
                    },
                },
            )
            .expect("insert");
        assert_eq!(history.undo_len(), 1);

        // Consecutive text edits on line 0 coalesce into a single undo entry.
        history
            .execute(
                &mut script,
                EditCommand::ModifyEventText {
                    index: 0,
                    before: "H".to_owned(),
                    after: "He".to_owned(),
                },
            )
            .expect("edit 1");
        history
            .execute(
                &mut script,
                EditCommand::ModifyEventText {
                    index: 0,
                    before: "He".to_owned(),
                    after: "Hello".to_owned(),
                },
            )
            .expect("edit 2");
        assert_eq!(history.undo_len(), 2);
        assert_eq!(
            script
                .events_section()
                .and_then(|s| s.get_event(0))
                .map(|e| e.text.as_str()),
            Some("Hello")
        );

        // Single undo reverts both coalesced edits back to "H".
        assert!(history.undo(&mut script).expect("undo"));
        assert_eq!(
            script
                .events_section()
                .and_then(|s| s.get_event(0))
                .map(|e| e.text.as_str()),
            Some("H")
        );

        // Redo restores "Hello".
        assert!(history.redo(&mut script).expect("redo"));
        assert_eq!(
            script
                .events_section()
                .and_then(|s| s.get_event(0))
                .map(|e| e.text.as_str()),
            Some("Hello")
        );
    }

    #[test]
    fn style_edits_and_memory_bound_eviction_work() {
        let mut script = ScriptFile::new_default();
        let mut history = UndoHistory::new(2048);

        let custom = AssStyle {
            name: "Sign".to_owned(),
            fontsize: 64.0,
            ..AssStyle::default()
        };
        history
            .execute(
                &mut script,
                EditCommand::InsertStyle {
                    index: 1,
                    style: Box::new(custom),
                },
            )
            .expect("insert style");
        assert_eq!(script.styles().count(), 2);

        history.undo(&mut script).expect("undo style");
        assert_eq!(script.styles().count(), 1);
        history.redo(&mut script).expect("redo style");
        assert_eq!(script.styles().count(), 2);

        // Push many large text edits with coalescing broken to trigger bounded eviction.
        history
            .execute(
                &mut script,
                EditCommand::InsertEvent {
                    index: 0,
                    event: AssEvent::default(),
                },
            )
            .expect("insert event");
        for i in 0..30 {
            history.break_coalescing();
            let payload = format!("{i}:{}", "x".repeat(200));
            history
                .execute(
                    &mut script,
                    EditCommand::ModifyEventText {
                        index: 0,
                        before: String::new(),
                        after: payload,
                    },
                )
                .expect("large edit");
        }
        assert!(history.used_bytes() <= 2048);
        assert!(history.undo_len() < 30);
    }

    #[test]
    fn undo_redo_step_is_fast_on_20k_lines() {
        let mut script = ScriptFile::new_default();
        let entries: Vec<EventEntry> = (0..20_000)
            .map(|i| {
                EventEntry::Event(AssEvent {
                    stable_id: crate::model::next_event_id(),
                    start: AssTime::from_cs(i * 100),
                    end: AssTime::from_cs(i * 100 + 80),
                    text: format!("Line {i}"),
                    ..AssEvent::default()
                })
            })
            .collect();
        script.ensure_events_section_mut().set_entries(entries);

        let mut history = UndoHistory::default();
        history
            .execute(
                &mut script,
                EditCommand::ModifyEventText {
                    index: 19_999,
                    before: "Line 19999".to_owned(),
                    after: "Edited 19999".to_owned(),
                },
            )
            .expect("edit");

        // Best of 5 undo+redo pairs: the budget is for the operation, not for
        // a scheduler hiccup on a shared CI runner.
        let mut elapsed_ms = f64::MAX;
        for _ in 0..5 {
            let t0 = Instant::now();
            assert!(history.undo(&mut script).expect("undo"));
            assert!(history.redo(&mut script).expect("redo"));
            elapsed_ms = elapsed_ms.min(t0.elapsed().as_secs_f64() * 1000.0);
        }
        assert!(
            elapsed_ms < 5.0,
            "undo+redo on 20k lines took {elapsed_ms:.3} ms (budget < 5 ms)"
        );
    }

    #[test]
    fn set_script_info_supports_insert_update_remove_and_undo_redo() {
        let mut script = ScriptFile::new_default();
        let mut history = UndoHistory::default();

        history
            .execute(
                &mut script,
                EditCommand::SetScriptInfo {
                    key: "YCbCr Matrix".to_owned(),
                    before: None,
                    after: Some("TV.709".to_owned()),
                },
            )
            .expect("insert");
        assert_eq!(
            script.script_info().and_then(|s| s.get("YCbCr Matrix")),
            Some("TV.709")
        );

        history
            .execute(
                &mut script,
                EditCommand::SetScriptInfo {
                    key: "PlayResX".to_owned(),
                    before: Some("1920".to_owned()),
                    after: Some("1280".to_owned()),
                },
            )
            .expect("update");
        assert_eq!(
            script.script_info().and_then(|s| s.get("PlayResX")),
            Some("1280")
        );

        assert!(history.undo(&mut script).expect("undo update"));
        assert_eq!(
            script.script_info().and_then(|s| s.get("PlayResX")),
            Some("1920")
        );

        assert!(history.undo(&mut script).expect("undo insert"));
        assert_eq!(
            script.script_info().and_then(|s| s.get("YCbCr Matrix")),
            None
        );

        assert!(history.redo(&mut script).expect("redo insert"));
        assert_eq!(
            script.script_info().and_then(|s| s.get("YCbCr Matrix")),
            Some("TV.709")
        );
    }

    #[test]
    fn permute_and_batch_delete_preserve_comments_and_round_trip_undo_redo() {
        let raw = "\
[Script Info]
ScriptType: v4.00+

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
; leading comment
Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Zero
Dialogue: 0,0:00:02.00,0:00:03.00,Default,,0,0,0,,One
; middle comment
Dialogue: 0,0:00:03.00,0:00:04.00,Default,,0,0,0,,Two
Dialogue: 0,0:00:04.00,0:00:05.00,Default,,0,0,0,,Three
";
        let mut script = crate::parse_ass(raw).value;
        let mut history = UndoHistory::default();

        // Permute [Zero, One, Two, Three] -> [Two, Three, Zero, One].
        history
            .execute(&mut script, EditCommand::PermuteEvents(vec![2, 3, 0, 1]))
            .expect("permute");
        let texts: Vec<&str> = script.events().map(AssEvent::text).collect();
        assert_eq!(texts, vec!["Two", "Three", "Zero", "One"]);
        // Non-event entries stay in place.
        assert!(matches!(
            script.events_section().unwrap().entries()[0],
            EventEntry::Comment(_)
        ));
        assert!(matches!(
            script.events_section().unwrap().entries()[3],
            EventEntry::Comment(_)
        ));

        history.undo(&mut script).expect("undo permute");
        let reverted: Vec<&str> = script.events().map(AssEvent::text).collect();
        assert_eq!(reverted, vec!["Zero", "One", "Two", "Three"]);

        // Batch delete rows 0 and 2 ([Zero, Two]) -> leaves [One, Three], then undo restores all.
        let ev0 = script.events().next().unwrap().clone();
        let ev2 = script.events().nth(2).unwrap().clone();
        history
            .execute(
                &mut script,
                EditCommand::DeleteEvents(vec![(0, ev0), (2, ev2)]),
            )
            .expect("batch delete");
        let after_del: Vec<&str> = script.events().map(AssEvent::text).collect();
        assert_eq!(after_del, vec!["One", "Three"]);

        history.undo(&mut script).expect("undo delete");
        let restored: Vec<&str> = script.events().map(AssEvent::text).collect();
        assert_eq!(restored, vec!["Zero", "One", "Two", "Three"]);
        assert_eq!(crate::serialize_ass(&script), raw);

        // Invalid permutation rejected cleanly.
        assert!(matches!(
            EditCommand::PermuteEvents(vec![0, 0, 1, 2]).apply(&mut script),
            Err(AssError::InvalidPermutation(4))
        ));
    }

    #[test]
    fn replace_attachments_apply_and_undo_roundtrip() {
        let mut script = ScriptFile::new_default();
        let mut history = UndoHistory::default();
        let fonts_sec = RawSection {
            header: "[Fonts]".to_owned(),
            lines: vec!["fontname: Sample.ttf".to_owned(), "!!!!".to_owned()],
        };
        let cmd = EditCommand::ReplaceAttachments {
            before_fonts: None,
            after_fonts: Some(fonts_sec.clone()),
            before_graphics: None,
            after_graphics: None,
        };
        history
            .execute(&mut script, cmd)
            .expect("apply attachments");
        assert!(
            script
                .sections
                .iter()
                .any(|s| matches!(s, Section::Fonts(r) if r == &fonts_sec))
        );

        history.undo(&mut script).expect("undo attachments");
        assert!(
            !script
                .sections
                .iter()
                .any(|s| matches!(s, Section::Fonts(_)))
        );

        history.redo(&mut script).expect("redo attachments");
        assert!(
            script
                .sections
                .iter()
                .any(|s| matches!(s, Section::Fonts(r) if r == &fonts_sec))
        );
    }

    #[test]
    fn undo_budget_evicts_oldest_but_never_loses_last_min_steps() {
        let mut script = ScriptFile::new_default();
        script.ensure_events_section_mut().insert_event(
            0,
            AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(100), "init"),
        );
        let mut history = UndoHistory::with_budget(2048, 5);
        for i in 0..12 {
            history.break_coalescing();
            let big = format!("step-{i}-{}", "x".repeat(400));
            let prev = script
                .events_section()
                .unwrap()
                .get_event(0)
                .unwrap()
                .text()
                .to_owned();
            history
                .execute(
                    &mut script,
                    EditCommand::ModifyEventText {
                        index: 0,
                        before: prev,
                        after: big,
                    },
                )
                .unwrap();
        }
        assert_eq!(
            history.undo_len(),
            5,
            "must always retain at least min_steps=5"
        );
        assert!(history.undo(&mut script).unwrap());
        assert_eq!(history.undo_len(), 4);
    }

    #[test]
    fn modify_event_time_matches_modify_event_times_and_roundtrips() {
        let raw = "\
[Script Info]
ScriptType: v4.00+

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Timed
";
        let mut s_single = crate::parse_ass(raw).value;
        let mut s_vec = s_single.clone();
        let ch = EventTimeChange {
            index: 0,
            before_start: AssTime::from_cs(100),
            before_end: AssTime::from_cs(200),
            after_start: AssTime::from_cs(150),
            after_end: AssTime::from_cs(250),
        };
        let mut h_single = UndoHistory::default();
        let mut h_vec = UndoHistory::default();
        h_single
            .execute(&mut s_single, EditCommand::ModifyEventTime(ch))
            .expect("single apply");
        h_vec
            .execute(&mut s_vec, EditCommand::ModifyEventTimes(vec![ch]))
            .expect("vec apply");
        assert_eq!(
            crate::serialize_ass(&s_single),
            crate::serialize_ass(&s_vec)
        );

        assert!(h_single.undo(&mut s_single).expect("single undo"));
        assert!(h_vec.undo(&mut s_vec).expect("vec undo"));
        assert_eq!(
            crate::serialize_ass(&s_single),
            crate::serialize_ass(&s_vec)
        );

        assert!(h_single.redo(&mut s_single).expect("single redo"));
        assert!(h_vec.redo(&mut s_vec).expect("vec redo"));
        assert_eq!(
            crate::serialize_ass(&s_single),
            crate::serialize_ass(&s_vec)
        );

        let bad = EventTimeChange { index: 99, ..ch };
        assert!(matches!(
            EditCommand::ModifyEventTime(bad).apply(&mut s_single),
            Err(AssError::EventIndexOutOfRange(99))
        ));
        assert!(matches!(
            EditCommand::ModifyEventTimes(vec![bad]).apply(&mut s_vec),
            Err(AssError::EventIndexOutOfRange(99))
        ));
    }

    #[test]
    fn structural_edit_invalidates_mixed_line_endings_and_preserves_primary_lf_or_crlf() {
        let mixed_lf = "[Script Info]\nScriptType: v4.00+\r\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,One\n";
        let mut script = crate::parse_ass(mixed_lf).value;
        assert!(script.line_endings.is_some());
        assert_eq!(script.line_ending, crate::model::LineEnding::Lf);

        let mut history = UndoHistory::default();
        history
            .execute(
                &mut script,
                EditCommand::InsertEvent {
                    index: 0,
                    event: AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(50), "Inserted"),
                },
            )
            .expect("insert");
        assert!(script.line_endings.is_none());

        let out = crate::serialize_ass(&script);
        assert!(
            !out.contains("\r\n"),
            "LF-primary script should serialize with uniform LF after structural edit"
        );
        assert!(out.contains("Dialogue: 0,0:00:00.00,0:00:00.50,Default,,0,0,0,,Inserted\n"));
    }

    #[test]
    fn batch_modify_event_text_fast_path_apply_revert_and_error_rollback() {
        let raw = "\
[Script Info]
ScriptType: v4.00+

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Line A
Dialogue: 0,0:00:02.00,0:00:03.00,Default,,0,0,0,,Line B
Dialogue: 0,0:00:03.00,0:00:04.00,Default,,0,0,0,,Line C
";
        let mut script = crate::parse_ass(raw).value;
        let cmd = EditCommand::Batch(vec![
            EditCommand::ModifyEventText {
                index: 0,
                before: "Line A".to_owned(),
                after: "Edited A".to_owned(),
            },
            EditCommand::ModifyEventText {
                index: 2,
                before: "Line C".to_owned(),
                after: "Edited C".to_owned(),
            },
        ]);
        let mut history = UndoHistory::default();
        history.execute(&mut script, cmd).expect("apply batch");
        assert_eq!(
            script
                .events_section()
                .expect("sec")
                .get_event(0)
                .expect("e0")
                .text(),
            "Edited A"
        );
        assert_eq!(
            script
                .events_section()
                .expect("sec")
                .get_event(1)
                .expect("e1")
                .text(),
            "Line B"
        );
        assert_eq!(
            script
                .events_section()
                .expect("sec")
                .get_event(2)
                .expect("e2")
                .text(),
            "Edited C"
        );

        assert!(history.undo(&mut script).expect("undo batch"));
        assert_eq!(
            script
                .events_section()
                .expect("sec")
                .get_event(0)
                .expect("e0")
                .text(),
            "Line A"
        );
        assert_eq!(
            script
                .events_section()
                .expect("sec")
                .get_event(2)
                .expect("e2")
                .text(),
            "Line C"
        );

        let bad_batch = EditCommand::Batch(vec![
            EditCommand::ModifyEventText {
                index: 0,
                before: "Line A".to_owned(),
                after: "Partial".to_owned(),
            },
            EditCommand::ModifyEventText {
                index: 99,
                before: "X".to_owned(),
                after: "Y".to_owned(),
            },
        ]);
        assert!(matches!(
            bad_batch.apply(&mut script),
            Err(AssError::EventIndexOutOfRange(99))
        ));
        assert_eq!(
            script
                .events_section()
                .expect("sec")
                .get_event(0)
                .expect("e0")
                .text(),
            "Line A",
            "failed batch must roll back prior ModifyEventText edits"
        );
    }

    fn event_text(script: &ScriptFile, index: usize) -> &str {
        script
            .events_section()
            .expect("sec")
            .get_event(index)
            .expect("event")
            .text()
    }

    #[test]
    fn batch_text_only_preserves_mixed_line_endings() {
        let mixed_lf = "[Script Info]\nScriptType: v4.00+\r\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Line A\nDialogue: 0,0:00:02.00,0:00:03.00,Default,,0,0,0,,Line B\n";
        let mut script = crate::parse_ass(mixed_lf).value;
        assert!(script.line_endings.is_some());

        let mut history = UndoHistory::default();
        let text_only = EditCommand::Batch(vec![
            EditCommand::ModifyEventText {
                index: 0,
                before: "Line A".to_owned(),
                after: "Edited A".to_owned(),
            },
            EditCommand::ModifyEventText {
                index: 1,
                before: "Line B".to_owned(),
                after: "Edited B".to_owned(),
            },
        ]);
        history.execute(&mut script, text_only).expect("text batch");
        assert!(
            script.line_endings.is_some(),
            "ModifyEventText-only batch must preserve line_endings"
        );
        assert!(history.undo(&mut script).expect("undo text batch"));
        assert!(script.line_endings.is_some());
        assert_eq!(event_text(&script, 0), "Line A");
        assert!(history.redo(&mut script).expect("redo text batch"));
        assert_eq!(event_text(&script, 1), "Edited B");
    }

    #[test]
    fn batch_mixed_commands_and_atomic_rollback() {
        let mixed_lf = "[Script Info]\nScriptType: v4.00+\r\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Line A\nDialogue: 0,0:00:02.00,0:00:03.00,Default,,0,0,0,,Line B\n";
        let mut script = crate::parse_ass(mixed_lf).value;
        let mut history = UndoHistory::default();

        // Failing mixed batch `[ModifyEventText, InsertEvent(out_of_range)]`:
        // leading text change + preserved line_endings must both roll back.
        let bad_forward = EditCommand::Batch(vec![
            EditCommand::ModifyEventText {
                index: 0,
                before: "Line A".to_owned(),
                after: "Transient".to_owned(),
            },
            EditCommand::InsertEvent {
                index: 99,
                event: AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(50), "OutOfRange"),
            },
        ]);
        assert!(matches!(
            bad_forward.apply(&mut script),
            Err(AssError::EventIndexOutOfRange(99))
        ));
        assert!(script.line_endings.is_some());
        assert_eq!(event_text(&script, 0), "Line A");

        // Failing mixed batch on revert `[DeleteEvent(out_of_range), ModifyEventText]`:
        // trailing text revert must be re-applied cleanly and line_endings restored.
        let bad_reverse = EditCommand::Batch(vec![
            EditCommand::DeleteEvent {
                index: 99,
                event: AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(50), "Missing"),
            },
            EditCommand::ModifyEventText {
                index: 0,
                before: "Before".to_owned(),
                after: "Line A".to_owned(),
            },
        ]);
        assert!(matches!(
            bad_reverse.revert(&mut script),
            Err(AssError::EventIndexOutOfRange(99))
        ));
        assert!(script.line_endings.is_some());
        assert_eq!(event_text(&script, 0), "Line A");

        // Valid mixed batch `[ModifyEventText, InsertEvent, ModifyEventText]` round-trips.
        let mixed_ok = EditCommand::Batch(vec![
            EditCommand::ModifyEventText {
                index: 0,
                before: "Line A".to_owned(),
                after: "Mix A".to_owned(),
            },
            EditCommand::InsertEvent {
                index: 1,
                event: AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(50), "Inserted"),
            },
            EditCommand::ModifyEventText {
                index: 2,
                before: "Line B".to_owned(),
                after: "Mix B".to_owned(),
            },
        ]);
        history.execute(&mut script, mixed_ok).expect("mixed ok");
        assert_eq!(script.events_section().expect("sec").event_count(), 3);
        assert_eq!(event_text(&script, 0), "Mix A");
        assert_eq!(event_text(&script, 2), "Mix B");
        assert!(history.undo(&mut script).expect("undo mixed ok"));
        assert_eq!(script.events_section().expect("sec").event_count(), 2);
        assert_eq!(event_text(&script, 0), "Line A");
        assert_eq!(event_text(&script, 1), "Line B");
    }

    #[test]
    fn undo_redo_preserves_fold_extradata_prefix_added_after_edit() {
        let mut script = crate::parse_ass(
            "[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Line A\nDialogue: 0,0:00:02.00,0:00:03.00,Default,,0,0,0,,Line B\n",
        )
        .value;
        let mut history = UndoHistory::default();
        history
            .execute(
                &mut script,
                EditCommand::ModifyEventText {
                    index: 0,
                    before: "Line A".to_owned(),
                    after: "Edited A".to_owned(),
                },
            )
            .expect("edit");

        // Add fold after the edit; event 0 now carries `{=1}` prefix while undo history does not.
        crate::write_folds(
            &mut script,
            &[crate::FoldRange {
                id: 1,
                start: 0,
                end: 1,
                collapsed: false,
            }],
        );
        assert_eq!(event_text(&script, 0), "{=1}Edited A");

        assert!(history.undo(&mut script).expect("undo"));
        assert_eq!(event_text(&script, 0), "{=1}Line A");
        assert_eq!(crate::extract_folds(&script).len(), 1);

        assert!(history.redo(&mut script).expect("redo"));
        assert_eq!(event_text(&script, 0), "{=1}Edited A");
        assert_eq!(crate::extract_folds(&script).len(), 1);

        // Batch ModifyEventText undo/redo also preserves `{=1}`.
        let mut batch_hist = UndoHistory::default();
        batch_hist
            .execute(
                &mut script,
                EditCommand::Batch(vec![EditCommand::ModifyEventText {
                    index: 0,
                    before: "Edited A".to_owned(),
                    after: "Batched A".to_owned(),
                }]),
            )
            .expect("batch");
        assert_eq!(event_text(&script, 0), "{=1}Batched A");
        assert!(batch_hist.undo(&mut script).expect("undo batch"));
        assert_eq!(event_text(&script, 0), "{=1}Edited A");
        assert!(batch_hist.redo(&mut script).expect("redo batch"));
        assert_eq!(event_text(&script, 0), "{=1}Batched A");
    }

    #[test]
    fn fold1_edit_fold2_undo_redo_and_modify_event_preserve_combined_extradata_prefix() {
        let mut script = crate::parse_ass(
            "[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Line A\nDialogue: 0,0:00:02.00,0:00:03.00,Default,,0,0,0,,Line B\n",
        )
        .value;

        // Add fold 1 first so event 0 starts with `{=1}`.
        let fold1 = crate::FoldRange {
            id: 1,
            start: 0,
            end: 1,
            collapsed: false,
        };
        crate::write_folds(&mut script, &[fold1]);
        assert_eq!(event_text(&script, 0), "{=1}Line A");

        let mut history = UndoHistory::default();
        history
            .execute(
                &mut script,
                EditCommand::ModifyEventText {
                    index: 0,
                    before: "{=1}Line A".to_owned(),
                    after: "{=1}Edited A".to_owned(),
                },
            )
            .expect("edit text with fold1");

        // Now add fold 2 on event 0, producing `{=1=2}` prefix.
        let fold2 = crate::FoldRange {
            id: 2,
            start: 0,
            end: 1,
            collapsed: true,
        };
        crate::write_folds(&mut script, &[fold1, fold2]);
        assert_eq!(event_text(&script, 0), "{=1=3}Edited A");

        // Undo/Redo of the earlier ModifyEventText (which recorded `{=1}`) must preserve `{=1=3}`!
        assert!(history.undo(&mut script).expect("undo text"));
        assert_eq!(event_text(&script, 0), "{=1=3}Line A");
        assert!(history.redo(&mut script).expect("redo text"));
        assert_eq!(event_text(&script, 0), "{=1=3}Edited A");

        // EditCommand::ModifyEvent must also preserve live `{=id}` prefixes across Undo/Redo.
        let mut mod_hist = UndoHistory::default();
        let before_ev = script
            .events_section()
            .expect("sec")
            .get_event(0)
            .expect("ev")
            .clone();
        let mut after_ev = before_ev.clone();
        after_ev.set_style("Sign");
        after_ev.set_text("{=1=3}Sign A");
        mod_hist
            .execute(
                &mut script,
                EditCommand::ModifyEvent {
                    index: 0,
                    before: Box::new(before_ev),
                    after: Box::new(after_ev),
                },
            )
            .expect("modify event");
        assert_eq!(event_text(&script, 0), "{=1=3}Sign A");

        // Add fold 3 -> `{=1=3=5}Sign A`, then Undo/Redo ModifyEvent.
        let fold3 = crate::FoldRange {
            id: 3,
            start: 0,
            end: 1,
            collapsed: false,
        };
        crate::write_folds(&mut script, &[fold1, fold2, fold3]);
        assert_eq!(event_text(&script, 0), "{=1=3=5}Sign A");
        assert!(mod_hist.undo(&mut script).expect("undo modify event"));
        assert_eq!(event_text(&script, 0), "{=1=3=5}Edited A");
        assert_eq!(
            script
                .events_section()
                .expect("sec")
                .get_event(0)
                .expect("ev")
                .style(),
            "Default"
        );
        assert!(mod_hist.redo(&mut script).expect("redo modify event"));
        assert_eq!(event_text(&script, 0), "{=1=3=5}Sign A");
        assert_eq!(
            script
                .events_section()
                .expect("sec")
                .get_event(0)
                .expect("ev")
                .style(),
            "Sign"
        );
        assert_eq!(crate::extract_folds(&script).len(), 3);
    }

    #[test]
    fn build_attach_many_command_coalesces_multiple_fonts_and_undoes_cleanly() {
        let mut script = ScriptFile::new_default();
        let mut history = UndoHistory::default();

        let fonts = vec![
            ("Alpha.ttf".to_owned(), b"alpha-font-bytes".to_vec()),
            ("Beta.ttf".to_owned(), b"beta-font-bytes-0123".to_vec()),
            ("Gamma.ttf".to_owned(), b"gamma-font-bytes-456789".to_vec()),
        ];
        let cmd = build_attach_many_command(&script, &fonts);
        assert!(matches!(cmd, EditCommand::ReplaceAttachments { .. }));
        history.execute(&mut script, cmd).expect("attach 3 fonts");

        let headers: Vec<&str> = script
            .sections
            .iter()
            .find_map(|s| match s {
                Section::Fonts(raw) => Some(
                    raw.lines
                        .iter()
                        .filter(|l| l.starts_with("fontname: "))
                        .map(String::as_str)
                        .collect::<Vec<_>>(),
                ),
                _ => None,
            })
            .expect("fonts section exists");
        assert_eq!(
            headers,
            vec![
                "fontname: Alpha.ttf",
                "fontname: Beta.ttf",
                "fontname: Gamma.ttf"
            ]
        );

        // Attaching another font while updating Beta.ttf preserves Alpha/Gamma and keeps 1 Beta entry.
        let cmd2 = build_attach_many_command(
            &script,
            &[("Beta.ttf", &b"beta-v2"[..]), ("Delta.otf", &b"delta"[..])],
        );
        history.execute(&mut script, cmd2).expect("attach batch 2");
        let headers2: Vec<&str> = script
            .sections
            .iter()
            .find_map(|s| match s {
                Section::Fonts(raw) => Some(
                    raw.lines
                        .iter()
                        .filter(|l| l.starts_with("fontname: "))
                        .map(String::as_str)
                        .collect::<Vec<_>>(),
                ),
                _ => None,
            })
            .expect("fonts section exists");
        assert_eq!(
            headers2,
            vec![
                "fontname: Alpha.ttf",
                "fontname: Gamma.ttf",
                "fontname: Beta.ttf",
                "fontname: Delta.otf",
            ]
        );

        assert!(history.undo(&mut script).expect("undo batch 2"));
        assert!(history.undo(&mut script).expect("undo batch 1"));
        assert!(
            !script
                .sections
                .iter()
                .any(|s| matches!(s, Section::Fonts(_)))
        );
        assert!(history.redo(&mut script).expect("redo batch 1"));
        assert!(
            script
                .sections
                .iter()
                .any(|s| matches!(s, Section::Fonts(_)))
        );
    }

    #[test]
    fn insert_events_batch_roundtrips_and_validates_indices() {
        let mut script = crate::parse_ass(
            "[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n; top comment\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Orig 0\nDialogue: 0,0:00:02.00,0:00:03.00,Default,,0,0,0,,Orig 1\n",
        )
        .value;
        let mut history = UndoHistory::default();

        let ins = vec![
            (
                1,
                AssEvent::dialogue(AssTime::from_cs(120), AssTime::from_cs(150), "Inserted A"),
            ),
            (
                3,
                AssEvent::dialogue(AssTime::from_cs(220), AssTime::from_cs(250), "Inserted B"),
            ),
        ];
        history
            .execute(&mut script, EditCommand::InsertEvents(ins))
            .expect("batch insert");
        let texts: Vec<&str> = script.events().map(AssEvent::text).collect();
        assert_eq!(texts, vec!["Orig 0", "Inserted A", "Orig 1", "Inserted B"]);

        assert!(history.undo(&mut script).expect("undo batch insert"));
        let undone: Vec<&str> = script.events().map(AssEvent::text).collect();
        assert_eq!(undone, vec!["Orig 0", "Orig 1"]);

        assert!(history.redo(&mut script).expect("redo batch insert"));
        let redone: Vec<&str> = script.events().map(AssEvent::text).collect();
        assert_eq!(redone, vec!["Orig 0", "Inserted A", "Orig 1", "Inserted B"]);

        // Out-of-order indices must error cleanly.
        let bad = EditCommand::InsertEvents(vec![
            (
                2,
                AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(10), "X"),
            ),
            (
                1,
                AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(10), "Y"),
            ),
        ]);
        assert!(bad.apply(&mut script).is_err());
    }

    #[test]
    fn has_extradata_prefix_flag_and_undo_redo_preservation() {
        use crate::model::{HAS_EXTRADATA_PREFIX, extradata_prefix_flag};

        let assert_flag_matches = |ev: &AssEvent| {
            assert_eq!(
                ev.clean_flags & HAS_EXTRADATA_PREFIX,
                extradata_prefix_flag(ev.text()),
                "stale HAS_EXTRADATA_PREFIX for text {:?}",
                ev.text()
            );
        };

        let mut ev = AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(100), "{=1}Hi");
        assert_ne!(ev.clean_flags & HAS_EXTRADATA_PREFIX, 0);
        assert_flag_matches(&ev);

        ev.set_text("Plain");
        assert_eq!(ev.clean_flags & HAS_EXTRADATA_PREFIX, 0);
        ev.set_text("{=2}Again");
        assert_ne!(ev.clean_flags & HAS_EXTRADATA_PREFIX, 0);
        ev.set_text_str("Plain2");
        assert_eq!(ev.clean_flags & HAS_EXTRADATA_PREFIX, 0);
        ev.set_text_str("{=3}Fast");
        assert_ne!(ev.clean_flags & HAS_EXTRADATA_PREFIX, 0);

        let cloned_style = ev.clone_with_edits(Some("Alt"), None);
        assert_ne!(cloned_style.clean_flags & HAS_EXTRADATA_PREFIX, 0);
        let cloned_plain = ev.clone_with_edits(None, Some("Cleared".to_string()));
        assert_eq!(cloned_plain.clean_flags & HAS_EXTRADATA_PREFIX, 0);
        let cloned_extra = ev.clone_with_edits(Some("Alt"), Some("{=4}New".to_string()));
        assert_ne!(cloned_extra.clean_flags & HAS_EXTRADATA_PREFIX, 0);

        let fx_extra = AssEvent::dialogue_fx(
            0,
            AssTime::ZERO,
            AssTime::from_cs(50),
            "Default",
            "",
            0,
            0,
            0,
            "{=5}Fx".to_string(),
        );
        assert_ne!(fx_extra.clean_flags & HAS_EXTRADATA_PREFIX, 0);
        let fx_plain = AssEvent::dialogue_fx(
            0,
            AssTime::ZERO,
            AssTime::from_cs(50),
            "Default",
            "",
            0,
            0,
            0,
            "Fx".to_string(),
        );
        assert_eq!(fx_plain.clean_flags & HAS_EXTRADATA_PREFIX, 0);

        // Parse canonical, default-format, and custom-format ASS, plus SRT.
        let ass_src = "\
[Script Info]
Title: Test

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,{=10}Canonical
Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Plain
";
        let canon = crate::parse_ass(ass_src).value;
        for event in canon.events() {
            assert_flag_matches(event);
        }
        assert_ne!(
            canon.events().next().expect("ev0").clean_flags & HAS_EXTRADATA_PREFIX,
            0
        );

        let no_fmt = "[Events]\nDialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,{=11}NoFmt\n";
        let def_parsed = crate::parse_ass(no_fmt).value;
        let def_ev = def_parsed.events().next().expect("no_fmt ev");
        assert_ne!(def_ev.clean_flags & HAS_EXTRADATA_PREFIX, 0);
        assert_flag_matches(def_ev);

        let custom_fmt =
            "[Events]\nFormat: Text, Start, End\nDialogue: {=12}Custom,0:00:00.00,0:00:01.00\n";
        let cust_parsed = crate::parse_ass(custom_fmt).value;
        let cust_ev = cust_parsed.events().next().expect("custom ev");
        assert_ne!(cust_ev.clean_flags & HAS_EXTRADATA_PREFIX, 0);
        assert_flag_matches(cust_ev);

        let srt_src = "1\n00:00:00,000 --> 00:00:01,000\n{=13}SrtLine\n\n2\n00:00:01,000 --> 00:00:02,000\nPlainSrt\n";
        let srt_parsed = crate::parse_srt(srt_src).value;
        for event in srt_parsed.events() {
            assert_flag_matches(event);
        }
    }

    #[test]
    fn undo_redo_preserves_extradata_via_prefix_flag() {
        let ass_src = "\
[Script Info]
Title: Test

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,{=10}Canonical
Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Plain
";
        let mut script = crate::parse_ass(ass_src).value;
        let mut history = UndoHistory::default();
        history
            .execute(
                &mut script,
                EditCommand::ModifyEventText {
                    index: 0,
                    before: "{=10}Canonical".to_string(),
                    after: "Edited".to_string(),
                },
            )
            .expect("edit extradata line");
        assert_eq!(script.events().next().expect("ev0").text(), "{=10}Edited");
        assert!(history.undo(&mut script).expect("undo"));
        assert_eq!(
            script.events().next().expect("ev0").text(),
            "{=10}Canonical"
        );
        assert!(history.redo(&mut script).expect("redo"));
        assert_eq!(script.events().next().expect("ev0").text(), "{=10}Edited");

        history
            .execute(
                &mut script,
                EditCommand::ModifyEventText {
                    index: 1,
                    before: "Plain".to_string(),
                    after: "PlainEdited".to_string(),
                },
            )
            .expect("edit plain line");
        // Coalesced edit introduces `{=99}` onto an initially plain line, updating cached prefix flags.
        history
            .execute(
                &mut script,
                EditCommand::ModifyEventText {
                    index: 1,
                    before: "PlainEdited".to_string(),
                    after: "{=99}Coalesced".to_string(),
                },
            )
            .expect("coalesce extradata prefix");
        let ev1 = script.events().nth(1).expect("ev1");
        assert_eq!(ev1.text(), "{=99}Coalesced");
        assert_ne!(ev1.clean_flags & crate::model::HAS_EXTRADATA_PREFIX, 0);
        assert!(history.undo(&mut script).expect("undo coalesced"));
        let ev1_undone = script.events().nth(1).expect("ev1 undone");
        assert_eq!(ev1_undone.text(), "{=99}Plain");
        assert_ne!(
            ev1_undone.clean_flags & crate::model::HAS_EXTRADATA_PREFIX,
            0
        );
        assert!(history.redo(&mut script).expect("redo coalesced"));
        assert_eq!(
            script.events().nth(1).expect("ev1 redone").text(),
            "{=99}Coalesced"
        );

        // Keep EditCommand stack size bounded (`SyncFolds` should not bloat it beyond ~200B).
        assert!(
            std::mem::size_of::<EditCommand>() <= 256,
            "EditCommand grew unexpectedly: {}",
            std::mem::size_of::<EditCommand>()
        );
    }
}
