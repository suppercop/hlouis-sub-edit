//! Atomic grid editing operations, Aegisub clipboard / paste-over, and CPS metrics.
//!
//! Every mutating operation returns an [`ass_core::EditCommand`] (`EditCommand::Batch` or single
//! command) without cloning the entire event list, so operations plug directly into
//! [`ass_core::UndoHistory`] and execute in linear / O(N log N) time on 20k-line scripts.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

pub mod cps;
pub mod visual;

use ass_core::extradata::split_event_extradata_prefixes;
use ass_core::{AssEvent, AssTime, EditCommand, EventEntry, EventKind, EventsSection, ScriptFile};
use std::cmp::Ordering;
use thiserror::Error;

pub use cps::{CpsOptions, LineMetrics, count_text_metrics, event_metrics};

/// Errors returned by `edit-ops`.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum EditOpsError {
    /// Script has no `[Events]` section.
    #[error("script has no [Events] section")]
    MissingEventsSection,
    /// Event index was out of range.
    #[error("event index {index} out of bounds (count = {count})")]
    IndexOutOfBounds { index: usize, count: usize },
}

/// Sort criteria for [`stable_sort`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortKey {
    Start,
    End,
    Style,
    Actor,
    Effect,
    Layer,
    Text,
}

/// Field mask for [`paste_over`] (mirrors Aegisub `src/dialog_paste_over.cpp`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[allow(clippy::struct_excessive_bools)]
pub struct PasteOverMask {
    pub kind: bool,
    pub layer: bool,
    pub start: bool,
    pub end: bool,
    pub style: bool,
    pub name: bool,
    pub margin_l: bool,
    pub margin_r: bool,
    pub margin_v: bool,
    pub effect: bool,
    pub text: bool,
}

impl PasteOverMask {
    /// Mask selecting all fields.
    #[must_use]
    pub const fn all() -> Self {
        Self {
            kind: true,
            layer: true,
            start: true,
            end: true,
            style: true,
            name: true,
            margin_l: true,
            margin_r: true,
            margin_v: true,
            effect: true,
            text: true,
        }
    }

    /// Mask selecting only `start` and `end` times.
    #[must_use]
    pub const fn times_only() -> Self {
        Self {
            start: true,
            end: true,
            ..Self::none()
        }
    }

    /// Mask selecting only `text`.
    #[must_use]
    pub const fn text_only() -> Self {
        Self {
            text: true,
            ..Self::none()
        }
    }

    /// Empty mask (no fields selected).
    #[must_use]
    pub const fn none() -> Self {
        Self {
            kind: false,
            layer: false,
            start: false,
            end: false,
            style: false,
            name: false,
            margin_l: false,
            margin_r: false,
            margin_v: false,
            effect: false,
            text: false,
        }
    }
}

fn normalize_selection(selected: &[usize], count: usize) -> Vec<usize> {
    let mut idxs: Vec<usize> = selected.iter().copied().filter(|&i| i < count).collect();
    idxs.sort_unstable();
    idxs.dedup();
    idxs
}

/// Builds a new empty dialogue event with Aegisub-compatible timing, style, and layer for
/// inserting before (`after == false`) or after (`after == true`) `active` in `script`.
///
/// - **Before**: `[max(prev.end, active.start - default), active.start]`, or
///   `[active.start - default, active.start]` (clamped `>= 0`) for the first line or when `prev`
///   overlaps `active.start` (matching Aegisub: never fills huge gaps or collapses to 0 s when
///   neighbors overlap).
/// - **After**: `[active.end, min(next.start, active.end + default)]`, or
///   `[active.end, active.end + default]` for the last line or when `next` overlaps `active.end`.
/// - **Empty script**: `[0, default]` with style `"Default"` and layer `0`.
#[must_use]
pub fn build_inserted_event(
    script: &ScriptFile,
    active: usize,
    after: bool,
    default_duration_ms: i64,
) -> AssEvent {
    let default_cs =
        u32::try_from(default_duration_ms.max(0).saturating_add(5) / 10).unwrap_or(200);
    let Some(sec) = script.events_section() else {
        return AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(default_cs), "");
    };
    let count = sec.event_count();
    if count == 0 {
        return AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(default_cs), "");
    }
    let idx = active.min(count - 1);
    let Some(cur) = sec.get_event(idx) else {
        return AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(default_cs), "");
    };

    let (start, end) = if after {
        let s = cur.end();
        let mut e = AssTime::from_cs(s.as_cs().saturating_add(default_cs));
        if idx + 1 < count
            && let Some(next_ev) = sec.get_event(idx + 1)
            && next_ev.start() >= s
        {
            e = e.min(next_ev.start());
        }
        (s, e)
    } else {
        let e = cur.start();
        let mut s = AssTime::from_cs(e.as_cs().saturating_sub(default_cs));
        if idx > 0
            && let Some(prev_ev) = sec.get_event(idx - 1)
            && prev_ev.end() <= e
        {
            s = s.max(prev_ev.end());
        }
        (s, e)
    };

    let mut ev = AssEvent::dialogue(start, end, "");
    if !cur.style_eq("Default") {
        ev.set_style_str(cur.style());
    }
    if cur.layer() != 0 {
        ev.set_layer(cur.layer());
    }
    ev
}

/// Inserts `event` immediately before `index`.
///
/// # Errors
/// Returns [`EditOpsError`] if `[Events]` is missing or `index > event_count`.
pub fn insert_before(
    script: &ScriptFile,
    index: usize,
    event: AssEvent,
) -> Result<EditCommand, EditOpsError> {
    let count = script
        .events_section()
        .ok_or(EditOpsError::MissingEventsSection)?
        .event_count();
    if index > count {
        return Err(EditOpsError::IndexOutOfBounds { index, count });
    }
    Ok(EditCommand::InsertEvent { index, event })
}

/// Inserts `event` immediately after `index`.
///
/// # Errors
/// Returns [`EditOpsError`] if `[Events]` is missing or `index >= event_count`.
pub fn insert_after(
    script: &ScriptFile,
    index: usize,
    event: AssEvent,
) -> Result<EditCommand, EditOpsError> {
    let count = script
        .events_section()
        .ok_or(EditOpsError::MissingEventsSection)?
        .event_count();
    if index >= count {
        return Err(EditOpsError::IndexOutOfBounds { index, count });
    }
    Ok(EditCommand::InsertEvent {
        index: index + 1,
        event,
    })
}

/// Duplicates selected events into contiguous blocks immediately after each contiguous run
/// (matching Aegisub `edit/line/duplicate`), returning `(cmd, new_selected_indices, new_active)`.
///
/// Emits a single `O(N)` [`EditCommand::InsertEvents`] (or empty `Batch` if selection is empty)
/// rather than per-row `InsertEvent` shifts.
///
/// # Errors
/// Returns [`EditOpsError::MissingEventsSection`] if `[Events]` is absent.
pub fn duplicate_selected_with_active(
    script: &ScriptFile,
    selected: &[usize],
    active: Option<usize>,
) -> Result<(EditCommand, Vec<usize>, Option<usize>), EditOpsError> {
    let sec = script
        .events_section()
        .ok_or(EditOpsError::MissingEventsSection)?;
    let idxs = normalize_selection(selected, sec.event_count());
    if idxs.is_empty() {
        return Ok((EditCommand::Batch(Vec::new()), Vec::new(), None));
    }

    let mut items = Vec::with_capacity(idxs.len());
    let mut new_selected = Vec::with_capacity(idxs.len());
    let mut new_active = None;
    let mut prior_copies = 0usize;
    let mut run_start = 0usize;

    while run_start < idxs.len() {
        let mut run_end = run_start;
        while run_end + 1 < idxs.len() && idxs[run_end + 1] == idxs[run_end] + 1 {
            run_end += 1;
        }
        let insert_base = idxs[run_end] + 1 + prior_copies;
        for (offset, &orig_idx) in idxs[run_start..=run_end].iter().enumerate() {
            if let Some(ev) = sec.get_event(orig_idx) {
                let final_idx = insert_base + offset;
                let mut dup = ev.clone_with_new_id();
                if dup.text().as_bytes().starts_with(b"{=") {
                    strip_leading_extradata_prefix(&mut dup);
                }
                items.push((final_idx, dup));
                new_selected.push(final_idx);
                if active == Some(orig_idx) {
                    new_active = Some(final_idx);
                }
            }
        }
        prior_copies += run_end - run_start + 1;
        run_start = run_end + 1;
    }

    if new_active.is_none() {
        new_active = new_selected.first().copied();
    }

    let cmd = if items.is_empty() {
        EditCommand::Batch(Vec::new())
    } else {
        EditCommand::InsertEvents(items)
    };
    Ok((cmd, new_selected, new_active))
}

/// Duplicates selected events into contiguous blocks after each contiguous selection run
/// (matching Aegisub `edit/line/duplicate`) via a single `O(N)` `EditCommand::InsertEvents`.
///
/// # Errors
/// Returns [`EditOpsError::MissingEventsSection`] if `[Events]` is absent.
pub fn duplicate_selected(
    script: &ScriptFile,
    selected: &[usize],
) -> Result<EditCommand, EditOpsError> {
    Ok(duplicate_selected_with_active(script, selected, None)?.0)
}

/// Deletes all selected events atomically in O(N) time without O(N²) element shifts.
///
/// # Errors
/// Returns [`EditOpsError::MissingEventsSection`] if `[Events]` is absent.
pub fn delete_selected(
    script: &ScriptFile,
    selected: &[usize],
) -> Result<EditCommand, EditOpsError> {
    let sec = script
        .events_section()
        .ok_or(EditOpsError::MissingEventsSection)?;
    if selected.is_empty() {
        return Ok(EditCommand::Batch(Vec::new()));
    }

    let entries = sec.entries();
    let count = sec.event_count();
    if count == entries.len() {
        if is_strictly_ascending_in_bounds(selected, count) {
            let mut items = Vec::with_capacity(selected.len());
            for &idx in selected {
                if let EventEntry::Event(ref ev) = entries[idx] {
                    items.push((idx, ev.clone()));
                }
            }
            return Ok(EditCommand::DeleteEvents(items));
        }
        let idxs = normalize_selection(selected, count);
        if idxs.is_empty() {
            return Ok(EditCommand::Batch(Vec::new()));
        }
        let mut items = Vec::with_capacity(idxs.len());
        for idx in idxs {
            if let EventEntry::Event(ref ev) = entries[idx] {
                items.push((idx, ev.clone()));
            }
        }
        return Ok(EditCommand::DeleteEvents(items));
    }

    let idxs = normalize_selection(selected, count);
    if idxs.is_empty() {
        return Ok(EditCommand::Batch(Vec::new()));
    }
    let mut items = Vec::with_capacity(idxs.len());
    for idx in idxs {
        if let Some(ev) = sec.get_event(idx) {
            items.push((idx, ev.clone()));
        }
    }
    Ok(EditCommand::DeleteEvents(items))
}

#[inline]
fn is_strictly_ascending_in_bounds(selected: &[usize], count: usize) -> bool {
    if selected.is_empty() {
        return true;
    }
    if selected[selected.len() - 1] >= count {
        return false;
    }
    selected.windows(2).all(|w| w[0] < w[1])
}

/// Swaps two events by index (preserving `{=<id>}` fold markers if present).
///
/// # Errors
/// Returns [`EditOpsError`] if `[Events]` is missing or either index is out of bounds.
pub fn swap_lines(
    script: &ScriptFile,
    index_a: usize,
    index_b: usize,
) -> Result<EditCommand, EditOpsError> {
    let sec = script
        .events_section()
        .ok_or(EditOpsError::MissingEventsSection)?;
    let count = sec.event_count();
    if index_a >= count {
        return Err(EditOpsError::IndexOutOfBounds {
            index: index_a,
            count,
        });
    }
    if index_b >= count {
        return Err(EditOpsError::IndexOutOfBounds {
            index: index_b,
            count,
        });
    }
    if index_a == index_b {
        return Ok(EditCommand::Batch(Vec::new()));
    }
    if sec.get_event(index_a).is_none() {
        return Err(EditOpsError::IndexOutOfBounds {
            index: index_a,
            count,
        });
    }
    if sec.get_event(index_b).is_none() {
        return Err(EditOpsError::IndexOutOfBounds {
            index: index_b,
            count,
        });
    }
    let mut full_order: Vec<usize> = (0..count).collect();
    full_order.swap(index_a, index_b);
    Ok(ass_core::wrap_move_command_preserving_folds(
        script,
        EditCommand::PermuteEvents(full_order),
    ))
}

fn emit_window_permutation_preserving_folds(
    script: &ScriptFile,
    count: usize,
    min_i: usize,
    perm: &[usize],
) -> EditCommand {
    let mut full_order: Vec<usize> = (0..count).collect();
    full_order[min_i..min_i + perm.len()].copy_from_slice(perm);
    ass_core::wrap_move_command_preserving_folds(script, EditCommand::PermuteEvents(full_order))
}

/// Moves the selected lines up by one row (preserving relative order and `{=<id>}` folds; no-op
/// if row 0 is selected).
///
/// # Errors
/// Returns [`EditOpsError::MissingEventsSection`] if `[Events]` is absent.
pub fn move_selection_up(
    script: &ScriptFile,
    selected: &[usize],
) -> Result<EditCommand, EditOpsError> {
    let sec = script
        .events_section()
        .ok_or(EditOpsError::MissingEventsSection)?;
    let count = sec.event_count();
    let idxs = normalize_selection(selected, count);
    if idxs.is_empty() || idxs[0] == 0 {
        return Ok(EditCommand::Batch(Vec::new()));
    }

    let min_i = idxs[0] - 1;
    let max_i = idxs[idxs.len() - 1];
    let span = max_i - min_i + 1;
    let mut perm: Vec<usize> = (min_i..=max_i).collect();
    let mut is_sel = vec![false; span];
    for &i in &idxs {
        is_sel[i - min_i] = true;
    }
    for pos in 1..span {
        if is_sel[pos] && !is_sel[pos - 1] {
            perm.swap(pos, pos - 1);
            is_sel.swap(pos, pos - 1);
        }
    }
    Ok(emit_window_permutation_preserving_folds(
        script, count, min_i, &perm,
    ))
}

/// Moves the selected lines down by one row (preserving relative order and `{=<id>}` folds; no-op
/// if last row is selected).
///
/// # Errors
/// Returns [`EditOpsError::MissingEventsSection`] if `[Events]` is absent.
pub fn move_selection_down(
    script: &ScriptFile,
    selected: &[usize],
) -> Result<EditCommand, EditOpsError> {
    let sec = script
        .events_section()
        .ok_or(EditOpsError::MissingEventsSection)?;
    let count = sec.event_count();
    let idxs = normalize_selection(selected, count);
    if idxs.is_empty() || idxs[idxs.len() - 1] + 1 >= count {
        return Ok(EditCommand::Batch(Vec::new()));
    }

    let min_i = idxs[0];
    let max_i = idxs[idxs.len() - 1] + 1;
    let span = max_i - min_i + 1;
    let mut perm: Vec<usize> = (min_i..=max_i).collect();
    let mut is_sel = vec![false; span];
    for &i in &idxs {
        is_sel[i - min_i] = true;
    }
    for pos in (0..span - 1).rev() {
        if is_sel[pos] && !is_sel[pos + 1] {
            perm.swap(pos, pos + 1);
            is_sel.swap(pos, pos + 1);
        }
    }
    Ok(emit_window_permutation_preserving_folds(
        script, count, min_i, &perm,
    ))
}

/// Sets `EventKind::Comment` on all selected lines that are not already comments.
///
/// # Errors
/// Returns [`EditOpsError::MissingEventsSection`] if `[Events]` is absent.
pub fn comment_selected(
    script: &ScriptFile,
    selected: &[usize],
) -> Result<EditCommand, EditOpsError> {
    let sec = script
        .events_section()
        .ok_or(EditOpsError::MissingEventsSection)?;
    let idxs = normalize_selection(selected, sec.event_count());
    let mut cmds = Vec::new();
    for idx in idxs {
        if let Some(ev) = sec.get_event(idx)
            && ev.kind() != EventKind::Comment
        {
            let before = ev.clone();
            let mut after = before.clone();
            after.set_kind(EventKind::Comment);
            cmds.push(EditCommand::ModifyEvent {
                index: idx,
                before: Box::new(before),
                after: Box::new(after),
            });
        }
    }
    Ok(EditCommand::Batch(cmds))
}

/// Toggles `Dialogue` <-> `Comment` on all selected lines.
///
/// # Errors
/// Returns [`EditOpsError::MissingEventsSection`] if `[Events]` is absent.
pub fn toggle_comment_selected(
    script: &ScriptFile,
    selected: &[usize],
) -> Result<EditCommand, EditOpsError> {
    let sec = script
        .events_section()
        .ok_or(EditOpsError::MissingEventsSection)?;
    let idxs = normalize_selection(selected, sec.event_count());
    let mut cmds = Vec::with_capacity(idxs.len());
    for idx in idxs {
        if let Some(ev) = sec.get_event(idx) {
            let before = ev.clone();
            let mut after = before.clone();
            let next_kind = match before.kind() {
                EventKind::Dialogue => EventKind::Comment,
                EventKind::Comment => EventKind::Dialogue,
            };
            after.set_kind(next_kind);
            cmds.push(EditCommand::ModifyEvent {
                index: idx,
                before: Box::new(before),
                after: Box::new(after),
            });
        }
    }
    Ok(EditCommand::Batch(cmds))
}

/// Stable-sorts either the selected rows (in place within their slots) or the entire `[Events]`
/// section when `selection` is `None`.
///
/// Uses [`EditCommand::PermuteEvents`] so zero [`AssEvent`] rows are cloned (including the undo record).
///
/// # Errors
/// Returns [`EditOpsError::MissingEventsSection`] if `[Events]` is absent.
pub fn stable_sort(
    script: &ScriptFile,
    key: SortKey,
    descending: bool,
    selection: Option<&[usize]>,
) -> Result<EditCommand, EditOpsError> {
    let sec = script
        .events_section()
        .ok_or(EditOpsError::MissingEventsSection)?;
    let count = sec.event_count();
    if count <= 1 {
        return Ok(EditCommand::Batch(Vec::new()));
    }

    match selection {
        None => {
            let Some(order) = compute_sorted_all_direct(sec, key, descending) else {
                return Ok(EditCommand::Batch(Vec::new()));
            };
            Ok(ass_core::wrap_permute_command_preserving_folds(
                script,
                EditCommand::PermuteEvents(order),
            ))
        }
        Some(sel) => {
            let slots = normalize_selection(sel, count);
            if slots.len() <= 1 {
                return Ok(EditCommand::Batch(Vec::new()));
            }
            let Some(sorted) = compute_sorted_slots(sec, &slots, key, descending) else {
                return Ok(EditCommand::Batch(Vec::new()));
            };
            let mut full_order: Vec<usize> = (0..count).collect();
            for (&dst_idx, &src_idx) in slots.iter().zip(sorted.iter()) {
                full_order[dst_idx] = src_idx;
            }
            Ok(ass_core::wrap_permute_command_preserving_folds(
                script,
                EditCommand::PermuteEvents(full_order),
            ))
        }
    }
}

/// Zero-clone in-place stable sort directly permuting `EventsSection::entries`.
///
/// Returns the full permutation applied (or an empty `Vec` if already sorted) so callers can
/// invert in O(N) without cloning 20k `AssEvent` rows.
///
/// # Errors
/// Returns [`EditOpsError::MissingEventsSection`] if `[Events]` is absent.
pub fn stable_sort_in_place(
    script: &mut ScriptFile,
    key: SortKey,
    descending: bool,
    selection: Option<&[usize]>,
) -> Result<Vec<usize>, EditOpsError> {
    let sec = script
        .events_section_mut()
        .ok_or(EditOpsError::MissingEventsSection)?;
    let count = sec.event_count();
    if count <= 1 {
        return Ok(Vec::new());
    }

    let full_order = match selection {
        None => {
            let Some(order) = compute_sorted_all_direct(sec, key, descending) else {
                return Ok(Vec::new());
            };
            order
        }
        Some(sel) => {
            let slots = normalize_selection(sel, count);
            if slots.len() <= 1 {
                return Ok(Vec::new());
            }
            let Some(sorted) = compute_sorted_slots(sec, &slots, key, descending) else {
                return Ok(Vec::new());
            };
            let mut order: Vec<usize> = (0..count).collect();
            for (&dst_slot, &src_ev) in slots.iter().zip(sorted.iter()) {
                order[dst_slot] = src_ev;
            }
            order
        }
    };

    sec.permute_events(&full_order)
        .map_err(|_| EditOpsError::MissingEventsSection)?;
    script.line_endings = None;
    Ok(full_order)
}

#[inline]
fn numeric_sort_key(ev: &AssEvent, key: SortKey, descending: bool) -> u32 {
    let raw = match key {
        SortKey::Start => ev.start().as_cs(),
        SortKey::End => ev.end().as_cs(),
        SortKey::Layer => ev.layer().cast_unsigned() ^ 0x8000_0000,
        _ => 0,
    };
    if descending { !raw } else { raw }
}

#[inline]
fn event_text_sort_bytes(ev: &AssEvent) -> &[u8] {
    split_event_extradata_prefixes(ev.text()).1.as_bytes()
}

/// Stable LSD radix sort on `(key_u32 << 32) | idx_u32` packed `u64` entries.
/// Only sorts bytes of `key_u32` that actually vary (typically 2-3 passes for 20k timestamps).
/// Preserves input order on equal keys, guaranteeing stability for both ascending and descending.
fn radix_sort_packed_u64(pairs: &mut Vec<u64>, diff_mask: u32) {
    let n = pairs.len();
    if n <= 1 || diff_mask == 0 {
        return;
    }
    let mut scratch = vec![0u64; n];
    let mut src = pairs.as_mut_slice();
    let mut dst = scratch.as_mut_slice();
    let mut swapped = false;

    for byte_idx in 0..4u32 {
        let shift_key = byte_idx * 8;
        if (diff_mask >> shift_key).trailing_zeros() >= 8 {
            continue;
        }
        let shift = 32 + shift_key;
        let mut counts = [0usize; 256];
        for &v in src.iter() {
            counts[((v >> shift) & 0xFF) as usize] += 1;
        }
        let mut sum = 0usize;
        for c in &mut counts {
            let cur = *c;
            *c = sum;
            sum += cur;
        }
        for &v in src.iter() {
            let bucket = ((v >> shift) & 0xFF) as usize;
            let pos = counts[bucket];
            dst[pos] = v;
            counts[bucket] = pos + 1;
        }
        std::mem::swap(&mut src, &mut dst);
        swapped = !swapped;
    }

    if swapped {
        *pairs = scratch;
    }
}

#[inline]
fn cmp_ascii_case_insensitive_bytes(a: &[u8], b: &[u8]) -> Ordering {
    for (&ca, &cb) in a.iter().zip(b.iter()) {
        let ord = ca.to_ascii_lowercase().cmp(&cb.to_ascii_lowercase());
        if ord != Ordering::Equal {
            return ord;
        }
    }
    a.len().cmp(&b.len())
}

/// Returns `None` if already sorted; otherwise returns the full permutation `order`.
fn compute_sorted_all_direct(
    sec: &EventsSection,
    key: SortKey,
    descending: bool,
) -> Option<Vec<usize>> {
    let count = sec.event_count();
    match key {
        SortKey::Start | SortKey::End | SortKey::Layer => {
            let mut pairs = Vec::with_capacity(count);
            let mut is_sorted = true;
            let mut prev_k = 0u32;
            let mut first_k = 0u32;
            let mut diff_mask = 0u32;
            let mut idx = 0u32;
            for entry in sec.entries() {
                let EventEntry::Event(ev) = entry else {
                    continue;
                };
                let k = numeric_sort_key(ev, key, descending);
                if idx == 0 {
                    first_k = k;
                } else {
                    diff_mask |= k ^ first_k;
                    if k < prev_k {
                        is_sorted = false;
                    }
                }
                prev_k = k;
                pairs.push((u64::from(k) << 32) | u64::from(idx));
                idx += 1;
            }
            if is_sorted {
                return None;
            }
            radix_sort_packed_u64(&mut pairs, diff_mask);
            Some(
                pairs
                    .into_iter()
                    .map(|p| (p & 0xFFFF_FFFF) as usize)
                    .collect(),
            )
        }
        SortKey::Style | SortKey::Actor | SortKey::Effect | SortKey::Text => {
            let mut keyed: Vec<(&[u8], usize)> = Vec::with_capacity(count);
            for (idx, ev) in sec.events().enumerate() {
                let k = match key {
                    SortKey::Style => ev.style_bytes(),
                    SortKey::Actor => ev.name_bytes(),
                    SortKey::Effect => ev.effect_bytes(),
                    SortKey::Text => event_text_sort_bytes(ev),
                    _ => &[],
                };
                keyed.push((k, idx));
            }
            if descending {
                keyed.sort_by(|a, b| cmp_ascii_case_insensitive_bytes(b.0, a.0));
            } else {
                keyed.sort_by(|a, b| cmp_ascii_case_insensitive_bytes(a.0, b.0));
            }
            if keyed.iter().enumerate().all(|(dst, &(_, src))| dst == src) {
                return None;
            }
            Some(keyed.into_iter().map(|(_, idx)| idx).collect())
        }
    }
}

/// Returns `None` if `slots` are already sorted; otherwise returns sorted source indices for `slots`.
fn compute_sorted_slots(
    sec: &EventsSection,
    slots: &[usize],
    key: SortKey,
    descending: bool,
) -> Option<Vec<usize>> {
    match key {
        SortKey::Start | SortKey::End | SortKey::Layer => {
            let mut pairs = Vec::with_capacity(slots.len());
            let mut is_sorted = true;
            let mut prev_k = 0u32;
            let mut first_k = 0u32;
            let mut diff_mask = 0u32;
            for (pos, &idx) in slots.iter().enumerate() {
                let Some(ev) = sec.get_event(idx) else {
                    continue;
                };
                let k = numeric_sort_key(ev, key, descending);
                if pos == 0 {
                    first_k = k;
                } else {
                    diff_mask |= k ^ first_k;
                    if k < prev_k {
                        is_sorted = false;
                    }
                }
                prev_k = k;
                #[allow(clippy::cast_possible_truncation)]
                pairs.push((u64::from(k) << 32) | (idx as u64));
            }
            if is_sorted {
                return None;
            }
            radix_sort_packed_u64(&mut pairs, diff_mask);
            Some(
                pairs
                    .into_iter()
                    .map(|p| (p & 0xFFFF_FFFF) as usize)
                    .collect(),
            )
        }
        SortKey::Style | SortKey::Actor | SortKey::Effect | SortKey::Text => {
            let mut keyed: Vec<(&[u8], usize)> = Vec::with_capacity(slots.len());
            for &idx in slots {
                if let Some(ev) = sec.get_event(idx) {
                    let k = match key {
                        SortKey::Style => ev.style_bytes(),
                        SortKey::Actor => ev.name_bytes(),
                        SortKey::Effect => ev.effect_bytes(),
                        SortKey::Text => event_text_sort_bytes(ev),
                        _ => &[],
                    };
                    keyed.push((k, idx));
                }
            }
            if descending {
                keyed.sort_by(|a, b| cmp_ascii_case_insensitive_bytes(b.0, a.0));
            } else {
                keyed.sort_by(|a, b| cmp_ascii_case_insensitive_bytes(a.0, b.0));
            }
            if slots
                .iter()
                .zip(keyed.iter())
                .all(|(&dst, &(_, src))| dst == src)
            {
                return None;
            }
            Some(keyed.into_iter().map(|(_, idx)| idx).collect())
        }
    }
}

/// Formats selected events in Aegisub clipboard format (`Dialogue: ...` / `Comment: ...`,
/// newline-separated).
///
/// # Errors
/// Returns [`EditOpsError::MissingEventsSection`] if `[Events]` is absent.
pub fn copy_lines(script: &ScriptFile, selected: &[usize]) -> Result<String, EditOpsError> {
    let sec = script
        .events_section()
        .ok_or(EditOpsError::MissingEventsSection)?;
    let idxs = normalize_selection(selected, sec.event_count());
    let mut out = String::with_capacity(idxs.len() * 88);
    for (i, &idx) in idxs.iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        if let Some(ev) = sec.get_event(idx) {
            format_event_clipboard(ev, &mut out);
        }
    }
    Ok(out)
}

/// Copies selected lines to Aegisub clipboard text and returns the atomic delete command.
///
/// # Errors
/// Returns [`EditOpsError::MissingEventsSection`] if `[Events]` is absent.
pub fn cut_lines(
    script: &ScriptFile,
    selected: &[usize],
) -> Result<(String, EditCommand), EditOpsError> {
    let text = copy_lines(script, selected)?;
    let cmd = delete_selected(script, selected)?;
    Ok((text, cmd))
}

#[inline]
fn is_blank_line(line: &str) -> bool {
    let b = line.as_bytes();
    if b.is_empty() {
        return true;
    }
    if b[0] > b' ' && b[0] < 0x80 {
        return false;
    }
    line.trim().is_empty()
}

/// Parses clipboard text into [`AssEvent`] rows.
///
/// Lines starting with `Dialogue:` or `Comment:` (case-insensitive, tolerating optional UTF-8 BOM)
/// are parsed as standard 10-field ASS events; any other non-empty line is imported as a plain-text
/// `Dialogue` (`0:00:00.00 -> 0:00:05.00`), matching Aegisub's `command/edit.cpp` clipboard paste
/// behaviour.
#[must_use]
pub fn parse_clipboard_lines(clipboard: &str) -> Vec<AssEvent> {
    let est = (clipboard.len() / 64).max(4);
    let mut out = Vec::with_capacity(est);
    let body = clipboard.strip_prefix('\u{FEFF}').unwrap_or(clipboard);
    for line in body.lines() {
        if is_blank_line(line) {
            continue;
        }
        if let Some(ev) = parse_ass_event_line(line) {
            out.push(ev);
        } else {
            out.push(AssEvent::dialogue(
                AssTime::from_cs(0),
                AssTime::from_cs(500),
                line,
            ));
        }
    }
    out
}

/// Builds an atomic [`EditCommand`] inserting parsed clipboard lines at `insert_at`.
///
/// # Errors
/// Returns [`EditOpsError`] if `[Events]` is missing or `insert_at > event_count`.
pub fn paste_lines(
    script: &ScriptFile,
    insert_at: usize,
    clipboard: &str,
) -> Result<EditCommand, EditOpsError> {
    let count = script
        .events_section()
        .ok_or(EditOpsError::MissingEventsSection)?
        .event_count();
    if insert_at > count {
        return Err(EditOpsError::IndexOutOfBounds {
            index: insert_at,
            count,
        });
    }
    let est = (clipboard.len() / 64).max(4);
    let mut items = Vec::with_capacity(est);
    let body = clipboard.strip_prefix('\u{FEFF}').unwrap_or(clipboard);
    let may_have_extradata = body.contains("{=");
    let mut offset = 0usize;
    if may_have_extradata {
        for line in body.lines() {
            if is_blank_line(line) {
                continue;
            }
            let mut ev = parse_ass_event_line(line).unwrap_or_else(|| {
                AssEvent::dialogue(AssTime::from_cs(0), AssTime::from_cs(500), line)
            });
            if ev.text().as_bytes().starts_with(b"{=") {
                strip_leading_extradata_prefix(&mut ev);
            }
            items.push((insert_at + offset, ev));
            offset += 1;
        }
    } else {
        for line in body.lines() {
            if is_blank_line(line) {
                continue;
            }
            let ev = parse_ass_event_line(line).unwrap_or_else(|| {
                AssEvent::dialogue(AssTime::from_cs(0), AssTime::from_cs(500), line)
            });
            items.push((insert_at + offset, ev));
            offset += 1;
        }
    }
    if items.is_empty() {
        Ok(EditCommand::Batch(Vec::new()))
    } else {
        Ok(EditCommand::InsertEvents(items))
    }
}

#[cold]
#[inline(never)]
fn strip_leading_extradata_prefix(ev: &mut AssEvent) {
    let (prefix, body) = split_event_extradata_prefixes(ev.text());
    if !prefix.is_empty() {
        ev.set_text(body.to_owned());
    }
}

/// Copies visible event text without importing source-script metadata. No allocation on a no-op.
#[must_use]
pub fn copy_text_body(destination: &str, source: &str) -> Option<String> {
    let (prefix, old) = split_event_extradata_prefixes(destination);
    let (_, body) = split_event_extradata_prefixes(source);
    (old != body).then(|| [prefix, body].concat())
}

/// Builds an atomic [`EditCommand`] inserting parsed clipboard lines at `insert_at`, returning
/// `Ok(None)` when the clipboard has only whitespace or empty lines (preventing empty undo batches).
///
/// # Errors
/// Returns [`EditOpsError`] if `[Events]` is missing or `insert_at > event_count`.
pub fn paste_lines_nonempty(
    script: &ScriptFile,
    insert_at: usize,
    clipboard: &str,
) -> Result<Option<EditCommand>, EditOpsError> {
    match paste_lines(script, insert_at, clipboard)? {
        EditCommand::Batch(v) if v.is_empty() => Ok(None),
        EditCommand::InsertEvents(v) if v.is_empty() => Ok(None),
        cmd => Ok(Some(cmd)),
    }
}

/// Pastes selected fields (`mask`) from clipboard lines over `target_indices` in order
/// (mirrors Aegisub `src/dialog_paste_over.cpp`).
///
/// When a single row is selected and the clipboard contains multiple lines, Aegisub pastes over
/// the consecutive rows starting at that index (clamped to `event_count`).
///
/// # Errors
/// Returns [`EditOpsError::MissingEventsSection`] if `[Events]` is absent.
pub fn paste_over(
    script: &ScriptFile,
    target_indices: &[usize],
    clipboard: &str,
    mask: PasteOverMask,
) -> Result<EditCommand, EditOpsError> {
    paste_over_filtered(script, target_indices, clipboard, mask, None)
}

/// Filter-aware variant of [`paste_over`].
///
/// When `visible_rows` is `Some(vis)` and a single row is selected (`targets.len() == 1`) while
/// `clipboard` contains multiple lines, broadcasts only across consecutive *visible* rows starting
/// at `targets[0]` inside `vis` instead of overwriting hidden filtered-out rows.
///
/// # Errors
/// Returns [`EditOpsError::MissingEventsSection`] if `[Events]` is absent.
pub fn paste_over_filtered(
    script: &ScriptFile,
    target_indices: &[usize],
    clipboard: &str,
    mask: PasteOverMask,
    visible_rows: Option<&[usize]>,
) -> Result<EditCommand, EditOpsError> {
    let sec = script
        .events_section()
        .ok_or(EditOpsError::MissingEventsSection)?;
    if mask == PasteOverMask::none() {
        return Ok(EditCommand::Batch(Vec::new()));
    }
    let count = sec.event_count();
    let mut targets = normalize_selection(target_indices, count);
    if targets.is_empty() {
        return Ok(EditCommand::Batch(Vec::new()));
    }
    let sources = parse_clipboard_lines(clipboard);
    if sources.is_empty() {
        return Ok(EditCommand::Batch(Vec::new()));
    }
    if targets.len() == 1 && sources.len() > 1 {
        let start = targets[0];
        if let Some(vis) = visible_rows {
            if let Some(pos) = vis.iter().position(|&idx| idx == start) {
                let end_pos = (pos + sources.len()).min(vis.len());
                targets = vis[pos..end_pos]
                    .iter()
                    .copied()
                    .filter(|&idx| idx < count)
                    .collect();
            }
        } else {
            let end = (start + sources.len()).min(count);
            targets = (start..end).collect();
        }
    }
    let pair_count = targets.len().min(sources.len());
    let mut cmds = Vec::with_capacity(pair_count);

    for i in 0..pair_count {
        let idx = targets[i];
        let Some(ev) = sec.get_event(idx) else {
            continue;
        };
        let src = &sources[i];
        let before = ev.clone();
        let mut after = before.clone();

        if mask.kind {
            after.set_kind(src.kind());
        }
        if mask.layer {
            after.set_layer(src.layer());
        }
        if mask.start {
            after.set_start(src.start());
        }
        if mask.end {
            after.set_end(src.end());
        }
        if mask.style {
            after.set_style_str(src.style());
        }
        if mask.name {
            after.set_name_str(src.name());
        }
        if mask.margin_l {
            after.set_margin_l(src.margin_l());
        }
        if mask.margin_r {
            after.set_margin_r(src.margin_r());
        }
        if mask.margin_v {
            after.set_margin_v(src.margin_v());
        }
        if mask.effect {
            after.set_effect_str(src.effect());
        }
        if mask.text
            && let Some(text) = copy_text_body(before.text(), src.text())
        {
            after.set_text(text);
        }

        let changed = before.kind() != after.kind()
            || before.layer() != after.layer()
            || before.start() != after.start()
            || before.end() != after.end()
            || before.style_bytes() != after.style_bytes()
            || before.name_bytes() != after.name_bytes()
            || before.margin_l() != after.margin_l()
            || before.margin_r() != after.margin_r()
            || before.margin_v() != after.margin_v()
            || before.effect_bytes() != after.effect_bytes()
            || before.text() != after.text();

        if changed {
            cmds.push(EditCommand::ModifyEvent {
                index: idx,
                before: Box::new(before),
                after: Box::new(after),
            });
        }
    }

    Ok(EditCommand::Batch(cmds))
}

#[inline]
fn write_i32_ascii(out: &mut String, val: i32) {
    if (0..10).contains(&val) {
        #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
        out.push(char::from(b'0' + (val as u8)));
        return;
    }
    let mut buf = [0u8; 12];
    let mut pos = buf.len();
    let neg = val < 0;
    let mut n = val.unsigned_abs();
    while n > 0 {
        pos -= 1;
        buf[pos] = b'0' + (n % 10) as u8;
        n /= 10;
    }
    if neg {
        pos -= 1;
        buf[pos] = b'-';
    }
    if let Ok(s) = std::str::from_utf8(&buf[pos..]) {
        out.push_str(s);
    }
}

#[inline]
fn write_sanitized_csv_field(out: &mut String, s: &str) {
    if !s.bytes().any(|b| b == b',' || b == b'\r' || b == b'\n') {
        out.push_str(s);
        return;
    }
    for ch in s.chars() {
        if !matches!(ch, ',' | '\r' | '\n') {
            out.push(ch);
        }
    }
}

fn format_event_clipboard(ev: &AssEvent, out: &mut String) {
    if ev.layer() == 0 {
        match ev.kind() {
            EventKind::Dialogue => out.push_str("Dialogue: 0,"),
            EventKind::Comment => out.push_str("Comment: 0,"),
        }
    } else {
        match ev.kind() {
            EventKind::Dialogue => out.push_str("Dialogue: "),
            EventKind::Comment => out.push_str("Comment: "),
        }
        write_i32_ascii(out, ev.layer());
        out.push(',');
    }
    ev.start().write_ass(out);
    out.push(',');
    ev.end().write_ass(out);
    out.push(',');
    write_sanitized_csv_field(out, ev.style());
    out.push(',');
    write_sanitized_csv_field(out, ev.name());
    if ev.margin_l() == 0
        && ev.margin_r() == 0
        && ev.margin_v() == 0
        && ev.effect_bytes().is_empty()
    {
        out.push_str(",0,0,0,,");
    } else {
        out.push(',');
        write_i32_ascii(out, ev.margin_l());
        out.push(',');
        write_i32_ascii(out, ev.margin_r());
        out.push(',');
        write_i32_ascii(out, ev.margin_v());
        out.push(',');
        write_sanitized_csv_field(out, ev.effect());
        out.push(',');
    }
    let text = ev.text();
    if text.bytes().any(|b| b == b'\r' || b == b'\n') {
        let mut chars = text.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '\r' {
                if chars.peek() == Some(&'\n') {
                    let _ = chars.next();
                }
                out.push_str(r"\N");
            } else if ch == '\n' {
                out.push_str(r"\N");
            } else {
                out.push(ch);
            }
        }
    } else {
        out.push_str(text);
    }
}

#[inline]
fn parse_small_i32(s: &str) -> i32 {
    let b = s.as_bytes();
    if b.len() == 1 && b[0].is_ascii_digit() {
        return i32::from(b[0] - b'0');
    }
    s.trim().parse::<i32>().unwrap_or(0)
}

#[inline]
fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let sb = s.as_bytes();
    let pb = prefix.as_bytes();
    if sb.len() >= pb.len() && sb[..pb.len()].eq_ignore_ascii_case(pb) {
        Some(&s[pb.len()..])
    } else {
        None
    }
}

fn parse_ass_event_line(line: &str) -> Option<AssEvent> {
    let trimmed = line.trim_start();
    let (kind, rest) = if let Some(r) = trimmed.strip_prefix("Dialogue:") {
        (EventKind::Dialogue, r.trim_start())
    } else if let Some(r) = trimmed.strip_prefix("Comment:") {
        (EventKind::Comment, r.trim_start())
    } else if let Some(r) = strip_prefix_ci(trimmed, "Dialogue:") {
        (EventKind::Dialogue, r.trim_start())
    } else {
        let r = strip_prefix_ci(trimmed, "Comment:")?;
        (EventKind::Comment, r.trim_start())
    };

    let (f_layer, r) = rest.split_once(',')?;
    let (f_start, r) = r.split_once(',')?;
    let (f_end, r) = r.split_once(',')?;
    let (style, r) = r.split_once(',')?;
    let (name, r) = r.split_once(',')?;

    let start = AssTime::parse_ass(f_start)?;
    let end = AssTime::parse_ass(f_end)?;
    let layer = parse_small_i32(f_layer);

    let (margin_l, margin_r, margin_v, effect, text) = if let Some(t) = r.strip_prefix("0,0,0,,") {
        (0, 0, 0, "", t)
    } else {
        let (ml, r) = r.split_once(',')?;
        let (mr, r) = r.split_once(',')?;
        let (mv, r) = r.split_once(',')?;
        let (eff, t) = r.split_once(',')?;
        (
            parse_small_i32(ml),
            parse_small_i32(mr),
            parse_small_i32(mv),
            eff,
            t,
        )
    };

    let mut ev = AssEvent::dialogue(start, end, text);
    if kind != EventKind::Dialogue {
        ev.set_kind(kind);
    }
    if layer != 0 {
        ev.set_layer(layer);
    }
    if style != "Default" {
        ev.set_style_str(style);
    }
    if !name.is_empty() {
        ev.set_name_str(name);
    }
    if margin_l != 0 {
        ev.set_margin_l(margin_l);
    }
    if margin_r != 0 {
        ev.set_margin_r(margin_r);
    }
    if margin_v != 0 {
        ev.set_margin_v(margin_v);
    }
    if !effect.is_empty() {
        ev.set_effect_str(effect);
    }
    Some(ev)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_script() -> ScriptFile {
        let raw = "\
[Script Info]
ScriptType: v4.00+

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:05.00,0:00:07.00,Default,Bob,0,0,0,,Second line
Dialogue: 0,0:00:01.00,0:00:03.00,Default,Alice,0,0,0,,First line
Dialogue: 0,0:00:10.00,0:00:12.00,Sign,Cara,0,0,0,,Third line
";
        ass_core::parse_ass(raw).value
    }

    #[test]
    fn grid_ops_and_undo_roundtrip() {
        let mut script = sample_script();

        // Stable sort by start
        let sort_cmd = stable_sort(&script, SortKey::Start, false, None).expect("sort");
        sort_cmd.apply(&mut script).expect("apply sort");
        let texts: Vec<&str> = script.events().map(AssEvent::text).collect();
        assert_eq!(texts, vec!["First line", "Second line", "Third line"]);

        // Move selection up
        let mv_cmd = move_selection_up(&script, &[1, 2]).expect("move up");
        mv_cmd.apply(&mut script).expect("apply move up");
        let texts2: Vec<&str> = script.events().map(AssEvent::text).collect();
        assert_eq!(texts2, vec!["Second line", "Third line", "First line"]);

        // Comment
        let c_cmd = comment_selected(&script, &[0, 2]).expect("comment");
        c_cmd.apply(&mut script).expect("apply comment");
        assert_eq!(
            script.events().next().expect("0").kind(),
            EventKind::Comment
        );
        assert_eq!(
            script.events().nth(1).expect("1").kind(),
            EventKind::Dialogue
        );

        // Duplicate & delete
        let dup_cmd = duplicate_selected(&script, &[1]).expect("dup");
        dup_cmd.apply(&mut script).expect("apply dup");
        assert_eq!(script.events().count(), 4);

        let del_cmd = delete_selected(&script, &[1, 2]).expect("del");
        del_cmd.apply(&mut script).expect("apply del");
        assert_eq!(script.events().count(), 2);
    }

    #[test]
    fn clipboard_copy_paste_and_paste_over() {
        let mut script = sample_script();
        let clip = copy_lines(&script, &[0, 1]).expect("copy");
        assert!(clip.starts_with("Dialogue: 0,0:00:05.00,0:00:07.00,Default,Bob"));

        // Plain-text paste fallback
        let paste_cmd = paste_lines(&script, 1, "Plain line A\nPlain line B").expect("paste");
        paste_cmd.apply(&mut script).expect("apply paste");
        assert_eq!(script.events().count(), 5);
        assert_eq!(script.events().nth(1).expect("1").text(), "Plain line A");

        // Paste-over times only: single selected row broadcasts over 2 clipboard lines (Aegisub parity)
        let po_cmd =
            paste_over(&script, &[1], &clip, PasteOverMask::times_only()).expect("paste_over");
        po_cmd.apply(&mut script).expect("apply po");
        let row1 = script.events().nth(1).expect("row1");
        let row2 = script.events().nth(2).expect("row2");
        assert_eq!(row1.start(), AssTime::from_cs(500));
        assert_eq!(row1.text(), "Plain line A");
        assert_eq!(row2.start(), AssTime::from_cs(100));
        assert_eq!(row2.text(), "Plain line B");
    }

    #[test]
    fn aegisub_cps_ignores_tags_drawings_and_handles_breaks() {
        let ev = AssEvent::dialogue(
            AssTime::from_cs(0),
            AssTime::from_cs(200),
            r"{\pos(100,200)\an8}Hello,\hworld!\N{\p1}m 0 0 l 10 10{\p0}Next line.",
        );
        let m = event_metrics(&ev, CpsOptions::default());
        // "Hello,world!" (12 chars, \h ignored) + "Nextline." (9 chars, space ignored) = 21 chars
        assert_eq!(m.char_count, 21);
        assert_eq!(m.max_line_len, 12);
        assert_eq!(m.line_count, 2);
        assert!((m.cps - 10.5).abs() < 1e-6);

        let m_no_punct = event_metrics(
            &ev,
            CpsOptions {
                ignore_punctuation: true,
                ..CpsOptions::default()
            },
        );
        // Strips ',' '!' '.' -> 18 chars
        assert_eq!(m_no_punct.char_count, 18);

        // Zero-duration line reports 0.0 CPS (Aegisub parity) and bare {\p} resets drawing mode.
        let zero_dur = AssEvent::dialogue(
            AssTime::from_cs(100),
            AssTime::from_cs(100),
            r"{\p1}m 0 0{\p}Hello",
        );
        let mz = event_metrics(&zero_dur, CpsOptions::default());
        assert_eq!(mz.char_count, 5);
        assert_eq!(mz.cps, 0.0);

        // H-14: `\p1` inside `\t(...)` does not trigger drawing mode, while `\p+1` does.
        let t_p1 = AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(100),
            r"{\t(0,500,\p1)}Hello",
        );
        assert_eq!(event_metrics(&t_p1, CpsOptions::default()).char_count, 5);

        let p_plus =
            AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(100), r"{\p+1}m 0 0 l 10 10");
        assert_eq!(event_metrics(&p_plus, CpsOptions::default()).char_count, 0);
    }

    #[test]
    fn cps_counts_graphemes_like_aegisub() {
        let opts = CpsOptions::default();

        // NFC vs NFD equivalence + identical CPS
        let precomposed_vi = event_metrics(
            &AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(200), "Việt"),
            opts,
        );
        let decomposed_vi = event_metrics(
            &AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(200), "Vie\u{0323}\u{0302}t"),
            opts,
        );
        assert_eq!(precomposed_vi.char_count, 4);
        assert_eq!(decomposed_vi.char_count, 4);
        assert!((precomposed_vi.cps - decomposed_vi.cps).abs() < f64::EPSILON);

        // Thai combining marks (vowel + tone mark = 1 grapheme; 7 graphemes vs 10 code points)
        assert_eq!(
            event_metrics(
                &AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(100), "ก\u{0E35}\u{0E48}"),
                opts
            )
            .char_count,
            1
        );
        assert_eq!(
            event_metrics(
                &AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(100), "ภาษาไทย"),
                opts
            )
            .char_count,
            7
        );

        // Hindi / Devanagari combining marks & conjuncts
        assert_eq!(
            event_metrics(
                &AssEvent::dialogue(
                    AssTime::ZERO,
                    AssTime::from_cs(100),
                    "ह\u{093F}\u{0928}\u{094D}\u{0926}\u{0940}"
                ),
                opts
            )
            .char_count,
            2
        );

        // ZWJ family/compound emoji + skin-tone modifier + regional indicator flag
        assert_eq!(
            event_metrics(
                &AssEvent::dialogue(
                    AssTime::ZERO,
                    AssTime::from_cs(100),
                    "👩\u{200D}💻 👨\u{200D}👩\u{200D}👧 👍🏽 🇻🇳"
                ),
                opts
            )
            .char_count,
            4
        );

        // Mixed `{tags}` + NFD Vietnamese + `\N` + ignore_whitespace / ignore_punctuation
        let mixed = AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(100),
            "{\\an8}Vie\u{0323}\u{0302}t, nam!\\Ne\u{0301}…",
        );
        let no_punct = CpsOptions {
            ignore_whitespace: true,
            ignore_punctuation: true,
            ..opts
        };
        let keep_ws = CpsOptions {
            ignore_whitespace: false,
            ignore_punctuation: false,
            ..opts
        };
        assert_eq!(event_metrics(&mixed, no_punct).char_count, 8);
        assert_eq!(event_metrics(&mixed, keep_ws).char_count, 12);

        // Hangul Jamo decomposed syllable ("한") + tag/escape boundaries
        assert_eq!(
            event_metrics(
                &AssEvent::dialogue(
                    AssTime::ZERO,
                    AssTime::from_cs(100),
                    "{\\b1}\u{1112}\u{1161}\u{11AB}{\\b0}\\Ne\u{0301}"
                ),
                opts
            )
            .char_count,
            2
        );
    }

    #[test]
    fn partial_selection_sort_and_undo_with_history() {
        let mut script = sample_script();
        let mut history = ass_core::UndoHistory::default();

        // Sort only rows [0, 2] by End descending; row 1 stays untouched.
        let cmd = stable_sort(&script, SortKey::End, true, Some(&[0, 2])).expect("partial sort");
        assert!(matches!(cmd, EditCommand::PermuteEvents(_)));
        history.execute(&mut script, cmd).expect("exec");

        let texts: Vec<&str> = script.events().map(AssEvent::text).collect();
        assert_eq!(texts, vec!["Third line", "First line", "Second line"]);

        history.undo(&mut script).expect("undo");
        let reverted: Vec<&str> = script.events().map(AssEvent::text).collect();
        assert_eq!(reverted, vec!["Second line", "First line", "Third line"]);

        // Redo restores sorted order.
        history.redo(&mut script).expect("redo");
        let redone: Vec<&str> = script.events().map(AssEvent::text).collect();
        assert_eq!(redone, vec!["Third line", "First line", "Second line"]);
    }

    #[test]
    fn w14_p2_183_whitespace_only_paste_produces_empty_command_without_junk_events() {
        let script = sample_script();
        let EditCommand::Batch(cmds) =
            paste_lines(&script, 0, "   \r\n\t  \n   ").expect("paste whitespace")
        else {
            panic!("expected Batch");
        };
        assert!(cmds.is_empty(), "expected no pasted events, got {cmds:?}");
        assert_eq!(
            paste_lines_nonempty(&script, 0, "   \r\n\t  ").expect("paste nonempty"),
            None
        );
    }

    #[test]
    fn insert_after_caps_to_default_duration() {
        let mut script = ScriptFile::new_default();
        let sec = script.ensure_events_section_mut();
        sec.push_event(AssEvent::dialogue(
            AssTime::from_cs(100),
            AssTime::from_cs(200),
            "Active",
        ));
        // 5-minute gap before next event
        sec.push_event(AssEvent::dialogue(
            AssTime::from_cs(32_000),
            AssTime::from_cs(32_500),
            "Far next",
        ));

        let ev = build_inserted_event(&script, 0, true, 5_000);
        assert_eq!(ev.start(), AssTime::from_cs(200));
        assert_eq!(ev.end(), AssTime::from_cs(700));

        // When next starts sooner than default_duration, clamp to next.start().
        script
            .ensure_events_section_mut()
            .get_event_mut(1)
            .expect("ev1")
            .set_start(AssTime::from_cs(350));
        let ev_short = build_inserted_event(&script, 0, true, 5_000);
        assert_eq!(ev_short.start(), AssTime::from_cs(200));
        assert_eq!(ev_short.end(), AssTime::from_cs(350));
    }

    #[test]
    fn insert_after_overlapping_next_keeps_default() {
        let mut script = ScriptFile::new_default();
        let sec = script.ensure_events_section_mut();
        sec.push_event(AssEvent::dialogue(
            AssTime::from_cs(100),
            AssTime::from_cs(500),
            "Active",
        ));
        // Overlaps active.end (300 < 500)
        sec.push_event(AssEvent::dialogue(
            AssTime::from_cs(300),
            AssTime::from_cs(700),
            "Overlapping next",
        ));

        let ev = build_inserted_event(&script, 0, true, 5_000);
        assert_eq!(ev.start(), AssTime::from_cs(500));
        assert_eq!(ev.end(), AssTime::from_cs(1_000));
    }

    #[test]
    fn insert_before_caps_to_default_duration() {
        let mut script = ScriptFile::new_default();
        let sec = script.ensure_events_section_mut();
        sec.push_event(AssEvent::dialogue(
            AssTime::from_cs(100),
            AssTime::from_cs(200),
            "Far prev",
        ));
        sec.push_event(AssEvent::dialogue(
            AssTime::from_cs(30_000),
            AssTime::from_cs(30_500),
            "Active",
        ));

        let ev = build_inserted_event(&script, 1, false, 5_000);
        assert_eq!(ev.start(), AssTime::from_cs(29_500));
        assert_eq!(ev.end(), AssTime::from_cs(30_000));

        // Overlapping prev (prev.end > active.start) must NOT collapse to 0 s!
        script
            .ensure_events_section_mut()
            .get_event_mut(0)
            .expect("ev0")
            .set_end(AssTime::from_cs(30_400));
        let ev_ov = build_inserted_event(&script, 1, false, 5_000);
        assert_eq!(ev_ov.start(), AssTime::from_cs(29_500));
        assert_eq!(ev_ov.end(), AssTime::from_cs(30_000));
    }

    #[test]
    fn duplicate_contiguous_block_inserts_copies_after_block() {
        let mut script = ScriptFile::new_default();
        let sec = script.ensure_events_section_mut();
        for t in ["A", "B", "C", "D"] {
            sec.push_event(AssEvent::dialogue(
                AssTime::from_cs(100),
                AssTime::from_cs(300),
                t,
            ));
        }
        let (cmd, new_sel, new_active) =
            duplicate_selected_with_active(&script, &[0, 1], Some(1)).expect("dup block");
        assert!(matches!(cmd, EditCommand::InsertEvents(ref v) if v.len() == 2));
        assert_eq!(new_sel, vec![2, 3]);
        assert_eq!(new_active, Some(3));

        let mut hist = ass_core::UndoHistory::default();
        hist.execute(&mut script, cmd).expect("apply dup block");
        let texts: Vec<&str> = script.events().map(AssEvent::text).collect();
        assert_eq!(texts, vec!["A", "B", "A", "B", "C", "D"]);

        hist.undo(&mut script).expect("undo dup block");
        let reverted: Vec<&str> = script.events().map(AssEvent::text).collect();
        assert_eq!(reverted, vec!["A", "B", "C", "D"]);
    }

    #[test]
    fn duplicate_two_separate_blocks() {
        let mut script = ScriptFile::new_default();
        let sec = script.ensure_events_section_mut();
        for t in ["A", "B", "C", "D", "E", "F"] {
            sec.push_event(AssEvent::dialogue(
                AssTime::from_cs(100),
                AssTime::from_cs(300),
                t,
            ));
        }
        // Unsorted + duplicate indices inside two separate blocks: [0, 1] and [3, 4].
        let (cmd, new_sel, new_active) =
            duplicate_selected_with_active(&script, &[4, 1, 0, 3, 1], Some(3)).expect("dup 2");
        assert_eq!(new_sel, vec![2, 3, 7, 8]);
        assert_eq!(new_active, Some(7));

        let mut hist = ass_core::UndoHistory::default();
        hist.execute(&mut script, cmd).expect("apply dup 2");
        let texts: Vec<&str> = script.events().map(AssEvent::text).collect();
        assert_eq!(
            texts,
            vec!["A", "B", "A", "B", "C", "D", "E", "D", "E", "F"]
        );

        hist.undo(&mut script).expect("undo dup 2");
        let reverted: Vec<&str> = script.events().map(AssEvent::text).collect();
        assert_eq!(reverted, vec!["A", "B", "C", "D", "E", "F"]);
    }

    #[test]
    fn paste_and_duplicate_batch_equal_old_result() {
        let script = sample_script();
        let paste_cmd = paste_lines(&script, 1, "Clip 1\nClip 2\nClip 3").expect("paste");
        assert!(matches!(paste_cmd, EditCommand::InsertEvents(ref v) if v.len() == 3));
        assert!(matches!(
            paste_lines_nonempty(&script, 1, "Clip 1\nClip 2").expect("paste nonempty"),
            Some(EditCommand::InsertEvents(ref v)) if v.len() == 2
        ));

        let mut s_new = script.clone();
        let mut hist = ass_core::UndoHistory::default();
        hist.execute(&mut s_new, paste_cmd).expect("apply paste");
        let texts: Vec<&str> = s_new.events().map(AssEvent::text).collect();
        assert_eq!(
            texts,
            vec![
                "Second line",
                "Clip 1",
                "Clip 2",
                "Clip 3",
                "First line",
                "Third line",
            ]
        );
        hist.undo(&mut s_new).expect("undo paste");
        assert_eq!(
            s_new.events().map(AssEvent::text).collect::<Vec<_>>(),
            script.events().map(AssEvent::text).collect::<Vec<_>>()
        );

        // Single-element duplicate stays identical to legacy behavior and roundtrips via Undo.
        let mut s_dup = script.clone();
        let dup_cmd = duplicate_selected(&s_dup, &[1]).expect("dup single");
        assert!(matches!(dup_cmd, EditCommand::InsertEvents(ref v) if v.len() == 1));
        hist.execute(&mut s_dup, dup_cmd).expect("apply single dup");
        assert_eq!(
            s_dup.events().map(AssEvent::text).collect::<Vec<_>>(),
            vec!["Second line", "First line", "First line", "Third line"]
        );
        hist.undo(&mut s_dup).expect("undo single dup");
        assert_eq!(
            s_dup.events().map(AssEvent::text).collect::<Vec<_>>(),
            script.events().map(AssEvent::text).collect::<Vec<_>>()
        );
    }

    #[test]
    fn stable_sort_ignores_all_numeric_prefixes_but_preserves_their_order_on_ties() {
        let mut script = ScriptFile::new_default();
        let sec = script.ensure_events_section_mut();
        for text in ["bravo", "{=1}{=2}alpha", "{=3=4}alpha"] {
            sec.push_event(AssEvent::dialogue(
                AssTime::from_cs(0),
                AssTime::from_cs(1),
                text,
            ));
        }
        let cmd = stable_sort(&script, SortKey::Text, false, None).unwrap();
        cmd.apply(&mut script).unwrap();
        assert_eq!(
            script.events().map(AssEvent::text).collect::<Vec<_>>(),
            ["{=1}{=2}alpha", "{=3=4}alpha", "bravo"]
        );
        cmd.revert(&mut script).unwrap();
        assert_eq!(script.events().next().unwrap().text(), "bravo");
    }

    #[test]
    fn duplicate_paste_and_paste_over_do_not_duplicate_extradata_prefix_and_clipboard_skips_whitespace()
     {
        let mut s = ScriptFile::new_default();
        s.ensure_events_section_mut().set_entries(vec![
            EventEntry::Event(AssEvent::dialogue(
                AssTime::from_cs(0),
                AssTime::from_cs(100),
                "{=5}{=6}Line 1",
            )),
            EventEntry::Event(AssEvent::dialogue(
                AssTime::from_cs(100),
                AssTime::from_cs(200),
                "{=9}{=11}Target",
            )),
        ]);

        // 1. Duplicate must strip `{=5}{=6}` from the copied event so fold IDs are not duplicated.
        let dup_cmd = duplicate_selected(&s, &[0]).expect("dup");
        let mut s_dup = s.clone();
        dup_cmd.apply(&mut s_dup).expect("apply dup");
        let dup_texts: Vec<_> = s_dup.events().map(AssEvent::text).collect();
        assert_eq!(
            dup_texts,
            vec!["{=5}{=6}Line 1", "Line 1", "{=9}{=11}Target"]
        );

        // 2. Paste lines must strip `{=5}{=6}` when pasted from copied ASS dialogue lines.
        let pasted_clip = copy_lines(&s, &[0]).expect("copy");
        let paste_cmd = paste_lines(&s, 2, &pasted_clip).expect("paste");
        let mut s_paste = s.clone();
        paste_cmd.apply(&mut s_paste).expect("apply paste");
        assert_eq!(s_paste.events().nth(2).unwrap().text(), "Line 1");

        // 3. Paste Over must keep target's `{=9}{=11}` and strip source's `{=5}{=6}`.
        let mask = PasteOverMask {
            text: true,
            ..PasteOverMask::default()
        };
        let po_cmd = paste_over(&s, &[1], &pasted_clip, mask).expect("paste over");
        let mut s_po = s.clone();
        po_cmd.apply(&mut s_po).expect("apply po");
        assert_eq!(s_po.events().nth(1).unwrap().text(), "{=9}{=11}Line 1");

        // 4. `parse_clipboard_lines` ignores whitespace-only lines cleanly just like `paste_lines`.
        let parsed_ws = parse_clipboard_lines("   \n\t\nHello\n  \r\n");
        assert_eq!(parsed_ws.len(), 1);
        assert_eq!(parsed_ws[0].text(), "Hello");
    }

    #[test]
    fn opus_33_move_and_swap_preserve_and_unwrap_extradata_folds() {
        let raw = "\
[Script Info]
ScriptType: v4.00+

[V4+ Styles]
Format: Name, Fontname, Fontsize
Style: Default,Arial,20

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Line 0
Dialogue: 0,0:00:02.00,0:00:03.00,Default,,0,0,0,,Fold Start
Dialogue: 0,0:00:03.00,0:00:04.00,Default,,0,0,0,,Fold End
Dialogue: 0,0:00:04.00,0:00:05.00,Default,,0,0,0,,Line 3
";
        let mut script = ass_core::parse_ass(raw).value;
        ass_core::write_folds(
            &mut script,
            &[ass_core::FoldRange {
                id: 1,
                start: 1,
                end: 2,
                collapsed: false,
            }],
        );

        // Moving the whole fold block [1, 2] up shifts fold cleanly to 0..=1.
        let mut s_block = script.clone();
        let mv_block = move_selection_up(&s_block, &[1, 2]).expect("move block up");
        mv_block.apply(&mut s_block).expect("apply move block up");
        let block_folds = ass_core::extract_folds(&s_block);
        assert_eq!(block_folds.len(), 1);
        assert_eq!((block_folds[0].start, block_folds[0].end), (0, 1));
        assert!(
            s_block
                .events()
                .next()
                .expect("0")
                .text()
                .starts_with("{=1}Fold Start")
        );

        // Moving only the end row [2] up above Fold Start drops the broken fold instead of inverting it.
        let mut s_split = script.clone();
        let mv_split = move_selection_up(&s_split, &[2]).expect("move split up");
        mv_split.apply(&mut s_split).expect("apply move split");
        assert_eq!(ass_core::extract_folds(&s_split), []);
        assert!(s_split.events().all(|e| !e.text().starts_with("{=")));

        // Swapping row 1 with row 2 drops/unwraps the inverted fold cleanly.
        let mut s_swap = script;
        let swap_cmd = swap_lines(&s_swap, 1, 2).expect("swap");
        swap_cmd.apply(&mut s_swap).expect("apply swap");
        assert_eq!(ass_core::extract_folds(&s_swap), []);
        assert!(s_swap.events().all(|e| !e.text().starts_with("{=")));
    }
}
