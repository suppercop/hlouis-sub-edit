//! Join and Split Lines tools matching Aegisub 3.5.1 semantics.
//!
//! Reference behaviour (Aegisub 3.5.1 manual — Join / Split Lines):
//! - **Join**:
//!   - `Concatenate`: combines texts with a separator (typically `" "` or `r"\N"`), span = `min(start)..max(end)`.
//!   - `KeepFirst`: keeps only the first line's text, span = `min(start)..max(end)`.
//!   - `AsKaraoke`: prefixes each line's text with `{\k<dur_cs>}` (and inserts a silent `{\k<gap>}`
//!     if there is a positive gap between consecutive lines), span = `min(start)..max(end)`.
//! - **Split**:
//!   - `AtCursor(byte_pos)`: splits at a UTF-8 char boundary in `Text`, dividing duration proportionally
//!     by visible character count (or 50/50 if both sides have 0 visible characters).
//!   - `ByHardNewline`: splits on `\N` segments, distributing duration proportionally by visible chars.
//!   - `ByKaraoke`: splits at each `\k`/`\kf`/`\K`/`\ko`/`\kt` syllable using exact syllable centisecond timings.
//!   - `PreserveTimes(byte_pos)`: splits at a UTF-8 char boundary in `Text`, keeping the original `start..end` on both halves.
//!   - `AtTime(time)`: splits a line at `time` (when `start < time < end`) into `start..time` and `time..end` with the same text.

use crate::karaoke::{KaraokeSyllable, parse_karaoke_syllables};
use crate::{ToolsError, scan_override_block_fast, skip_override_block_tracking_drawing};
use ass_core::{
    AssEvent, AssTime, EditCommand, EventEntry, KaraokeKind, RawOverrideItem, ScriptFile,
    parse_karaoke_tag,
};
use std::collections::BTreeSet;

/// Strategy for [`join_lines`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JoinMode {
    /// Concatenate line texts separated by `separator` (e.g. `" "` or `r"\N"`).
    Concatenate { separator: String },
    /// Keep only the first selected line's text while expanding its timing to cover all joined lines.
    KeepFirst,
    /// Join as karaoke syllables using each line's duration in centiseconds (`{\k<dur>}`).
    AsKaraoke,
}

/// Strategy for [`split_line`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SplitMode {
    /// Split at the given byte offset inside `Text` (snapped down to a UTF-8 char boundary).
    AtCursor(usize),
    /// Split on `\N` hard line breaks.
    ByHardNewline,
    /// Split into one line per karaoke syllable (`\k`, `\kf`, `\K`, `\ko`, `\kt`).
    ByKaraoke,
    /// Split at the given byte offset inside `Text`, preserving the original `start..end` on both halves.
    PreserveTimes(usize),
    /// Split at a timestamp `t` (when `start < t < end`), duplicating text across `start..t` and `t..end`.
    AtTime(AssTime),
}

#[inline]
fn push_k_tag(out: &mut String, mut cs: u32) {
    let mut buf = [0u8; 16];
    buf[0] = b'{';
    buf[1] = b'\\';
    buf[2] = b'k';
    if cs < 10 {
        #[allow(clippy::cast_possible_truncation)]
        {
            buf[3] = b'0' + cs as u8;
        }
        buf[4] = b'}';
        if let Ok(s) = std::str::from_utf8(&buf[..5]) {
            out.push_str(s);
        }
        return;
    }
    let mut tmp = [0u8; 10];
    let mut tpos = tmp.len();
    while cs > 0 {
        tpos -= 1;
        #[allow(clippy::cast_possible_truncation)]
        {
            tmp[tpos] = b'0' + (cs % 10) as u8;
        }
        cs /= 10;
    }
    let dlen = tmp.len() - tpos;
    buf[3..3 + dlen].copy_from_slice(&tmp[tpos..]);
    buf[3 + dlen] = b'}';
    if let Ok(s) = std::str::from_utf8(&buf[..4 + dlen]) {
        out.push_str(s);
    }
}

#[derive(Clone, Copy)]
struct KaraokeBodyScan {
    has_duration_karaoke: bool,
    has_text_before_first_karaoke: bool,
    karaoke_end_cs: u32,
}

#[inline]
fn scan_karaoke_body(text: &str) -> KaraokeBodyScan {
    let bytes = text.as_bytes();
    let Some(first_brace) = bytes.iter().position(|&b| b == b'{') else {
        return KaraokeBodyScan {
            has_duration_karaoke: false,
            has_text_before_first_karaoke: false,
            karaoke_end_cs: 0,
        };
    };
    let mut saw_any_karaoke = false;
    let mut has_duration_karaoke = false;
    let mut has_text_before_first_karaoke = first_brace > 0;
    let mut local_cursor_cs = 0u32;
    let mut i = first_brace;
    while i < bytes.len() {
        if bytes[i] == b'{' {
            let start = i + 1;
            let (next, _) = scan_override_block_fast(text, start, |item| {
                if let RawOverrideItem::Tag { name, raw_args } = item
                    && let Some((kind, val)) = parse_karaoke_tag(name, raw_args)
                {
                    saw_any_karaoke = true;
                    let val_cs = u32::try_from(val.max(0)).unwrap_or(u32::MAX);
                    if kind == KaraokeKind::Kt {
                        local_cursor_cs = val_cs;
                    } else {
                        has_duration_karaoke = true;
                        local_cursor_cs = local_cursor_cs.saturating_add(val_cs);
                    }
                }
            });
            i = next;
        } else {
            if !saw_any_karaoke {
                has_text_before_first_karaoke = true;
            }
            match text[i + 1..].find('{') {
                Some(rel) => i = i + 1 + rel,
                None => break,
            }
        }
    }
    KaraokeBodyScan {
        has_duration_karaoke,
        has_text_before_first_karaoke,
        karaoke_end_cs: local_cursor_cs,
    }
}

#[inline]
fn push_karaoke_event(out: &mut String, prev_end: &mut AssTime, ev: &AssEvent) {
    if ev.start() > *prev_end {
        let gap = ev.start().as_cs().saturating_sub(prev_end.as_cs());
        if gap > 0 {
            push_k_tag(out, gap);
        }
        *prev_end = ev.start();
    }
    let t = ev.text();
    let plen = ass_core::extradata::event_extradata_prefix_len(t);
    let body = &t[plen..];
    let scan = scan_karaoke_body(body);
    if scan.has_duration_karaoke {
        if scan.has_text_before_first_karaoke {
            out.push_str(r"{\k0}");
        }
        out.push_str(body);
        *prev_end = prev_end.saturating_add_cs(scan.karaoke_end_cs);
    } else {
        let dur = ev.end().as_cs().saturating_sub(prev_end.as_cs());
        push_k_tag(out, dur);
        out.push_str(body);
        if ev.end() > *prev_end {
            *prev_end = ev.end();
        }
    }
}

/// Joins the selected logical event indices into a single event at the lowest selected index,
/// deleting the remaining selected events in one bulk `O(N)` [`EditCommand::DeleteEvents`].
///
/// # Errors
/// Returns [`ToolsError`] if fewer than two lines are selected or an index is out of range.
#[allow(clippy::too_many_lines)]
pub fn join_lines(
    script: &ScriptFile,
    selected: &BTreeSet<usize>,
    mode: &JoinMode,
) -> Result<EditCommand, ToolsError> {
    if selected.len() < 2 {
        return Err(ToolsError::InsufficientLines);
    }
    let Some(events_sec) = script.events_section() else {
        return Err(ToolsError::InsufficientLines);
    };

    let entries = events_sec.entries();
    let all_events_only = entries.len() == events_sec.event_count();
    let get_ev = |idx: usize| -> Result<&AssEvent, ToolsError> {
        if all_events_only {
            if let Some(EventEntry::Event(ev)) = entries.get(idx) {
                return Ok(ev);
            }
            return Err(ToolsError::InvalidEventIndex(idx));
        }
        events_sec
            .get_event(idx)
            .ok_or(ToolsError::InvalidEventIndex(idx))
    };

    let first_idx = *selected
        .iter()
        .next()
        .ok_or(ToolsError::InsufficientLines)?;
    let first = get_ev(first_idx)?;
    let mut min_start = first.start();
    let mut max_end = first.end();
    let mut total_text_len = first.text().len();

    // Collect deletions in strictly-ascending index order so `DeleteEvents` executes/reverts in O(N).
    let mut deleted: Vec<(usize, AssEvent)> = Vec::with_capacity(selected.len() - 1);
    if all_events_only {
        for &idx in selected.iter().skip(1) {
            let Some(EventEntry::Event(ev)) = entries.get(idx) else {
                return Err(ToolsError::InvalidEventIndex(idx));
            };
            min_start = min_start.min(ev.start());
            max_end = max_end.max(ev.end());
            total_text_len = total_text_len.saturating_add(ev.text().len());
            deleted.push((idx, ev.clone()));
        }
    } else {
        for &idx in selected.iter().skip(1) {
            let ev = events_sec
                .get_event(idx)
                .ok_or(ToolsError::InvalidEventIndex(idx))?;
            min_start = min_start.min(ev.start());
            max_end = max_end.max(ev.end());
            total_text_len = total_text_len.saturating_add(ev.text().len());
            deleted.push((idx, ev.clone()));
        }
    }

    let first_raw = first.text();
    let first_prefix_len = ass_core::extradata::event_extradata_prefix_len(first_raw);
    let first_prefix = &first_raw[..first_prefix_len];
    let first_body = &first_raw[first_prefix_len..];

    let joined_text = match mode {
        JoinMode::KeepFirst => first_raw.to_owned(),
        JoinMode::Concatenate { separator } => {
            let total_len = total_text_len.saturating_add(
                separator
                    .len()
                    .saturating_mul(selected.len().saturating_sub(1)),
            );
            let mut out = String::with_capacity(total_len);
            out.push_str(first_prefix);
            out.push_str(first_body);
            for (_, ev) in &deleted {
                let t = ev.text();
                let plen = ass_core::extradata::event_extradata_prefix_len(t);
                out.push_str(separator);
                out.push_str(&t[plen..]);
            }
            out
        }
        JoinMode::AsKaraoke => {
            let mut already_sorted = true;
            let mut prev_key = (first.start(), first.end());
            for (_, ev) in &deleted {
                let k = (ev.start(), ev.end());
                if k < prev_key {
                    already_sorted = false;
                    break;
                }
                prev_key = k;
            }

            let mut out = String::with_capacity(total_text_len + selected.len() * 10);
            out.push_str(first_prefix);
            let mut prev_end = min_start;
            if already_sorted {
                push_karaoke_event(&mut out, &mut prev_end, first);
                for (_, ev) in &deleted {
                    push_karaoke_event(&mut out, &mut prev_end, ev);
                }
            } else {
                let mut ordered: Vec<(usize, &AssEvent)> = Vec::with_capacity(selected.len());
                ordered.push((first_idx, first));
                for &(idx, ref ev) in &deleted {
                    ordered.push((idx, ev));
                }
                ordered.sort_by_key(|&(idx, ev)| (ev.start(), ev.end(), idx));
                for (_, ev) in ordered {
                    push_karaoke_event(&mut out, &mut prev_end, ev);
                }
            }
            out
        }
    };

    let mut after = first.clone();
    after.set_start(min_start);
    after.set_end(max_end);
    after.set_text(joined_text);

    let cmds = vec![
        EditCommand::ModifyEvent {
            index: first_idx,
            before: Box::new(first.clone()),
            after: Box::new(after),
        },
        EditCommand::DeleteEvents(deleted),
    ];

    Ok(EditCommand::Batch(cmds))
}

/// Splits every selected line containing karaoke syllables (`\k`, `\kf`, `\K`, `\ko`, `\kt`)
/// into separate timed dialogue lines inside one atomic `O(N)` [`EditCommand::Batch`] using
/// [`EditCommand::InsertEvents`]. Lines without 2+ karaoke pieces are skipped.
///
/// # Errors
/// Returns [`ToolsError`] if any selected index is out of range.
pub fn split_selected_by_karaoke(
    script: &ScriptFile,
    selected: &BTreeSet<usize>,
) -> Result<EditCommand, ToolsError> {
    let Some(events_sec) = script.events_section() else {
        if let Some(&first_bad) = selected.iter().next() {
            return Err(ToolsError::InvalidEventIndex(first_bad));
        }
        return Ok(EditCommand::Batch(Vec::new()));
    };

    let mut modify_cmds: Vec<EditCommand> = Vec::new();
    let mut inserts: Vec<(usize, AssEvent)> = Vec::new();
    let mut added_before = 0usize;

    for &idx in selected {
        let ev = events_sec
            .get_event(idx)
            .ok_or(ToolsError::InvalidEventIndex(idx))?;
        let pieces = split_by_karaoke(ev);
        if pieces.len() < 2 {
            continue;
        }
        let mut iter = pieces.into_iter();
        if let Some((start0, end0, text0)) = iter.next() {
            let mut first_after = ev.clone();
            first_after.set_start(start0);
            first_after.set_end(end0);
            first_after.set_text(text0);
            modify_cmds.push(EditCommand::ModifyEvent {
                index: idx,
                before: Box::new(ev.clone()),
                after: Box::new(first_after),
            });
        }
        let n_inserts = iter.len();
        for (offset, (start, end, text)) in iter.enumerate() {
            let mut next_ev = ev.clone_with_new_id();
            next_ev.set_start(start);
            next_ev.set_end(end);
            next_ev.set_text(text);
            inserts.push((idx + added_before + offset + 1, next_ev));
        }
        added_before += n_inserts;
    }

    if modify_cmds.is_empty() {
        return Ok(EditCommand::Batch(Vec::new()));
    }
    if !inserts.is_empty() {
        modify_cmds.push(EditCommand::InsertEvents(inserts));
    }
    Ok(EditCommand::Batch(modify_cmds))
}

/// Splits the event at `index` according to `mode`, returning one atomic [`EditCommand::Batch`].
/// If the line cannot be split into 2+ pieces (e.g. no `\N` or no karaoke tags), returns an empty batch.
///
/// # Errors
/// Returns [`ToolsError`] if `index` is out of range or the line cannot be split in `mode`.
pub fn split_line(
    script: &ScriptFile,
    index: usize,
    mode: SplitMode,
) -> Result<EditCommand, ToolsError> {
    let ev = script
        .events_section()
        .and_then(|sec| sec.get_event(index))
        .ok_or(ToolsError::InvalidEventIndex(index))?;

    let pieces: Vec<(AssTime, AssTime, String)> = match mode {
        SplitMode::AtCursor(byte_pos) => split_at_cursor(ev, byte_pos),
        SplitMode::ByHardNewline => split_by_hard_newline(ev),
        SplitMode::ByKaraoke => split_by_karaoke(ev),
        SplitMode::PreserveTimes(byte_pos) => split_at_cursor_preserve(ev, byte_pos),
        SplitMode::AtTime(time) => split_at_time(ev, time),
    };

    if pieces.len() < 2 {
        return Ok(EditCommand::Batch(Vec::new()));
    }

    let mut cmds = Vec::with_capacity(pieces.len());
    let mut iter = pieces.into_iter();
    if let Some((start0, end0, text0)) = iter.next() {
        let mut first_after = ev.clone();
        first_after.set_start(start0);
        first_after.set_end(end0);
        first_after.set_text(text0);

        cmds.push(EditCommand::ModifyEvent {
            index,
            before: Box::new(ev.clone()),
            after: Box::new(first_after),
        });
    }

    for (offset, (start, end, text)) in iter.enumerate() {
        let mut next_ev = ev.clone_with_new_id();
        next_ev.set_start(start);
        next_ev.set_end(end);
        next_ev.set_text(text);
        cmds.push(EditCommand::InsertEvent {
            index: index + offset + 1,
            event: next_ev,
        });
    }

    Ok(EditCommand::Batch(cmds))
}

fn split_text_at_cursor(text: &str, byte_pos: usize) -> Option<(String, String)> {
    let prefix_len = ass_core::extradata::event_extradata_prefix_len(text);
    let prefix = &text[..prefix_len];
    let body = &text[prefix_len..];
    let mut split_idx = byte_pos.saturating_sub(prefix_len).min(body.len());
    while split_idx > 0 && !body.is_char_boundary(split_idx) {
        split_idx -= 1;
    }

    // Never slice inside an `{...}` override block.
    let bytes = body.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() && i < split_idx {
        if bytes[i] == b'{' {
            let close = body[i + 1..]
                .find('}')
                .map_or(bytes.len(), |rel| i + 1 + rel);
            if split_idx > i && split_idx <= close {
                split_idx = if i > 0 {
                    i
                } else if close < bytes.len() {
                    close + 1
                } else {
                    0
                };
                break;
            }
            i = if close < bytes.len() {
                close + 1
            } else {
                bytes.len()
            };
        } else {
            i = body[i..].find('{').map_or(bytes.len(), |rel| i + rel);
        }
    }

    if split_idx == 0 || split_idx >= body.len() {
        return None;
    }
    let mut left = String::with_capacity(prefix_len + split_idx);
    left.push_str(prefix);
    left.push_str(&body[..split_idx]);
    Some((left, body[split_idx..].to_owned()))
}

fn split_at_cursor(ev: &AssEvent, byte_pos: usize) -> Vec<(AssTime, AssTime, String)> {
    let Some((left, right)) = split_text_at_cursor(ev.text(), byte_pos) else {
        return Vec::new();
    };
    distribute_times_proportionally(ev.start(), ev.end(), vec![left, right])
}

fn split_at_cursor_preserve(ev: &AssEvent, byte_pos: usize) -> Vec<(AssTime, AssTime, String)> {
    let Some((left, right)) = split_text_at_cursor(ev.text(), byte_pos) else {
        return Vec::new();
    };
    vec![(ev.start(), ev.end(), left), (ev.start(), ev.end(), right)]
}

fn split_at_time(ev: &AssEvent, time: AssTime) -> Vec<(AssTime, AssTime, String)> {
    if time <= ev.start() || time >= ev.end() {
        return Vec::new();
    }
    let text = ev.text();
    let plen = ass_core::extradata::event_extradata_prefix_len(text);
    vec![
        (ev.start(), time, text.to_owned()),
        (time, ev.end(), text[plen..].to_owned()),
    ]
}

fn split_by_hard_newline(ev: &AssEvent) -> Vec<(AssTime, AssTime, String)> {
    let text = ev.text();
    let Some(first_nl) = text.find(r"\N") else {
        return Vec::new();
    };

    let bytes = text.as_bytes();
    let len = bytes.len();
    if !bytes.contains(&b'{') {
        let mut texts = Vec::with_capacity(4);
        texts.push(text[..first_nl].to_owned());
        let mut seg_start = first_nl + 2;
        while let Some(rel) = text[seg_start..].find(r"\N") {
            let nl_pos = seg_start + rel;
            texts.push(text[seg_start..nl_pos].to_owned());
            seg_start = nl_pos + 2;
        }
        texts.push(text[seg_start..].to_owned());
        return distribute_times_proportionally(ev.start(), ev.end(), texts);
    }

    let mut texts: Vec<String> = Vec::with_capacity(4);
    let mut seg = String::new();
    let mut drawing_level = 0u32;
    let mut i = 0usize;

    while i < len {
        if bytes[i] == b'{' {
            let next = skip_override_block_tracking_drawing(text, bytes, i, &mut drawing_level);
            seg.push_str(&text[i..next]);
            i = next;
        } else {
            let next_brace = text[i..].find('{').map_or(len, |rel| i + rel);
            if drawing_level == 0 {
                let mut seg_start = i;
                while let Some(rel) = text[seg_start..next_brace].find(r"\N") {
                    let nl_pos = seg_start + rel;
                    seg.push_str(&text[seg_start..nl_pos]);
                    texts.push(std::mem::take(&mut seg));
                    seg_start = nl_pos + 2;
                }
                seg.push_str(&text[seg_start..next_brace]);
            } else {
                seg.push_str(&text[i..next_brace]);
            }
            i = next_brace;
        }
    }
    texts.push(seg);

    if texts.len() < 2 {
        return Vec::new();
    }
    distribute_times_proportionally(ev.start(), ev.end(), texts)
}

fn format_syllable_split_text(leading_tags: &mut String, syl: KaraokeSyllable) -> String {
    if !syl.has_inline_tags() && leading_tags.is_empty() && syl.tags.is_empty() {
        return syl.text;
    }
    let mut t = String::with_capacity(
        leading_tags.len() + syl.tags.len() + syl.text.len() + syl.inline_tags_byte_len(),
    );
    if !leading_tags.is_empty() {
        t.push_str(leading_tags);
        leading_tags.clear();
    }
    t.push_str(&syl.tags);
    if syl.has_inline_tags() {
        syl.write_text_into(&mut t);
    } else {
        t.push_str(&syl.text);
    }
    t
}

fn split_by_karaoke(ev: &AssEvent) -> Vec<(AssTime, AssTime, String)> {
    let syllables = parse_karaoke_syllables(ev.text());
    let has_karaoke = syllables.iter().any(|s| s.kind.is_some());
    if !has_karaoke {
        return Vec::new();
    }

    let mut leading_tags = String::new();
    let mut items = Vec::with_capacity(syllables.len());
    for (idx, syl) in syllables.into_iter().enumerate() {
        if idx == 0 && syl.kind.is_none() && syl.text.is_empty() && !syl.tags.is_empty() {
            leading_tags = syl.tags;
            continue;
        }
        let kind = syl.kind;
        let dur_cs = syl.duration_cs;
        let has_content = !syl.text.is_empty() || syl.has_inline_tags();
        let text = format_syllable_split_text(&mut leading_tags, syl);
        items.push((kind, dur_cs, has_content, text));
    }

    if items.len() < 2 {
        return Vec::new();
    }

    let mut out = Vec::with_capacity(items.len());
    let mut cursor = ev.start();
    let mut carry_tags = String::new();
    let len = items.len();
    for i in 0..len {
        let kind = items[i].0;
        let dur_cs = items[i].1;
        let has_content = items[i].2;
        let mut text = std::mem::take(&mut items[i].3);
        // An empty-text `\kt<N>` before another syllable (e.g. `{\an8}{\kt100\k20}a` or
        // `{\b1\kt100\k20}b` or `{\kt100}{\kt150}b`) only repositions the cursor and carries
        // its leading tags forward instead of emitting a phantom 0ms/empty row.
        if kind == Some(KaraokeKind::Kt) && !has_content && i + 1 < len {
            if !text.is_empty() {
                carry_tags.push_str(&text);
            }
            cursor = ev.start().saturating_add_cs(dur_cs).min(ev.end());
            continue;
        }
        if !carry_tags.is_empty() {
            carry_tags.push_str(&text);
            text = std::mem::take(&mut carry_tags);
        }
        if kind == Some(KaraokeKind::Kt) {
            let s = ev.start().saturating_add_cs(dur_cs).min(ev.end());
            if let Some(&(next_kind, next_dur, _, _)) = items.get(i + 1) {
                if next_kind == Some(KaraokeKind::Kt) {
                    let e = ev.start().saturating_add_cs(next_dur).min(ev.end()).max(s);
                    out.push((s, e, text));
                    cursor = e;
                } else if text.is_empty() {
                    // `\kt<N>` before `\k<M>` only repositions the cursor to `ev.start() + N`.
                    cursor = s;
                } else {
                    // `\kt<N>` has zero intrinsic duration before a `\k` tag; do not double-count `next_dur`.
                    out.push((s, s, text));
                    cursor = s;
                }
            } else {
                let e = ev.end().max(s);
                out.push((s, e, text));
                cursor = e;
            }
        } else {
            let s = cursor;
            let e = s.saturating_add_cs(dur_cs).min(ev.end().max(s));
            out.push((s, e, text));
            cursor = e;
        }
    }
    if out.len() < 2 {
        return Vec::new();
    }
    let has_kt = items.iter().any(|it| it.0 == Some(KaraokeKind::Kt));
    if !has_kt
        && let Some(last) = out.last_mut()
        && last.1 < ev.end()
        && ev.end() >= last.0
    {
        last.1 = ev.end();
    }
    out
}

fn distribute_times_proportionally(
    start: AssTime,
    end: AssTime,
    texts: Vec<String>,
) -> Vec<(AssTime, AssTime, String)> {
    let total_cs = end.as_cs().saturating_sub(start.as_cs());
    let count = texts.len();
    let mut stack_weights = [0u64; 16];
    let mut heap_weights: Vec<u64> = Vec::new();
    let weights: &[u64] = if count <= stack_weights.len() {
        for (slot, t) in stack_weights.iter_mut().zip(texts.iter()) {
            *slot = visible_chars_len(t) as u64;
        }
        &stack_weights[..count]
    } else {
        heap_weights.reserve_exact(count);
        for t in &texts {
            heap_weights.push(visible_chars_len(t) as u64);
        }
        &heap_weights
    };
    let total_weight: u64 = weights.iter().sum();

    let mut out = Vec::with_capacity(count);
    let mut cursor = start;
    let mut acc_weight = 0u64;

    for (i, text) in texts.into_iter().enumerate() {
        let piece_end = if i + 1 == count {
            end
        } else if let Some(offset_u64) = {
            acc_weight += weights[i];
            (u64::from(total_cs) * acc_weight + total_weight / 2).checked_div(total_weight)
        } {
            let offset = u32::try_from(offset_u64).unwrap_or(total_cs);
            start.saturating_add_cs(offset)
        } else {
            let c = u64::try_from(count).unwrap_or(1);
            let offset_u64 = (u64::from(total_cs) * u64::try_from(i + 1).unwrap_or(1) + c / 2) / c;
            let offset = u32::try_from(offset_u64).unwrap_or(total_cs);
            start.saturating_add_cs(offset)
        };
        out.push((cursor, piece_end, text));
        cursor = piece_end;
    }
    out
}

fn visible_chars_len(text: &str) -> usize {
    let bytes = text.as_bytes();
    let len = bytes.len();
    if !bytes.iter().any(|&b| b == b'{' || b == b'\\' || b >= 0x80) {
        return len;
    }
    let mut count = 0usize;
    let mut drawing_level = 0u32;
    let mut i = 0usize;

    while i < len {
        if bytes[i] == b'{' {
            i = skip_override_block_tracking_drawing(text, bytes, i, &mut drawing_level);
        } else {
            let next_brace = text[i..].find('{').map_or(len, |rel| i + rel);
            if drawing_level == 0 {
                let mut j = i;
                while j < next_brace {
                    if bytes[j] == b'\\'
                        && j + 1 < next_brace
                        && matches!(bytes[j + 1], b'N' | b'n' | b'h')
                    {
                        j += 2;
                    } else if bytes[j] < 0x80 {
                        count += 1;
                        j += 1;
                    } else {
                        let ch_len = text[j..next_brace].chars().next().map_or(1, char::len_utf8);
                        count += 1;
                        j += ch_len;
                    }
                }
            }
            i = next_brace;
        }
    }
    count
}

#[cfg(test)]
mod tests {
    use super::*;
    use ass_core::{EventEntry, UndoHistory};

    #[test]
    fn join_concatenate_keep_first_and_karaoke_round_trip_with_undo() {
        let mut script = ScriptFile::new_default();
        script.ensure_events_section_mut().set_entries(vec![
            EventEntry::Event(AssEvent::dialogue(
                AssTime::from_cs(100),
                AssTime::from_cs(200),
                "Hello",
            )),
            EventEntry::Event(AssEvent::dialogue(
                AssTime::from_cs(250),
                AssTime::from_cs(400),
                "World",
            )),
        ]);
        let sel = BTreeSet::from([0, 1]);
        let mut history = UndoHistory::default();

        // Join as karaoke (includes 50 cs gap between 200 and 250).
        let cmd = join_lines(&script, &sel, &JoinMode::AsKaraoke).expect("join karaoke");
        history.execute(&mut script, cmd).expect("exec");
        assert_eq!(script.events().count(), 1);
        let ev = script.events().next().unwrap();
        assert_eq!(ev.start(), AssTime::from_cs(100));
        assert_eq!(ev.end(), AssTime::from_cs(400));
        assert_eq!(ev.text(), r"{\k100}Hello{\k50}{\k150}World");

        // Undo restores both original lines.
        history.undo(&mut script).expect("undo");
        assert_eq!(script.events().count(), 2);

        // Join concatenate with \N.
        let cmd2 = join_lines(
            &script,
            &sel,
            &JoinMode::Concatenate {
                separator: r"\N".to_owned(),
            },
        )
        .expect("concat");
        history.execute(&mut script, cmd2).expect("exec2");
        assert_eq!(script.events().next().unwrap().text(), r"Hello\NWorld");
    }

    #[test]
    fn split_by_cursor_hard_newline_and_karaoke() {
        let mut script = ScriptFile::new_default();
        script.ensure_events_section_mut().set_entries(vec![
            EventEntry::Event(AssEvent::dialogue(
                AssTime::from_cs(0),
                AssTime::from_cs(400),
                r"AA\NBBBBBB",
            )),
            EventEntry::Event(AssEvent::dialogue(
                AssTime::from_cs(500),
                AssTime::from_cs(620),
                r"{\k30}Ka{\kf40}ra{\ko50}oke",
            )),
        ]);

        // Split line 1 by karaoke -> 3 syllables (30, 40, 50 cs).
        let cmd_k = split_line(&script, 1, SplitMode::ByKaraoke).expect("split k");
        cmd_k.apply(&mut script).expect("apply k");
        let evs: Vec<&AssEvent> = script.events().collect();
        assert_eq!(evs.len(), 4);
        assert_eq!(evs[1].start(), AssTime::from_cs(500));
        assert_eq!(evs[1].end(), AssTime::from_cs(530));
        assert_eq!(evs[1].text(), "Ka");
        assert_eq!(evs[2].start(), AssTime::from_cs(530));
        assert_eq!(evs[2].end(), AssTime::from_cs(570));
        assert_eq!(evs[2].text(), "ra");
        assert_eq!(evs[3].start(), AssTime::from_cs(570));
        assert_eq!(evs[3].end(), AssTime::from_cs(620));
        assert_eq!(evs[3].text(), "oke");

        // Split line 0 by \N -> 2:6 char ratio => 100 cs and 300 cs.
        let cmd_n = split_line(&script, 0, SplitMode::ByHardNewline).expect("split \\N");
        cmd_n.apply(&mut script).expect("apply \\N");
        let evs2: Vec<&AssEvent> = script.events().collect();
        assert_eq!(evs2[0].end(), AssTime::from_cs(100));
        assert_eq!(evs2[0].text(), "AA");
        assert_eq!(evs2[1].start(), AssTime::from_cs(100));
        assert_eq!(evs2[1].end(), AssTime::from_cs(400));
        assert_eq!(evs2[1].text(), "BBBBBB");

        // Split zero-length line at cursor works without panicking.
        let mut zero_script = ScriptFile::new_default();
        zero_script
            .ensure_events_section_mut()
            .set_entries(vec![EventEntry::Event(AssEvent::dialogue(
                AssTime::from_cs(100),
                AssTime::from_cs(100),
                "abcd",
            ))]);
        let cmd_c = split_line(&zero_script, 0, SplitMode::AtCursor(2)).expect("split cursor");
        cmd_c.apply(&mut zero_script).expect("apply cursor");
        assert_eq!(zero_script.events().count(), 2);
    }

    #[test]
    fn join_as_karaoke_leading_gap_and_overlap_and_split_cursor_and_kt() {
        // Overlapping lines + out-of-order start (events[0].start > min_start).
        let mut script = ScriptFile::new_default();
        script.ensure_events_section_mut().set_entries(vec![
            EventEntry::Event(AssEvent::dialogue(
                AssTime::from_cs(100),
                AssTime::from_cs(250),
                "A",
            )),
            EventEntry::Event(AssEvent::dialogue(
                AssTime::from_cs(200),
                AssTime::from_cs(300),
                "B",
            )),
        ]);
        let sel = BTreeSet::from([0, 1]);
        let cmd = join_lines(&script, &sel, &JoinMode::AsKaraoke).expect("join overlap");
        cmd.apply(&mut script).expect("apply");
        assert_eq!(script.events().next().unwrap().text(), r"{\k150}A{\k50}B");

        // Out-of-order lines must sort chronologically in AsKaraoke.
        let mut unsorted = ScriptFile::new_default();
        unsorted.ensure_events_section_mut().set_entries(vec![
            EventEntry::Event(AssEvent::dialogue(
                AssTime::from_cs(200),
                AssTime::from_cs(300),
                "Second",
            )),
            EventEntry::Event(AssEvent::dialogue(
                AssTime::from_cs(100),
                AssTime::from_cs(200),
                "First",
            )),
        ]);
        let cmd_u = join_lines(&unsorted, &sel, &JoinMode::AsKaraoke).expect("join unsorted");
        cmd_u.apply(&mut unsorted).expect("apply unsorted");
        assert_eq!(
            unsorted.events().next().unwrap().text(),
            r"{\k100}First{\k100}Second"
        );

        // SplitMode::AtCursor inside {...} snaps cleanly out of braces.
        let mut brace_script = ScriptFile::new_default();
        brace_script
            .ensure_events_section_mut()
            .set_entries(vec![EventEntry::Event(AssEvent::dialogue(
                AssTime::from_cs(0),
                AssTime::from_cs(10),
                r"{\i1}Hello",
            ))]);
        let cmd_b = split_line(&brace_script, 0, SplitMode::AtCursor(2)).expect("cursor");
        cmd_b.apply(&mut brace_script).expect("apply");
        let evs: Vec<_> = brace_script.events().collect();
        assert_eq!(evs[0].text(), r"{\i1}");
        assert_eq!(evs[1].text(), "Hello");

        // SplitMode::ByKaraoke with \kt and leading tag-only prefix, plus rounded time split.
        let mut kt_script = ScriptFile::new_default();
        kt_script
            .ensure_events_section_mut()
            .set_entries(vec![EventEntry::Event(AssEvent::dialogue(
                AssTime::from_cs(100),
                AssTime::from_cs(300),
                r"{\an8}{\kt20}Ka{\kt70}ra",
            ))]);
        let cmd_kt = split_line(&kt_script, 0, SplitMode::ByKaraoke).expect("kt");
        cmd_kt.apply(&mut kt_script).expect("apply kt");
        let kt_evs: Vec<_> = kt_script.events().collect();
        assert_eq!(kt_evs.len(), 2);
        assert_eq!(kt_evs[0].start(), AssTime::from_cs(120));
        assert_eq!(kt_evs[0].end(), AssTime::from_cs(170));
        assert_eq!(kt_evs[0].text(), r"{\an8}Ka");
        assert_eq!(kt_evs[1].start(), AssTime::from_cs(170));
        assert_eq!(kt_evs[1].end(), AssTime::from_cs(300));
        assert_eq!(kt_evs[1].text(), "ra");

        // `\kt` followed by `\k` must NOT double-count `\k`'s duration.
        let mut kt_k = ScriptFile::new_default();
        kt_k.ensure_events_section_mut()
            .set_entries(vec![EventEntry::Event(AssEvent::dialogue(
                AssTime::from_cs(100),
                AssTime::from_cs(300),
                r"{\kt20}Ka{\k30}ra",
            ))]);
        let cmd_kt_k = split_line(&kt_k, 0, SplitMode::ByKaraoke).expect("kt+k");
        cmd_kt_k.apply(&mut kt_k).expect("apply kt+k");
        let evs_kt_k: Vec<_> = kt_k.events().collect();
        assert_eq!(evs_kt_k.len(), 2);
        assert_eq!(evs_kt_k[0].start(), AssTime::from_cs(120));
        assert_eq!(evs_kt_k[0].end(), AssTime::from_cs(120));
        assert_eq!(evs_kt_k[1].start(), AssTime::from_cs(120));
        assert_eq!(evs_kt_k[1].end(), AssTime::from_cs(150));
    }

    #[test]
    fn split_preserve_times_and_at_time() {
        let mut script = ScriptFile::new_default();
        script
            .ensure_events_section_mut()
            .set_entries(vec![EventEntry::Event(AssEvent::dialogue(
                AssTime::from_cs(100),
                AssTime::from_cs(500),
                "Hello World",
            ))]);

        let cmd_p = split_line(&script, 0, SplitMode::PreserveTimes(5)).expect("preserve");
        cmd_p.apply(&mut script).expect("apply preserve");
        let evs: Vec<_> = script.events().collect();
        assert_eq!(evs.len(), 2);
        assert_eq!(evs[0].start(), AssTime::from_cs(100));
        assert_eq!(evs[0].end(), AssTime::from_cs(500));
        assert_eq!(evs[0].text(), "Hello");
        assert_eq!(evs[1].start(), AssTime::from_cs(100));
        assert_eq!(evs[1].end(), AssTime::from_cs(500));
        assert_eq!(evs[1].text(), " World");

        let cmd_t = split_line(&script, 0, SplitMode::AtTime(AssTime::from_cs(250))).expect("time");
        cmd_t.apply(&mut script).expect("apply time");
        let evs2: Vec<_> = script.events().collect();
        assert_eq!(evs2.len(), 3);
        assert_eq!(evs2[0].start(), AssTime::from_cs(100));
        assert_eq!(evs2[0].end(), AssTime::from_cs(250));
        assert_eq!(evs2[0].text(), "Hello");
        assert_eq!(evs2[1].start(), AssTime::from_cs(250));
        assert_eq!(evs2[1].end(), AssTime::from_cs(500));
        assert_eq!(evs2[1].text(), "Hello");

        // Out-of-range split time returns an empty batch.
        let cmd_noop =
            split_line(&script, 0, SplitMode::AtTime(AssTime::from_cs(100))).expect("noop");
        assert!(matches!(cmd_noop, EditCommand::Batch(v) if v.is_empty()));
    }

    #[test]
    fn split_selected_by_karaoke_splits_multiple_lines_atomically_with_undo() {
        let mut script = ScriptFile::new_default();
        script.ensure_events_section_mut().set_entries(vec![
            EventEntry::Event(AssEvent::dialogue(
                AssTime::from_cs(0),
                AssTime::from_cs(100),
                r"{\k40}Ha{\kf60}na",
            )),
            EventEntry::Event(AssEvent::dialogue(
                AssTime::from_cs(100),
                AssTime::from_cs(200),
                "No karaoke here",
            )),
            EventEntry::Event(AssEvent::dialogue(
                AssTime::from_cs(200),
                AssTime::from_cs(320),
                r"{\ko50}Yo{\K70}ru",
            )),
        ]);

        let sel = BTreeSet::from([0usize, 1, 2]);
        let cmd = split_selected_by_karaoke(&script, &sel).expect("split multi karaoke");
        let mut history = UndoHistory::default();
        history.execute(&mut script, cmd).expect("exec");

        let evs: Vec<_> = script.events().collect();
        assert_eq!(evs.len(), 5);
        assert_eq!(evs[0].text(), "Ha");
        assert_eq!(evs[1].text(), "na");
        assert_eq!(evs[2].text(), "No karaoke here");
        assert_eq!(evs[3].text(), "Yo");
        assert_eq!(evs[4].text(), "ru");

        history.undo(&mut script).expect("undo");
        assert_eq!(script.events().count(), 3);
        assert_eq!(script.events().next().unwrap().text(), r"{\k40}Ha{\kf60}na");
        assert_eq!(script.events().nth(2).unwrap().text(), r"{\ko50}Yo{\K70}ru");
    }

    #[test]
    fn join_split_preserve_extradata_prefix_and_drawing_r_reset_and_scale_linearly() {
        // 1. Extradata prefix `{=<id>}` must stay at byte 0 across JoinMode::AsKaraoke, Concatenate,
        //    and SplitMode::AtCursor.
        let mut fold_script = ScriptFile::new_default();
        fold_script.ensure_events_section_mut().set_entries(vec![
            EventEntry::Event(AssEvent::dialogue(
                AssTime::from_cs(0),
                AssTime::from_cs(100),
                "{=1}Hello",
            )),
            EventEntry::Event(AssEvent::dialogue(
                AssTime::from_cs(100),
                AssTime::from_cs(200),
                "{=2}World",
            )),
        ]);
        let sel = BTreeSet::from([0, 1]);
        let k_cmd = join_lines(&fold_script, &sel, &JoinMode::AsKaraoke).expect("join k fold");
        let mut s_k = fold_script.clone();
        k_cmd.apply(&mut s_k).expect("apply k");
        assert_eq!(
            s_k.events().next().unwrap().text(),
            r"{=1}{\k100}Hello{\k100}World"
        );

        let c_cmd = join_lines(
            &fold_script,
            &sel,
            &JoinMode::Concatenate {
                separator: " ".to_owned(),
            },
        )
        .expect("join concat fold");
        let mut s_c = fold_script.clone();
        c_cmd.apply(&mut s_c).expect("apply c");
        assert_eq!(s_c.events().next().unwrap().text(), "{=1}Hello World");

        let mut split_s = ScriptFile::new_default();
        split_s
            .ensure_events_section_mut()
            .push_event(AssEvent::dialogue(
                AssTime::from_cs(0),
                AssTime::from_cs(200),
                "{=1}AlphaBeta",
            ));
        // Cursor at byte 2 (inside `{=1}`): must NOT leave bare `{=1}` alone on line 0.
        let noop = split_line(&split_s, 0, SplitMode::AtCursor(2)).expect("split inside prefix");
        assert!(matches!(noop, EditCommand::Batch(v) if v.is_empty()));
        // Cursor at byte 9 (between Alpha and Beta).
        let sp = split_line(&split_s, 0, SplitMode::AtCursor(9)).expect("split body");
        sp.apply(&mut split_s).expect("apply split");
        let evs: Vec<_> = split_s.events().collect();
        assert_eq!(evs[0].text(), "{=1}Alpha");
        assert_eq!(evs[1].text(), "Beta");

        // 2. `\r` resets `\p` drawing mode when splitting by `\N`.
        let mut draw_s = ScriptFile::new_default();
        draw_s
            .ensure_events_section_mut()
            .push_event(AssEvent::dialogue(
                AssTime::from_cs(0),
                AssTime::from_cs(200),
                r"{\p1}m 0 0\N l 10 10{\r}100 200\N300",
            ));
        let draw_cmd = split_line(&draw_s, 0, SplitMode::ByHardNewline).expect("split draw \\N");
        draw_cmd.apply(&mut draw_s).expect("apply draw \\N");
        let draw_texts: Vec<_> = draw_s.events().map(AssEvent::text).collect();
        assert_eq!(draw_texts, vec![r"{\p1}m 0 0\N l 10 10{\r}100 200", "300"]);

        // 3. Joining and splitting 10,000 lines finishes in < 50 ms (strict O(N)).
        let mut big = ScriptFile::new_default();
        let sec = big.ensure_events_section_mut();
        sec.reserve_entries(10_000);
        for i in 0..10_000u32 {
            sec.push_event(AssEvent::dialogue(
                AssTime::from_cs(i * 100),
                AssTime::from_cs(i * 100 + 80),
                r"{\k40}A{\k40}B",
            ));
        }
        let all: BTreeSet<usize> = (0..10_000).collect();
        let t0 = std::time::Instant::now();
        let sp_big = split_selected_by_karaoke(&big, &all).expect("split 10k");
        let mut big_split = big.clone();
        sp_big.apply(&mut big_split).expect("apply split 10k");
        assert_eq!(big_split.events().count(), 20_000);
        sp_big.revert(&mut big_split).expect("revert split 10k");
        assert_eq!(big_split.events().count(), 10_000);
        let j_big = join_lines(&big, &all, &JoinMode::KeepFirst).expect("join 10k");
        j_big.apply(&mut big).expect("apply join 10k");
        assert_eq!(big.events().count(), 1);
        j_big.revert(&mut big).expect("revert join 10k");
        assert_eq!(big.events().count(), 10_000);
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        let budget_ms = if cfg!(debug_assertions) {
            1000.0
        } else {
            100.0
        };
        assert!(
            ms < budget_ms,
            "10k split+join took {ms:.2} ms (budget < {budget_ms:.0} ms)"
        );
    }

    #[test]
    fn split_at_time_and_split_karaoke_do_not_duplicate_extradata_prefix() {
        let mut s_time = ScriptFile::new_default();
        s_time
            .ensure_events_section_mut()
            .push_event(AssEvent::dialogue(
                AssTime::from_cs(0),
                AssTime::from_cs(200),
                "{=7}Hello",
            ));
        let cmd = split_line(&s_time, 0, SplitMode::AtTime(AssTime::from_cs(100))).expect("split");
        cmd.apply(&mut s_time).expect("apply");
        let texts: Vec<_> = s_time.events().map(AssEvent::text).collect();
        assert_eq!(texts, vec!["{=7}Hello", "Hello"]);

        let mut s_kara = ScriptFile::new_default();
        s_kara
            .ensure_events_section_mut()
            .push_event(AssEvent::dialogue(
                AssTime::from_cs(0),
                AssTime::from_cs(100),
                r"{=7}{\k40}A{\k60}B",
            ));
        let sel = BTreeSet::from([0]);
        split_selected_by_karaoke(&s_kara, &sel)
            .expect("split kara")
            .apply(&mut s_kara)
            .expect("apply kara");
        let evs: Vec<_> = s_kara.events().collect();
        assert_eq!(evs.len(), 2);
        assert!(evs[0].text().starts_with("{=7}"));
        assert!(!evs[1].text().starts_with("{=7}"));
        assert_ne!(evs[0].stable_id(), evs[1].stable_id());
    }

    #[test]
    fn h15_split_by_karaoke_preserves_mid_syllable_inline_tags() {
        let mut script = ScriptFile::new_default();
        script
            .ensure_events_section_mut()
            .push_event(AssEvent::dialogue(
                AssTime::from_cs(0),
                AssTime::from_cs(80),
                r"{\k40}ab{\b1}cd{\k40}ef",
            ));
        let cmd = split_line(&script, 0, SplitMode::ByKaraoke).expect("split");
        cmd.apply(&mut script).expect("apply");
        let texts: Vec<_> = script.events().map(AssEvent::text).collect();
        assert_eq!(texts, vec![r"ab{\b1}cd", "ef"]);

        // Leading tags + multiple inline tags + UTF-8 multibyte text via split_selected_by_karaoke.
        let mut multi = ScriptFile::new_default();
        multi
            .ensure_events_section_mut()
            .push_event(AssEvent::dialogue(
                AssTime::from_cs(0),
                AssTime::from_cs(90),
                r"{\an8}{\k40}Thử{\b1}nghiệm{\i1}{\k50}{\c&H00FF00&}nhanh",
            ));
        let sel = BTreeSet::from([0]);
        split_selected_by_karaoke(&multi, &sel)
            .expect("split multi")
            .apply(&mut multi)
            .expect("apply multi");
        let multi_texts: Vec<_> = multi.events().map(AssEvent::text).collect();
        assert_eq!(
            multi_texts,
            vec![r"{\an8}Thử{\b1}nghiệm{\i1}", r"{\c&H00FF00&}nhanh"]
        );
    }

    #[test]
    fn auto12_split_by_karaoke_prefix_kt_and_tags_do_not_emit_phantom_lines() {
        // 1) Single visible syllable preceded by `{\an8}{\kt100\k20}` cannot split into 2 lines.
        let mut single = ScriptFile::new_default();
        single
            .ensure_events_section_mut()
            .push_event(AssEvent::dialogue(
                AssTime::from_cs(0),
                AssTime::from_cs(200),
                r"{\an8}{\kt100\k20}OnlyOne",
            ));
        let cmd_single = split_line(&single, 0, SplitMode::ByKaraoke).expect("split single");
        let EditCommand::Batch(single_cmds) = cmd_single else {
            panic!("expected Batch");
        };
        assert!(
            single_cmds.is_empty(),
            "single visible syllable with \\kt prefix must not split: {single_cmds:?}"
        );

        // 2) `{\b1\kt100\k20}` keeps `{\b1}` on the syllable without a 0ms tag-only line.
        let mut multi = ScriptFile::new_default();
        multi
            .ensure_events_section_mut()
            .push_event(AssEvent::dialogue(
                AssTime::from_cs(0),
                AssTime::from_cs(200),
                r"{\k30}a{\b1\kt100\k20}b",
            ));
        split_line(&multi, 0, SplitMode::ByKaraoke)
            .expect("split multi")
            .apply(&mut multi)
            .expect("apply multi");
        let evs: Vec<_> = multi.events().collect();
        assert_eq!(evs.len(), 2);
        assert_eq!(
            (evs[0].start(), evs[0].end(), evs[0].text()),
            (AssTime::from_cs(0), AssTime::from_cs(30), "a")
        );
        assert_eq!(
            (evs[1].start(), evs[1].end(), evs[1].text()),
            (AssTime::from_cs(100), AssTime::from_cs(120), r"{\b1}b")
        );

        // 3) Consecutive empty `\kt` tags (`{\kt100}{\kt150}`) advance cursor without an empty line.
        let mut chain = ScriptFile::new_default();
        chain
            .ensure_events_section_mut()
            .push_event(AssEvent::dialogue(
                AssTime::from_cs(0),
                AssTime::from_cs(200),
                r"{\k30}a{\kt100}{\kt150}b",
            ));
        let sel = BTreeSet::from([0]);
        split_selected_by_karaoke(&chain, &sel)
            .expect("split chain")
            .apply(&mut chain)
            .expect("apply chain");
        let chain_evs: Vec<_> = chain.events().collect();
        assert_eq!(chain_evs.len(), 2);
        assert_eq!(
            (
                chain_evs[0].start(),
                chain_evs[0].end(),
                chain_evs[0].text()
            ),
            (AssTime::from_cs(0), AssTime::from_cs(30), "a")
        );
        assert_eq!(
            (
                chain_evs[1].start(),
                chain_evs[1].end(),
                chain_evs[1].text()
            ),
            (AssTime::from_cs(150), AssTime::from_cs(200), "b")
        );
    }
}
