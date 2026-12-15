//! Aegisub 3.5.1 karaoke audio timing controller (`AudioTimingControllerKaraoke` in
//! `src/audio_timing_karaoke.cpp` and `src/audio_karaoke.cpp`).
//!
//! Parses syllables via [`ass_tools::parse_karaoke_syllables`], maintains a flat cumulative
//! millisecond boundary array for O(1) allocation-free drag updates with snapping, supports
//! syllable split/join and `\k`/`\kf`/`\ko` tag-type switching, and commits back via
//! [`ass_tools::karaoke::rebuild_karaoke_line_into`] as an atomic
//! [`ass_core::EditCommand::ModifyEventText`].

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use ass_core::{AssEvent, AssTime, EditCommand, EventTimeChange, KaraokeKind};
use ass_tools::karaoke::rebuild_karaoke_line_into;
use ass_tools::{KaraokeSyllable, merge_syllables, parse_karaoke_syllables, split_syllable};
use std::sync::atomic::{AtomicU64, Ordering};
use thiserror::Error;

static NEXT_DRAFT_CONTROLLER: AtomicU64 = AtomicU64::new(1);

#[derive(Debug)]
struct DraftRevision {
    controller: u64,
    edits: u64,
}

impl Default for DraftRevision {
    fn default() -> Self {
        Self {
            controller: NEXT_DRAFT_CONTROLLER.fetch_add(1, Ordering::Relaxed),
            edits: 0,
        }
    }
}

impl Clone for DraftRevision {
    fn clone(&self) -> Self {
        // A restored drag snapshot may diverge from the original controller.
        // Give it a new identity once, not on every mouse event.
        Self {
            edits: self.edits,
            ..Self::default()
        }
    }
}

/// Errors returned by `karaoke-timing`.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum KaraokeTimingError {
    /// Syllable index out of range.
    #[error("syllable index {index} out of bounds (count = {count})")]
    SyllableOutOfBounds { index: usize, count: usize },
    /// Boundary index out of range (`1..=syllable_count`).
    #[error("boundary index {index} out of bounds (valid 1..={count})")]
    BoundaryOutOfBounds { index: usize, count: usize },
    /// Underlying `ass-tools` karaoke split/merge error.
    #[error("karaoke edit error: {0}")]
    Tools(String),
}

/// A syllable marker exposed to the audio display.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyllableSpan<'a> {
    pub index: usize,
    pub start_ms: i64,
    pub end_ms: i64,
    pub duration_cs: u32,
    pub kind: Option<KaraokeKind>,
    pub text: &'a str,
}

/// Pure state machine for Aegisub karaoke syllable timing.
#[derive(Debug, Clone)]
pub struct KaraokeTimingController {
    line_index: usize,
    line_start_ms: i64,
    line_end_ms: i64,
    extradata_prefix: String,
    syllables: Vec<KaraokeSyllable>,
    /// Cumulative timestamps in ms: `len == syllables.len() + 1`, with `boundaries_ms[0] == line_start_ms`.
    boundaries_ms: Vec<i64>,
    active_syllable: usize,
    dragging_boundary: Option<usize>,
    last_snap_idx: usize,
    dirty: bool,
    draft_revision: DraftRevision,
}

#[inline]
fn ms_diff_to_cs(diff_ms: i64) -> u32 {
    u32::try_from(diff_ms.max(0) / 10).unwrap_or(u32::MAX)
}

#[cold]
#[inline(never)]
fn finish_split_kt(
    ctrl: &mut KaraokeTimingController,
    index: usize,
    old_start_ms: i64,
    old_end_ms: i64,
) {
    let left_chars = ctrl.syllables[index].text.chars().count() as u64;
    let total_chars = left_chars + (ctrl.syllables[index + 1].text.chars().count() as u64);
    let span_cs = ms_diff_to_cs(old_end_ms - old_start_ms);
    let left_rel_cs = (u64::from(span_cs) * left_chars + total_chars / 2)
        .checked_div(total_chars)
        .map_or(span_cs / 2, |v| u32::try_from(v).unwrap_or(span_cs / 2));
    let start_rel_cs = ms_diff_to_cs(old_start_ms - ctrl.line_start_ms);
    let end_abs_cs = ms_diff_to_cs(old_end_ms - ctrl.line_start_ms);
    ctrl.syllables[index].kind = Some(KaraokeKind::Kt);
    ctrl.syllables[index].set_duration_cs(start_rel_cs.saturating_add(left_rel_cs));
    ctrl.syllables[index + 1].kind = Some(KaraokeKind::Kt);
    ctrl.syllables[index + 1].set_duration_cs(end_abs_cs);
    ctrl.rebuild_boundaries();
}

#[cold]
#[inline(never)]
fn fix_join_duration_and_boundaries_cold(
    ctrl: &mut KaraokeTimingController,
    start_index: usize,
    end_ms: i64,
    old_span_ms: i64,
) {
    let merged = &mut ctrl.syllables[start_index];
    let expected_cs = if merged.kind == Some(KaraokeKind::Kt) {
        ms_diff_to_cs(end_ms - ctrl.line_start_ms)
    } else {
        ms_diff_to_cs(old_span_ms)
    };
    if merged.duration_cs != expected_cs {
        merged.set_duration_cs(expected_cs);
    }
    ctrl.rebuild_boundaries();
}

#[cold]
#[inline(never)]
fn split_at_offset_err(
    index: usize,
    char_offset: usize,
    inside_escape: bool,
) -> KaraokeTimingError {
    if inside_escape {
        KaraokeTimingError::Tools(format!(
            "cannot split syllable {index} inside escape or combining grapheme at char offset {char_offset}"
        ))
    } else {
        KaraokeTimingError::Tools(format!(
            "cannot split syllable {index} at char offset {char_offset}"
        ))
    }
}

#[cold]
#[inline(never)]
fn syllable_oob_err(index: usize, count: usize) -> KaraokeTimingError {
    KaraokeTimingError::SyllableOutOfBounds { index, count }
}

#[cold]
#[inline(never)]
fn merge_err(start_index: usize, end_index: usize) -> KaraokeTimingError {
    KaraokeTimingError::Tools(format!(
        "cannot merge syllables {start_index}..={end_index}"
    ))
}

impl KaraokeTimingController {
    /// Loads an [`AssEvent`] into karaoke timing mode.
    ///
    /// If the line has no `\k` tags yet, returns a single syllable spanning the full line
    /// duration (matching Aegisub's auto-initialize behaviour).
    #[must_use]
    pub fn from_event(line_index: usize, event: &AssEvent) -> Self {
        Self::from_event_with_text(line_index, event, event.text())
    }

    /// Loads an [`AssEvent`] into karaoke timing mode using `effective_text` (for example an
    /// uncommitted `EditBox` `amend_text` draft) instead of stale committed `event.text()`.
    #[must_use]
    pub fn from_event_with_text(line_index: usize, event: &AssEvent, effective_text: &str) -> Self {
        let line_start_ms = event.start().as_ms().cast_signed();
        let line_end_ms = event.end().as_ms().cast_signed().max(line_start_ms);
        let prefix_len = ass_core::extradata::event_extradata_prefix_len(effective_text);
        let (extradata_prefix, body) =
            (&effective_text[..prefix_len], &effective_text[prefix_len..]);
        let mut syllables = parse_karaoke_syllables(body);
        if syllables.is_empty() {
            let dur_cs =
                u32::try_from((line_end_ms - line_start_ms).saturating_add(5) / 10).unwrap_or(0);
            syllables.push(KaraokeSyllable::new(
                Some(KaraokeKind::K),
                dur_cs,
                String::new(),
                String::new(),
            ));
        } else if syllables.len() == 1 && syllables[0].kind.is_none() {
            let dur_cs =
                u32::try_from((line_end_ms - line_start_ms).saturating_add(5) / 10).unwrap_or(0);
            let prefixed = format!("{{\\k{dur_cs}}}{body}");
            let reparsed = parse_karaoke_syllables(&prefixed);
            if reparsed.len() == 1 && reparsed[0].kind == Some(KaraokeKind::K) {
                syllables = reparsed;
            } else {
                syllables[0].kind = Some(KaraokeKind::K);
                syllables[0].set_duration_cs(dur_cs);
            }
        }

        let mut ctrl = Self {
            line_index,
            line_start_ms,
            line_end_ms,
            extradata_prefix: extradata_prefix.to_owned(),
            syllables,
            boundaries_ms: Vec::new(),
            active_syllable: 0,
            dragging_boundary: None,
            last_snap_idx: 0,
            dirty: false,
            draft_revision: DraftRevision::default(),
        };
        ctrl.rebuild_boundaries();
        ctrl
    }

    /// Number of syllables in the active line.
    #[must_use]
    pub fn syllable_count(&self) -> usize {
        self.syllables.len()
    }

    /// Currently focused syllable index.
    #[must_use]
    pub const fn active_syllable(&self) -> usize {
        self.active_syllable
    }

    /// Selects a syllable index (clamped to valid range).
    pub fn set_active_syllable(&mut self, index: usize) {
        if !self.syllables.is_empty() {
            self.active_syllable = index.min(self.syllables.len() - 1);
        }
    }

    /// Returns the cumulative boundary array (`len == syllable_count() + 1`) in ms.
    #[must_use]
    pub fn boundaries_ms(&self) -> &[i64] {
        &self.boundaries_ms
    }

    /// Returns metadata for syllable `index`.
    #[must_use]
    pub fn syllable(&self, index: usize) -> Option<SyllableSpan<'_>> {
        let s = self.syllables.get(index)?;
        Some(SyllableSpan {
            index,
            start_ms: self.boundaries_ms[index],
            end_ms: self.boundaries_ms[index + 1],
            duration_cs: s.duration_cs,
            kind: s.kind,
            text: &s.text,
        })
    }

    /// Begins dragging syllable boundary `boundary_index` (`1..=syllable_count()`).
    /// Internal boundaries `1..syllable_count()` separate syllable `boundary_index - 1` and
    /// `boundary_index`; `syllable_count()` is the last syllable's end boundary.
    ///
    /// # Errors
    /// Returns [`KaraokeTimingError::BoundaryOutOfBounds`] if `boundary_index` is `0` or
    /// `> syllable_count()`.
    pub fn begin_drag_boundary(&mut self, boundary_index: usize) -> Result<(), KaraokeTimingError> {
        if boundary_index == 0 || boundary_index > self.syllables.len() {
            return Err(KaraokeTimingError::BoundaryOutOfBounds {
                index: boundary_index,
                count: self.syllables.len(),
            });
        }
        self.dragging_boundary = Some(boundary_index);
        self.last_snap_idx = 0;
        Ok(())
    }

    /// Updates the dragged syllable boundary in O(1) with optional snapping against sorted
    /// `snap_targets_ms` (e.g. keyframes). Zero heap allocations.
    ///
    /// Preserves the combined duration of the two adjacent syllables (`left + right`). For shifting
    /// all subsequent syllables together (`Shift`-drag), use [`Self::update_drag_boundary_shift`].
    #[inline]
    pub fn update_drag_boundary(
        &mut self,
        pointer_ms: i64,
        snap_targets_ms: &[i64],
        snap_threshold_ms: i64,
        disable_snap: bool,
    ) -> Option<i64> {
        let b = self.dragging_boundary?;
        let syl_len = self.syllables.len();
        debug_assert!(b >= 1 && b <= syl_len);

        let is_last_end = b == syl_len;
        let min_ms = self.boundaries_ms[b - 1];
        let max_ms = if is_last_end {
            self.line_end_ms.max(min_ms)
        } else {
            self.boundaries_ms[b + 1]
        };
        let final_ms = self.snap_and_quantize(
            pointer_ms,
            min_ms,
            max_ms,
            snap_targets_ms,
            snap_threshold_ms,
            disable_snap,
        )?;

        self.boundaries_ms[b] = final_ms;
        if is_last_end {
            let left = &mut self.syllables[b - 1];
            let left_cs = if left.kind == Some(KaraokeKind::Kt) {
                ms_diff_to_cs(final_ms - self.line_start_ms)
            } else {
                let cs = ms_diff_to_cs(final_ms - min_ms);
                if left.kind.is_none() && cs > 0 {
                    left.kind = Some(KaraokeKind::K);
                }
                cs
            };
            left.set_duration_cs(left_cs);
        } else {
            let (head, tail) = self.syllables.split_at_mut(b);
            let left = &mut head[b - 1];
            let right = &mut tail[0];
            let left_cs = if left.kind == Some(KaraokeKind::Kt) {
                ms_diff_to_cs(final_ms - self.line_start_ms)
            } else {
                let cs = ms_diff_to_cs(final_ms - min_ms);
                if left.kind.is_none() && cs > 0 {
                    left.kind = Some(KaraokeKind::K);
                }
                cs
            };
            left.set_duration_cs(left_cs);
            if right.kind != Some(KaraokeKind::Kt) {
                let right_cs = ms_diff_to_cs(max_ms - final_ms);
                if right.kind.is_none() && right_cs > 0 {
                    right.kind = Some(KaraokeKind::K);
                }
                right.set_duration_cs(right_cs);
            }
        }

        self.mark_draft_changed();
        Some(final_ms)
    }

    /// Updates the dragged syllable boundary with optional subsequent-syllable rippling
    /// (`shift_subsequent = true`, matching `Shift`-drag in Aegisub karaoke timing).
    ///
    /// When `shift_subsequent` is `false`, behaves identically to [`Self::update_drag_boundary`]
    /// (preserving combined duration of the two neighbor syllables). When `true`, adjusts syllable
    /// `b - 1` cleanly and shifts all subsequent boundaries `b + 1..=syllable_count()` by the same
    /// delta while preserving each subsequent syllable's duration. Zero heap allocations.
    #[inline]
    pub fn update_drag_boundary_shift(
        &mut self,
        pointer_ms: i64,
        snap_targets_ms: &[i64],
        snap_threshold_ms: i64,
        disable_snap: bool,
        shift_subsequent: bool,
    ) -> Option<i64> {
        if !shift_subsequent {
            return self.update_drag_boundary(
                pointer_ms,
                snap_targets_ms,
                snap_threshold_ms,
                disable_snap,
            );
        }
        let b = self.dragging_boundary?;
        let syl_len = self.syllables.len();
        debug_assert!(b >= 1 && b <= syl_len);

        let min_ms = self.boundaries_ms[b - 1];
        let max_ms = self
            .line_end_ms
            .max(self.boundaries_ms[syl_len])
            .saturating_add(600_000);
        let final_ms = self.snap_and_quantize(
            pointer_ms,
            min_ms,
            max_ms,
            snap_targets_ms,
            snap_threshold_ms,
            disable_snap,
        )?;
        let old_ms = self.boundaries_ms[b];
        let delta_ms = final_ms - old_ms;

        self.boundaries_ms[b] = final_ms;
        let left = &mut self.syllables[b - 1];
        match left.kind {
            Some(KaraokeKind::Kt) => {
                left.set_duration_cs(ms_diff_to_cs(final_ms - self.line_start_ms));
            }
            None => {
                let left_cs = ms_diff_to_cs(final_ms - min_ms);
                if left_cs > 0 {
                    left.kind = Some(KaraokeKind::K);
                }
                left.set_duration_cs(left_cs);
            }
            Some(_) => {
                left.set_duration_cs(ms_diff_to_cs(final_ms - min_ms));
            }
        }

        if delta_ms != 0 {
            let mut t = final_ms;
            for j in (b + 1)..=syl_len {
                let syl = &mut self.syllables[j - 1];
                if syl.kind == Some(KaraokeKind::Kt) {
                    let next_ms = self.boundaries_ms[j].saturating_add(delta_ms);
                    let abs_cs = ms_diff_to_cs(next_ms.saturating_sub(self.line_start_ms));
                    syl.set_duration_cs(abs_cs);
                    t = self.line_start_ms.saturating_add(i64::from(abs_cs) * 10);
                } else {
                    t = t.saturating_add(i64::from(syl.duration_cs) * 10);
                }
                self.boundaries_ms[j] = t;
            }
        }
        self.mark_draft_changed();
        Some(final_ms)
    }

    #[inline]
    fn snap_and_quantize(
        &mut self,
        pointer_ms: i64,
        min_ms: i64,
        max_ms: i64,
        snap_targets_ms: &[i64],
        snap_threshold_ms: i64,
        disable_snap: bool,
    ) -> Option<i64> {
        if min_ms > max_ms {
            return None;
        }
        let mut candidate = pointer_ms.clamp(min_ms, max_ms);
        if !disable_snap && snap_threshold_ms > 0 && !snap_targets_ms.is_empty() {
            let max_d = snap_threshold_ms.cast_unsigned();
            let pos = self.find_snap_pos(snap_targets_ms, candidate);
            let mut best_dist = max_d.saturating_add(1);
            let mut best_val = candidate;
            if pos < snap_targets_ms.len() {
                let r = snap_targets_ms[pos];
                let d = r.abs_diff(candidate);
                if d <= max_d && d < best_dist && r >= min_ms && r <= max_ms {
                    best_dist = d;
                    best_val = r;
                }
            }
            if pos > 0 {
                let l = snap_targets_ms[pos - 1];
                let d = candidate.abs_diff(l);
                if d <= max_d && d < best_dist && l >= min_ms && l <= max_ms {
                    best_val = l;
                }
            }
            candidate = best_val;
        }
        let quant_ms = ((candidate.saturating_add(5)) / 10) * 10;
        Some(quant_ms.clamp(min_ms, max_ms))
    }

    #[inline]
    fn find_snap_pos(&mut self, snap_targets_ms: &[i64], candidate: i64) -> usize {
        let len = snap_targets_ms.len();
        let idx = self.last_snap_idx.min(len);
        if idx < len
            && snap_targets_ms[idx] >= candidate
            && (idx == 0 || snap_targets_ms[idx - 1] < candidate)
        {
            return idx;
        }
        if idx + 1 < len
            && snap_targets_ms[idx] < candidate
            && snap_targets_ms[idx + 1] >= candidate
        {
            self.last_snap_idx = idx + 1;
            return idx + 1;
        }
        let pos = snap_targets_ms.partition_point(|&t| t < candidate);
        self.last_snap_idx = pos;
        pos
    }

    /// Ends the active boundary drag.
    pub fn end_drag_boundary(&mut self) {
        self.dragging_boundary = None;
    }

    /// Splits syllable `index` at character offset `char_offset` (delegates to
    /// [`ass_tools::split_syllable`]) and updates boundaries.
    ///
    /// Refuses to split inside `\N`/`\n`/`\h` escapes or on a combining mark / ZWJ joiner.
    ///
    /// # Errors
    /// Returns [`KaraokeTimingError`] if index or split offset is invalid.
    pub fn split_at(&mut self, index: usize, char_offset: usize) -> Result<(), KaraokeTimingError> {
        let Some(syl) = self.syllables.get(index) else {
            return Err(syllable_oob_err(index, self.syllables.len()));
        };
        let bytes = syl.text.as_bytes();
        let byte_offset = if syl.text.is_ascii() {
            if char_offset == 0 || char_offset >= bytes.len() {
                return Err(split_at_offset_err(index, char_offset, false));
            }
            if bytes[char_offset - 1] == b'\\' && matches!(bytes[char_offset], b'N' | b'n' | b'h') {
                return Err(split_at_offset_err(index, char_offset, true));
            }
            char_offset
        } else {
            let Some((byte_offset, next_ch)) = syl
                .text
                .char_indices()
                .nth(char_offset)
                .filter(|&(b, _)| b > 0 && b < syl.text.len())
            else {
                return Err(split_at_offset_err(index, char_offset, false));
            };
            if (bytes[byte_offset - 1] == b'\\' && matches!(bytes[byte_offset], b'N' | b'n' | b'h'))
                || is_combining_mark(next_ch)
                || (byte_offset >= 3
                    && bytes[byte_offset - 1] == 0x8D
                    && bytes[byte_offset - 3..byte_offset] == [0xE2, 0x80, 0x8D])
                || (is_regional_indicator(next_ch)
                    && syl.text[..byte_offset]
                        .chars()
                        .rev()
                        .take_while(|c| is_regional_indicator(*c))
                        .count()
                        % 2
                        == 1)
            {
                return Err(split_at_offset_err(index, char_offset, true));
            }
            byte_offset
        };
        let old_kind = syl.kind;
        let old_dur_cs = syl.duration_cs;
        if !split_syllable(&mut self.syllables, index, byte_offset) {
            return Err(split_at_offset_err(index, char_offset, false));
        }
        self.dragging_boundary = None;
        self.last_snap_idx = 0;
        if old_kind != Some(KaraokeKind::Kt)
            && self.syllables[index].kind != Some(KaraokeKind::Kt)
            && self.syllables[index + 1].kind != Some(KaraokeKind::Kt)
            && self.syllables[index]
                .duration_cs
                .saturating_add(self.syllables[index + 1].duration_cs)
                == old_dur_cs
        {
            let mid = self.boundaries_ms[index]
                .saturating_add(i64::from(self.syllables[index].duration_cs) * 10);
            self.boundaries_ms.insert(index + 1, mid);
        } else if old_kind == Some(KaraokeKind::Kt) {
            let old_start_ms = self.boundaries_ms[index];
            let old_end_ms = self.boundaries_ms[index + 1];
            finish_split_kt(self, index, old_start_ms, old_end_ms);
        } else {
            self.rebuild_boundaries();
        }
        if self.active_syllable > index {
            self.active_syllable += 1;
        }
        self.mark_draft_changed();
        Ok(())
    }

    /// Returns the nearest valid character split offset strictly inside syllable `index`
    /// around `target_char`, treating base + combining marks, ZWJ sequences,
    /// regional-indicator pairs, skin tones, and `\N`/`\n`/`\h` escapes as single units.
    /// Ties go to the left; returns `None` if the syllable has no inner boundary.
    #[must_use]
    pub fn snap_split_char_offset(&self, index: usize, target_char: usize) -> Option<usize> {
        let syl = self.syllables.get(index)?;
        let text = &syl.text;
        if text.is_ascii() {
            let len = text.len();
            if len < 2 {
                return None;
            }
            let bytes = text.as_bytes();
            let target = target_char.clamp(1, len - 1);
            let is_valid = |off: usize| -> bool {
                off > 0
                    && off < len
                    && !(bytes[off - 1] == b'\\' && matches!(bytes[off], b'N' | b'n' | b'h'))
            };
            if is_valid(target) {
                return Some(target);
            }
            if is_valid(target - 1) {
                return Some(target - 1);
            }
            if is_valid(target + 1) {
                return Some(target + 1);
            }
            return None;
        }

        let mut best_left: Option<usize> = None;
        let mut best_right: Option<usize> = None;
        let mut prev_was_backslash = false;
        let mut prev_was_zwj = false;
        let mut ri_run: usize = 0;

        for (char_idx, ch) in text.chars().enumerate() {
            if char_idx > 0 {
                let invalid = (prev_was_backslash && matches!(ch, 'N' | 'n' | 'h'))
                    || is_combining_mark(ch)
                    || prev_was_zwj
                    || (is_regional_indicator(ch) && ri_run % 2 == 1);
                if !invalid {
                    if char_idx <= target_char {
                        best_left = Some(char_idx);
                    } else {
                        best_right = Some(char_idx);
                        break;
                    }
                }
            }
            prev_was_backslash = ch == '\\';
            prev_was_zwj = ch == '\u{200D}';
            if is_regional_indicator(ch) {
                ri_run += 1;
            } else {
                ri_run = 0;
            }
        }

        match (best_left, best_right) {
            (Some(l), Some(r)) => {
                if target_char - l <= r - target_char {
                    Some(l)
                } else {
                    Some(r)
                }
            }
            (Some(l), None) => Some(l),
            (None, Some(r)) => Some(r),
            (None, None) => None,
        }
    }

    /// Joins syllables `start_index..=end_index` into one syllable (delegates to
    /// [`ass_tools::merge_syllables`]) and updates boundaries.
    ///
    /// # Errors
    /// Returns [`KaraokeTimingError`] if the range is invalid.
    pub fn join_range(
        &mut self,
        start_index: usize,
        end_index: usize,
    ) -> Result<(), KaraokeTimingError> {
        if end_index >= self.syllables.len() || start_index > end_index {
            return Err(syllable_oob_err(end_index, self.syllables.len()));
        }
        let all_non_kt = self.syllables[start_index..=end_index]
            .iter()
            .all(|s| s.kind != Some(KaraokeKind::Kt));
        let end_ms = self.boundaries_ms[end_index + 1];
        let old_span_ms = end_ms - self.boundaries_ms[start_index];
        if !merge_syllables(&mut self.syllables, start_index, end_index) {
            return Err(merge_err(start_index, end_index));
        }
        self.dragging_boundary = None;
        self.last_snap_idx = 0;
        if self.active_syllable > end_index {
            self.active_syllable -= end_index - start_index;
        } else if self.active_syllable >= start_index {
            self.active_syllable = start_index;
        }
        if all_non_kt
            && self.syllables[start_index].kind != Some(KaraokeKind::Kt)
            && i64::from(self.syllables[start_index].duration_cs) * 10 == old_span_ms
        {
            self.boundaries_ms.drain(start_index + 1..=end_index);
        } else {
            fix_join_duration_and_boundaries_cold(self, start_index, end_ms, old_span_ms);
        }
        self.mark_draft_changed();
        Ok(())
    }

    /// Switches the karaoke tag type (`\k`, `\kf`, `\ko`, `\K`, `\kt`) for one syllable or all
    /// syllables, converting centisecond values cleanly between relative durations and absolute
    /// `\kt` line offsets. No-op switches preserve `raw_original` and do not mark `dirty`.
    ///
    /// # Errors
    /// Returns [`KaraokeTimingError::SyllableOutOfBounds`] if `target_syllable` is out of range.
    pub fn set_tag_type(
        &mut self,
        kind: KaraokeKind,
        target_syllable: Option<usize>,
    ) -> Result<(), KaraokeTimingError> {
        let mut changed = false;
        if let Some(idx) = target_syllable {
            if idx >= self.syllables.len() {
                return Err(KaraokeTimingError::SyllableOutOfBounds {
                    index: idx,
                    count: self.syllables.len(),
                });
            }
            let start_ms = self.boundaries_ms[idx];
            let end_ms = self.boundaries_ms[idx + 1];
            let syl = &mut self.syllables[idx];
            if syl.kind != Some(kind) {
                let dur_cs = if kind == KaraokeKind::Kt {
                    ms_diff_to_cs(end_ms - self.line_start_ms)
                } else {
                    ms_diff_to_cs(end_ms - start_ms)
                };
                syl.kind = Some(kind);
                syl.set_duration_cs(dur_cs);
                changed = true;
            }
        } else {
            for (idx, syl) in self.syllables.iter_mut().enumerate() {
                if syl.kind.is_some() && syl.kind != Some(kind) {
                    let start_ms = self.boundaries_ms[idx];
                    let end_ms = self.boundaries_ms[idx + 1];
                    let dur_cs = if kind == KaraokeKind::Kt {
                        ms_diff_to_cs(end_ms - self.line_start_ms)
                    } else {
                        ms_diff_to_cs(end_ms - start_ms)
                    };
                    syl.kind = Some(kind);
                    syl.set_duration_cs(dur_cs);
                    changed = true;
                }
            }
        }
        if changed {
            self.rebuild_boundaries();
            self.mark_draft_changed();
        }
        Ok(())
    }

    /// Playback range `(start_ms, end_ms)` for a single syllable.
    #[must_use]
    pub fn play_syllable_range(&self, index: usize) -> Option<(i64, i64)> {
        if index >= self.syllables.len() {
            return None;
        }
        Some((self.boundaries_ms[index], self.boundaries_ms[index + 1]))
    }

    /// Rebuilds the ASS event text and returns an atomic [`EditCommand`] if changed,
    /// widening `event.end` cleanly when syllable boundaries extend past the original line end.
    #[must_use]
    pub fn commit(&mut self, original_text: &str) -> Option<EditCommand> {
        let mut new_text = String::with_capacity(
            original_text
                .len()
                .saturating_add(16)
                .max(self.syllables.len().saturating_mul(12)),
        );
        rebuild_karaoke_line_into(&self.syllables, &mut new_text);
        if !self.extradata_prefix.is_empty() {
            new_text.insert_str(0, &self.extradata_prefix);
        }
        self.dirty = false;

        let final_end_ms = self
            .boundaries_ms
            .last()
            .copied()
            .unwrap_or(self.line_end_ms);
        let start_t =
            AssTime::from_ms_rounded(u64::try_from(self.line_start_ms.max(0)).unwrap_or(0));
        let old_end_t =
            AssTime::from_ms_rounded(u64::try_from(self.line_end_ms.max(0)).unwrap_or(0));
        let new_end_t = AssTime::from_ms_rounded(u64::try_from(final_end_ms.max(0)).unwrap_or(0));
        let widen_end = final_end_ms > self.line_end_ms && new_end_t > old_end_t;

        let text_cmd = (new_text != original_text).then(|| EditCommand::ModifyEventText {
            index: self.line_index,
            before: original_text.to_owned(),
            after: new_text,
        });

        if widen_end {
            self.line_end_ms = new_end_t.as_ms().cast_signed();
            let time_cmd = EditCommand::ModifyEventTime(EventTimeChange {
                index: self.line_index,
                before_start: start_t,
                before_end: old_end_t,
                after_start: start_t,
                after_end: new_end_t,
            });
            match text_cmd {
                Some(tc) => Some(EditCommand::Batch(vec![tc, time_cmd])),
                None => Some(time_cmd),
            }
        } else {
            text_cmd
        }
    }

    /// Whether uncommitted karaoke edits exist.
    #[must_use]
    pub const fn is_dirty(&self) -> bool {
        self.dirty
    }

    #[inline]
    fn mark_draft_changed(&mut self) {
        self.dirty = true;
        self.draft_revision.edits = self.draft_revision.edits.wrapping_add(1);
    }

    /// Identifies the actual uncommitted edit, including across controller replacement.
    #[must_use]
    pub const fn draft_revision(&self) -> Option<(u64, u64)> {
        if self.is_dirty() {
            Some((self.draft_revision.controller, self.draft_revision.edits))
        } else {
            None
        }
    }

    /// Event row index bound to this controller.
    #[must_use]
    pub const fn line_index(&self) -> usize {
        self.line_index
    }

    /// Line start timestamp in ms.
    #[must_use]
    pub const fn line_start_ms(&self) -> i64 {
        self.line_start_ms
    }

    /// Line end timestamp in ms.
    #[must_use]
    pub const fn line_end_ms(&self) -> i64 {
        self.line_end_ms
    }

    /// Rebuilds the current syllable state into ASS `Text` without clearing `dirty`.
    #[must_use]
    pub fn rebuild_text(&self) -> String {
        let mut out = String::with_capacity(
            self.extradata_prefix
                .len()
                .saturating_add(self.syllables.len().saturating_mul(12)),
        );
        rebuild_karaoke_line_into(&self.syllables, &mut out);
        if !self.extradata_prefix.is_empty() {
            out.insert_str(0, &self.extradata_prefix);
        }
        out
    }

    fn rebuild_boundaries(&mut self) {
        self.boundaries_ms.clear();
        self.boundaries_ms.reserve(self.syllables.len() + 1);
        let mut t = self.line_start_ms;
        self.boundaries_ms.push(t);
        for s in &self.syllables {
            if s.kind == Some(KaraokeKind::Kt) {
                t = self
                    .line_start_ms
                    .saturating_add(i64::from(s.duration_cs) * 10);
            } else {
                t = t.saturating_add(i64::from(s.duration_cs) * 10);
            }
            self.boundaries_ms.push(t);
        }
    }
}
#[inline]
const fn is_regional_indicator(ch: char) -> bool {
    matches!(ch, '\u{1F1E6}'..='\u{1F1FF}')
}

#[inline]
const fn is_combining_mark(ch: char) -> bool {
    if ch.is_ascii() {
        return false;
    }
    matches!(
        ch,
        '\u{0300}'..='\u{036F}'
            | '\u{1AB0}'..='\u{1AFF}'
            | '\u{1DC0}'..='\u{1DFF}'
            | '\u{20D0}'..='\u{20FF}'
            | '\u{3099}'..='\u{309A}'
            | '\u{FE00}'..='\u{FE0F}'
            | '\u{FE20}'..='\u{FE2F}'
            | '\u{1F3FB}'..='\u{1F3FF}'
            | '\u{E0100}'..='\u{E01EF}'
            | '\u{200D}'
            | '\u{1160}'..='\u{11FF}'
            | '\u{D7B0}'..='\u{D7FF}'
            | '\u{0E31}'
            | '\u{0E34}'..='\u{0E3A}'
            | '\u{0E47}'..='\u{0E4E}'
            | '\u{0EB1}'
            | '\u{0EB4}'..='\u{0EBC}'
            | '\u{0EC8}'..='\u{0ECD}'
            | '\u{17B4}'..='\u{17D3}'
            | '\u{17DD}'
            | '\u{0900}'..='\u{0903}'
            | '\u{093A}'..='\u{094F}'
            | '\u{0951}'..='\u{0957}'
            | '\u{0962}'..='\u{0963}'
            | '\u{0981}'..='\u{0983}'
            | '\u{09BC}'
            | '\u{09BE}'..='\u{09C4}'
            | '\u{09C7}'..='\u{09C8}'
            | '\u{09CB}'..='\u{09CD}'
            | '\u{09D7}'
            | '\u{09E2}'..='\u{09E3}'
            | '\u{0A01}'..='\u{0A03}'
            | '\u{0A3C}'
            | '\u{0A3E}'..='\u{0A4D}'
            | '\u{0A51}'
            | '\u{0A70}'..='\u{0A71}'
            | '\u{0A75}'
            | '\u{0A81}'..='\u{0A83}'
            | '\u{0ABC}'
            | '\u{0ABE}'..='\u{0ACD}'
            | '\u{0AE2}'..='\u{0AE3}'
            | '\u{0B01}'..='\u{0B03}'
            | '\u{0B3C}'
            | '\u{0B3E}'..='\u{0B4D}'
            | '\u{0B55}'..='\u{0B57}'
            | '\u{0B62}'..='\u{0B63}'
            | '\u{0B82}'
            | '\u{0BBE}'..='\u{0BCD}'
            | '\u{0BD7}'
            | '\u{0C00}'..='\u{0C04}'
            | '\u{0C3C}'
            | '\u{0C3E}'..='\u{0C56}'
            | '\u{0C62}'..='\u{0C63}'
            | '\u{0C81}'..='\u{0C83}'
            | '\u{0CBC}'
            | '\u{0CBE}'..='\u{0CD6}'
            | '\u{0CE2}'..='\u{0CE3}'
            | '\u{0D00}'..='\u{0D03}'
            | '\u{0D3B}'..='\u{0D4E}'
            | '\u{0D57}'
            | '\u{0D62}'..='\u{0D63}'
            | '\u{0D81}'..='\u{0D83}'
            | '\u{0DCA}'
            | '\u{0DCF}'..='\u{0DDF}'
            | '\u{0DF2}'..='\u{0DF3}'
            | '\u{102B}'..='\u{103E}'
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use ass_core::AssTime;

    fn assert_matches_full_rebuild(ctrl: &KaraokeTimingController) {
        let mut rebuilt = ctrl.clone();
        rebuilt.rebuild_boundaries();
        assert_eq!(
            ctrl.boundaries_ms(),
            rebuilt.boundaries_ms(),
            "incremental boundaries diverged from full rebuild"
        );
    }

    #[test]
    fn w19_g4_t04_split_join_preserve_active_text_and_follow_a_merged_range() {
        let ev = AssEvent::dialogue(
            AssTime::from_cs(0),
            AssTime::from_cs(400),
            r"{\k100}first{\k100}second{\k100}third{\k100}last",
        );
        let mut ctrl = KaraokeTimingController::from_event(0, &ev);
        ctrl.set_active_syllable(2);
        ctrl.split_at(0, 2).expect("split before active");
        assert_eq!(ctrl.active_syllable(), 3);
        ctrl.join_range(0, 1).expect("join before active");
        assert_eq!(ctrl.active_syllable(), 2);
        assert_eq!(
            ctrl.syllable(ctrl.active_syllable()).expect("active").text,
            "third"
        );
        ctrl.join_range(1, 2).expect("merge active");
        assert_eq!(ctrl.active_syllable(), 1);
        assert_eq!(ctrl.syllable(1).expect("merged").text, "secondthird");
        assert_matches_full_rebuild(&ctrl);
    }

    #[test]
    fn drag_split_join_tag_switch_and_commit() {
        let ev = AssEvent::dialogue(
            AssTime::from_cs(100), // 1000 ms
            AssTime::from_cs(200), // 2000 ms
            r"{\k40}ka{\k60}raoke",
        );
        let mut ctrl = KaraokeTimingController::from_event(0, &ev);
        assert_eq!(ctrl.syllable_count(), 2);
        assert_eq!(ctrl.boundaries_ms(), &[1000, 1400, 2000]);

        // Drag boundary 1 (between "ka" and "raoke") to 1500 ms
        ctrl.begin_drag_boundary(1).expect("begin");
        let snapped = ctrl
            .update_drag_boundary(1505, &[1500], 20, false)
            .expect("drag");
        assert_eq!(snapped, 1500);
        assert_matches_full_rebuild(&ctrl);
        ctrl.end_drag_boundary();
        assert_eq!(ctrl.syllable(0).expect("s0").duration_cs, 50);
        assert_eq!(ctrl.syllable(1).expect("s1").duration_cs, 50);

        // Split "raoke" at char offset 2 -> "ra" + "oke"
        ctrl.split_at(1, 2).expect("split");
        assert_matches_full_rebuild(&ctrl);
        assert_eq!(ctrl.syllable_count(), 3);
        assert_eq!(ctrl.syllable(1).expect("s1").text, "ra");
        assert_eq!(ctrl.syllable(2).expect("s2").text, "oke");

        // No-op switch to \k does not mark dirty when clean; actual switch to \kf does
        let _ = ctrl.commit(ev.text());
        assert!(!ctrl.is_dirty());
        ctrl.set_tag_type(KaraokeKind::K, Some(0)).expect("noop");
        assert!(!ctrl.is_dirty());

        // Switch all tags to \kf
        ctrl.set_tag_type(KaraokeKind::Kf, None).expect("tag");
        assert!(ctrl.is_dirty());
        assert_matches_full_rebuild(&ctrl);

        // Join syllables 1 and 2 back together
        ctrl.join_range(1, 2).expect("join");
        assert_matches_full_rebuild(&ctrl);
        assert_eq!(ctrl.syllable_count(), 2);

        let cmd = ctrl.commit(ev.text()).expect("dirty commit");
        let EditCommand::ModifyEventText { after, .. } = cmd else {
            panic!("expected ModifyEventText");
        };
        assert_eq!(after, r"{\kf50}ka{\kf50}raoke");
    }

    #[test]
    fn drag_adjacent_to_kt_preserves_absolute_offsets() {
        let ev = AssEvent::dialogue(
            AssTime::from_cs(0),
            AssTime::from_cs(100),
            r"{\k30}a{\kt80}b{\k20}c",
        );
        let mut ctrl = KaraokeTimingController::from_event(0, &ev);
        assert_eq!(ctrl.boundaries_ms(), &[0, 300, 800, 1000]);

        // Dragging boundary 2 (the `\kt80` syllable's own boundary) from 800 -> 700 sets `\kt70`
        // (absolute from line_start_ms) and updates `\k20` -> `\k30`.
        ctrl.begin_drag_boundary(2).expect("begin 2");
        assert_eq!(ctrl.update_drag_boundary(700, &[], 0, true), Some(700));
        assert_matches_full_rebuild(&ctrl);
        ctrl.end_drag_boundary();
        assert_eq!(ctrl.syllable(1).expect("s1").duration_cs, 70);
        assert_eq!(ctrl.syllable(2).expect("s2").duration_cs, 30);

        // Dragging boundary 1 (left of `\kt70`) from 300 -> 400 updates `\k30` -> `\k40`
        // without corrupting `\kt70`.
        ctrl.begin_drag_boundary(1).expect("begin 1");
        assert_eq!(ctrl.update_drag_boundary(400, &[], 0, true), Some(400));
        assert_matches_full_rebuild(&ctrl);
        ctrl.end_drag_boundary();
        assert_eq!(ctrl.syllable(0).expect("s0").duration_cs, 40);
        assert_eq!(ctrl.syllable(1).expect("s1").duration_cs, 70);
    }

    #[test]
    fn find_snap_pos_matches_partition_point_across_jumps_and_duplicates() {
        let ev = AssEvent::dialogue(
            AssTime::from_cs(0),
            AssTime::from_cs(100),
            r"{\k50}a{\k50}b",
        );
        let mut ctrl = KaraokeTimingController::from_event(0, &ev);
        let targets = [100i64, 200, 200, 350, 500, 900];
        for cand in [0, 100, 150, 200, 250, 500, 900, 1000, 350, 200, 50] {
            assert_eq!(
                ctrl.find_snap_pos(&targets, cand),
                targets.partition_point(|&t| t < cand)
            );
        }
    }

    #[test]
    fn split_at_uses_unicode_char_offset_for_cjk_and_vietnamese() {
        let ev = AssEvent::dialogue(AssTime::from_cs(0), AssTime::from_cs(60), r"{\k60}さくら");
        let mut ctrl = KaraokeTimingController::from_event(0, &ev);
        ctrl.split_at(0, 1).expect("split cjk");
        assert_matches_full_rebuild(&ctrl);
        assert_eq!(ctrl.syllable(0).expect("s0").text, "さ");
        assert_eq!(ctrl.syllable(1).expect("s1").text, "くら");

        let ev2 = AssEvent::dialogue(
            AssTime::from_cs(0),
            AssTime::from_cs(50),
            r"{\k50}ありがとう",
        );
        let mut ctrl2 = KaraokeTimingController::from_event(0, &ev2);
        ctrl2.split_at(0, 3).expect("split 5-char cjk");
        assert_matches_full_rebuild(&ctrl2);
        assert_eq!(ctrl2.syllable(0).expect("s0").text, "ありが");
        assert_eq!(ctrl2.syllable(1).expect("s1").text, "とう");
    }

    #[test]
    fn drag_on_leading_untimed_syllable_preserves_total_duration() {
        let ev = AssEvent::dialogue(
            AssTime::from_cs(0),
            AssTime::from_cs(50),
            r"Hello{\k50}world",
        );
        let mut ctrl = KaraokeTimingController::from_event(0, &ev);
        ctrl.begin_drag_boundary(1).expect("begin");
        let pos = ctrl.update_drag_boundary(200, &[], 0, true).expect("drag");
        assert_eq!(pos, 200);
        assert_matches_full_rebuild(&ctrl);
        ctrl.end_drag_boundary();
        let cmd = ctrl.commit(ev.text()).expect("commit");
        let EditCommand::ModifyEventText { after, .. } = cmd else {
            panic!("expected ModifyEventText");
        };
        assert_eq!(after, r"{\k20}Hello{\k30}world");
    }

    #[test]
    fn join_range_during_active_drag_does_not_panic() {
        let ev = AssEvent::dialogue(
            AssTime::from_cs(0),
            AssTime::from_cs(90),
            r"{\k30}a{\k30}b{\k30}c",
        );
        let mut ctrl = KaraokeTimingController::from_event(0, &ev);
        ctrl.begin_drag_boundary(2).expect("begin");
        ctrl.join_range(1, 2).expect("join");
        assert_matches_full_rebuild(&ctrl);
        assert_eq!(ctrl.update_drag_boundary(400, &[], 0, true), None);
    }

    #[test]
    fn kt_out_of_order_guard_last_end_drag_and_split_escape_safety() {
        // Out-of-order \kt does not panic on clamp.
        let ev_kt = AssEvent::dialogue(
            AssTime::from_cs(0),
            AssTime::from_cs(100),
            r"{\kt50}a{\kt80}b{\kt10}c",
        );
        let mut ctrl_kt = KaraokeTimingController::from_event(0, &ev_kt);
        ctrl_kt.begin_drag_boundary(2).expect("begin");
        assert_eq!(ctrl_kt.update_drag_boundary(300, &[], 0, true), None);

        // Dragging last syllable's end boundary updates its duration cleanly.
        let ev_last = AssEvent::dialogue(
            AssTime::from_cs(0),
            AssTime::from_cs(100),
            r"{\k30}a{\k40}b",
        );
        let mut ctrl_last = KaraokeTimingController::from_event(0, &ev_last);
        ctrl_last.begin_drag_boundary(2).expect("begin last end");
        let pos = ctrl_last
            .update_drag_boundary(900, &[], 0, true)
            .expect("drag last");
        assert_eq!(pos, 900);
        assert_matches_full_rebuild(&ctrl_last);
        assert_eq!(ctrl_last.syllable(1).expect("s1").duration_cs, 60);

        // split_at refuses to split inside \N, combining dakuten, or ZWJ emoji sequence.
        let ev_esc = AssEvent::dialogue(AssTime::from_cs(0), AssTime::from_cs(50), r"{\k50}a\Nb");
        let mut ctrl_esc = KaraokeTimingController::from_event(0, &ev_esc);
        assert!(ctrl_esc.split_at(0, 2).is_err());

        let ev_dakuten = AssEvent::dialogue(
            AssTime::from_cs(0),
            AssTime::from_cs(50),
            "{\\k50}か\u{3099}き",
        );
        let mut ctrl_dak = KaraokeTimingController::from_event(0, &ev_dakuten);
        assert!(ctrl_dak.split_at(0, 1).is_err());
    }

    #[test]
    fn incremental_boundary_updates_match_full_rebuild_across_edge_cases() {
        // 1. Zero-duration syllables, negative pointer_ms, past-end pointer_ms, snapping.
        let ev = AssEvent::dialogue(
            AssTime::from_cs(100),
            AssTime::from_cs(250),
            r"{\k0}a{\k50}bc{\k0}de{\k50}fg",
        );
        let mut ctrl = KaraokeTimingController::from_event(0, &ev);
        assert_matches_full_rebuild(&ctrl);
        let snaps = [900, 1000, 1200, 1200, 1500, 2200, 2500];

        for b in 1..=ctrl.syllable_count() {
            ctrl.begin_drag_boundary(b).expect("begin");
            for &ptr in &[-500, 0, 1000, 1195, 1347, 1500, 2204, 99999] {
                let _ = ctrl.update_drag_boundary(ptr, &snaps, 20, false);
                assert_matches_full_rebuild(&ctrl);
                let _ = ctrl.update_drag_boundary(ptr, &[], 0, true);
                assert_matches_full_rebuild(&ctrl);
            }
            ctrl.end_drag_boundary();
        }

        // 2. Split & join sequence including Unicode Vietnamese + rejected single-element join.
        let ev_uni = AssEvent::dialogue(
            AssTime::from_cs(0),
            AssTime::from_cs(120),
            r"{\k40}Tiếng{\k40}Việt{\k40}Nam",
        );
        let mut ctrl_uni = KaraokeTimingController::from_event(0, &ev_uni);
        ctrl_uni.split_at(0, 2).expect("split vn");
        assert_matches_full_rebuild(&ctrl_uni);
        ctrl_uni.split_at(2, 2).expect("split vn 2");
        assert_matches_full_rebuild(&ctrl_uni);
        ctrl_uni.join_range(1, 3).expect("join middle");
        assert_matches_full_rebuild(&ctrl_uni);
        assert!(ctrl_uni.join_range(0, 0).is_err());
        assert_matches_full_rebuild(&ctrl_uni);

        // 3. Large duration where diff_ms exceeds u32::MAX must not truncate to 0 cs.
        let ev_huge = AssEvent::dialogue(
            AssTime::from_cs(0),
            AssTime::from_cs(100),
            r"{\k500000000}a{\k500000000}b",
        );
        let mut ctrl_huge = KaraokeTimingController::from_event(0, &ev_huge);
        assert_matches_full_rebuild(&ctrl_huge);
        ctrl_huge.begin_drag_boundary(1).expect("begin huge");
        // Drag to 4_500_000_000 ms (450_000_000 cs, > u32::MAX ms = 4_294_967_295)
        let moved = ctrl_huge
            .update_drag_boundary(4_500_000_000, &[], 0, true)
            .expect("drag huge");
        assert_eq!(moved, 4_500_000_000);
        assert_eq!(ctrl_huge.syllable(0).expect("s0").duration_cs, 450_000_000);
        assert_eq!(ctrl_huge.syllable(1).expect("s1").duration_cs, 550_000_000);
        assert_matches_full_rebuild(&ctrl_huge);
    }

    #[test]
    fn shift_drag_ripples_subsequent_syllables_and_preserves_durations() {
        let ev = AssEvent::dialogue(
            AssTime::from_cs(100), // 1000 ms
            AssTime::from_cs(250), // 2500 ms
            r"{\k30}a{\k40}b{\k50}c",
        );
        let mut ctrl = KaraokeTimingController::from_event(0, &ev);
        assert_eq!(ctrl.boundaries_ms(), &[1000, 1300, 1700, 2200]);

        // Default drag (shift_subsequent=false) preserves neighbor sum (30 + 40 = 70 cs).
        ctrl.begin_drag_boundary(1).expect("begin");
        assert_eq!(
            ctrl.update_drag_boundary_shift(1500, &[], 0, true, false),
            Some(1500)
        );
        assert_eq!(ctrl.boundaries_ms(), &[1000, 1500, 1700, 2200]);
        assert_eq!(ctrl.syllable(0).expect("s0").duration_cs, 50);
        assert_eq!(ctrl.syllable(1).expect("s1").duration_cs, 20);
        assert_eq!(ctrl.syllable(2).expect("s2").duration_cs, 50);
        assert_matches_full_rebuild(&ctrl);

        // Shift drag (shift_subsequent=true) ripples boundary 2 & 3 by +200 ms, preserving s1=20 cs & s2=50 cs!
        assert_eq!(
            ctrl.update_drag_boundary_shift(1700, &[], 0, true, true),
            Some(1700)
        );
        assert_eq!(ctrl.boundaries_ms(), &[1000, 1700, 1900, 2400]);
        assert_eq!(ctrl.syllable(0).expect("s0").duration_cs, 70);
        assert_eq!(ctrl.syllable(1).expect("s1").duration_cs, 20);
        assert_eq!(ctrl.syllable(2).expect("s2").duration_cs, 50);
        assert_matches_full_rebuild(&ctrl);
        ctrl.end_drag_boundary();
    }

    #[test]
    fn w14_p2_146_shift_drag_across_kt_and_commit_widens_end() {
        // 1) Negative Shift-drag across `\kt` clamping below line_start_ms keeps running cursor
        //    identical to `rebuild_boundaries()`.
        let ev = AssEvent::dialogue(
            AssTime::from_cs(100), // 1000 ms
            AssTime::from_cs(160), // 1600 ms
            r"{\k40}a{\kt20}b{\k40}c",
        );
        let mut ctrl = KaraokeTimingController::from_event(0, &ev);
        assert_eq!(ctrl.boundaries_ms(), &[1000, 1400, 1200, 1600]);
        ctrl.begin_drag_boundary(1).expect("begin 1");
        assert_eq!(
            ctrl.update_drag_boundary_shift(1100, &[], 0, true, true),
            Some(1100)
        );
        assert_eq!(ctrl.boundaries_ms(), &[1000, 1100, 1000, 1400]);
        assert_eq!(ctrl.syllable(0).expect("s0").duration_cs, 10);
        assert_eq!(ctrl.syllable(1).expect("s1").duration_cs, 0);
        assert_eq!(ctrl.syllable(2).expect("s2").duration_cs, 40);
        assert_matches_full_rebuild(&ctrl);

        // 2) Positive Shift-drag pushing final boundary past original `event.end` widens end on commit().
        assert_eq!(
            ctrl.update_drag_boundary_shift(1700, &[], 0, true, true),
            Some(1700)
        );
        ctrl.end_drag_boundary();
        assert_matches_full_rebuild(&ctrl);
        let final_end = *ctrl.boundaries_ms().last().expect("last boundary");
        assert!(final_end > 1600);
        let mut script = ass_core::ScriptFile::new_default();
        script.ensure_events_section_mut().push_event(ev.clone());
        let cmd = ctrl.commit(ev.text()).expect("commit");
        cmd.apply(&mut script).expect("apply commit");
        let updated = script
            .events_section()
            .expect("ev")
            .get_event(0)
            .expect("e0");
        assert_eq!(updated.end().as_ms().cast_signed(), final_end);
    }

    #[test]
    fn h09_08_from_event_preserves_mid_word_inline_tags_when_initializing_non_karaoke_line() {
        let ev = AssEvent::dialogue(
            AssTime::from_cs(100), // 1000 ms
            AssTime::from_cs(200), // 2000 ms
            r"{\an8}Hel{\b1}lo",
        );
        let mut ctrl = KaraokeTimingController::from_event(0, &ev);
        assert_eq!(ctrl.syllable_count(), 1);
        assert_eq!(ctrl.syllable(0).expect("s0").text, "Hello");
        assert_eq!(ctrl.syllable(0).expect("s0").duration_cs, 100);

        let cmd = ctrl.commit(ev.text()).expect("initialized commit");
        let EditCommand::ModifyEventText { after, .. } = cmd else {
            panic!("expected ModifyEventText");
        };
        assert_eq!(after, r"{\k100}{\an8}Hel{\b1}lo");
    }

    #[test]
    fn opus2_from_event_with_text_preserves_amend_draft_and_dirty_flag() {
        // Stale event on disk has "Hello", uncommitted EditBox draft has "Hello world".
        let ev = AssEvent::dialogue(AssTime::from_cs(0), AssTime::from_cs(100), "Hello");
        let mut ctrl = KaraokeTimingController::from_event_with_text(0, &ev, "Hello world");
        assert!(!ctrl.is_dirty());
        assert_eq!(ctrl.line_index(), 0);
        assert_eq!(ctrl.line_start_ms(), 0);
        assert_eq!(ctrl.syllable(0).expect("s0").text, "Hello world");

        ctrl.split_at(0, 3).expect("split draft");
        assert!(ctrl.is_dirty());
        let rebuilt = ctrl.rebuild_text();
        assert!(ctrl.is_dirty(), "rebuild_text must not clear is_dirty()");
        assert!(rebuilt.contains("world"));

        let cmd = ctrl.commit("Hello world").expect("commit");
        assert!(!ctrl.is_dirty());
        let EditCommand::ModifyEventText { after, .. } = cmd else {
            panic!("expected ModifyEventText");
        };
        assert_eq!(after, r"{\k27}Hel{\k73}lo world");
    }

    #[test]
    fn opus31_inline_tag_position_and_kt_conversions_stay_exact() {
        // 1) Dragging last syllable boundary on `{\k80}ab{\b1}cd` -> `{\k90}ab{\b1}cd`.
        let ev_inline = AssEvent::dialogue(
            AssTime::from_cs(0),
            AssTime::from_cs(90),
            r"{\k80}ab{\b1}cd",
        );
        let mut ctrl_inline =
            KaraokeTimingController::from_event_with_text(0, &ev_inline, ev_inline.text());
        ctrl_inline.begin_drag_boundary(1).expect("begin");
        assert_eq!(
            ctrl_inline.update_drag_boundary(900, &[], 0, true),
            Some(900)
        );
        ctrl_inline.end_drag_boundary();
        let EditCommand::ModifyEventText { after, .. } =
            ctrl_inline.commit(ev_inline.text()).expect("commit inline")
        else {
            panic!("expected ModifyEventText");
        };
        assert_eq!(after, r"{\k90}ab{\b1}cd");

        // 2) Joining `{\kt30}A{\kt80}B` yields `{\kt80}AB`.
        let ev_kt = AssEvent::dialogue(
            AssTime::from_cs(0),
            AssTime::from_cs(100),
            r"{\kt30}A{\kt80}B",
        );
        let mut ctrl_join = KaraokeTimingController::from_event_with_text(0, &ev_kt, ev_kt.text());
        ctrl_join.join_range(0, 1).expect("join kt");
        assert_matches_full_rebuild(&ctrl_join);
        assert_eq!(ctrl_join.rebuild_text(), r"{\kt80}AB");

        // 3) Converting `{\kt30}A{\kt80}B` to `\kf` yields `{\kf30}A{\kf50}B`, and converting
        //    back to `\kt` recovers `{\kt30}A{\kt80}B` with unchanged boundaries.
        let mut ctrl_conv = KaraokeTimingController::from_event_with_text(0, &ev_kt, ev_kt.text());
        assert_eq!(ctrl_conv.boundaries_ms(), &[0, 300, 800]);
        ctrl_conv
            .set_tag_type(KaraokeKind::Kf, None)
            .expect("to kf");
        assert_matches_full_rebuild(&ctrl_conv);
        assert_eq!(ctrl_conv.boundaries_ms(), &[0, 300, 800]);
        assert_eq!(ctrl_conv.rebuild_text(), r"{\kf30}A{\kf50}B");

        ctrl_conv
            .set_tag_type(KaraokeKind::Kt, None)
            .expect("to kt");
        assert_matches_full_rebuild(&ctrl_conv);
        assert_eq!(ctrl_conv.boundaries_ms(), &[0, 300, 800]);
        assert_eq!(ctrl_conv.rebuild_text(), r"{\kt30}A{\kt80}B");
    }
    #[test]
    fn t05_split_at_rejects_flag_emoji_jamo_sea_indic_and_marks() {
        let ev = AssEvent::dialogue(
            AssTime::from_cs(0),
            AssTime::from_cs(600),
            "{\\k100}\u{1F1EF}\u{1F1F5}\u{1F1FA}\u{1F1F8}{\\k100}\u{1100}\u{1161}\u{11A8}{\\k100}\u{0E01}\u{0E49}{\\k100}\u{0EA5}\u{0EC8}{\\k100}\u{1780}\u{17B6}{\\k100}\u{0915}\u{093E}",
        );
        let mut ctrl = KaraokeTimingController::from_event(0, &ev);
        assert!(
            ctrl.split_at(0, 1).is_err(),
            "must not split inside flag emoji pair"
        );
        assert!(
            ctrl.split_at(0, 3).is_err(),
            "must not split inside second flag emoji pair"
        );
        assert!(ctrl.split_at(1, 1).is_err(), "must not split Hangul L|V");
        assert!(ctrl.split_at(1, 2).is_err(), "must not split Hangul LV|T");
        assert!(
            ctrl.split_at(2, 1).is_err(),
            "must not split Thai base|tone"
        );
        assert!(ctrl.split_at(3, 1).is_err(), "must not split Lao base|tone");
        assert!(
            ctrl.split_at(4, 1).is_err(),
            "must not split Khmer base|vowel"
        );
        assert!(
            ctrl.split_at(5, 1).is_err(),
            "must not split Indic base|vowel"
        );
        ctrl.split_at(0, 2)
            .expect("split between two flag emojis must succeed");
        assert_eq!(ctrl.syllable(0).expect("s0").text, "\u{1F1EF}\u{1F1F5}");
        assert_eq!(ctrl.syllable(1).expect("s1").text, "\u{1F1FA}\u{1F1F8}");
    }
    #[test]
    fn t05_snap_split_char_offset_handles_clusters_ties_and_single_units() {
        let ev = AssEvent::dialogue(
            AssTime::from_cs(0),
            AssTime::from_cs(800),
            "{\\k100}a\u{0301}b{\\k100}a\u{0301}{\\k100}x\\Ny{\\k100}\\N{\\k100}\u{1F469}\u{200D}\u{1F52C}z{\\k100}\u{1F44D}\u{1F3FD}w{\\k100}\u{1F1EF}\u{1F1F5}\u{1F1FA}\u{1F1F8}{\\k100}ab\\Ncd",
        );
        let mut ctrl = KaraokeTimingController::from_event(0, &ev);
        // 0: "a\\u{0301}b" -> valid inner boundary is only 2
        assert_eq!(ctrl.snap_split_char_offset(0, 1), Some(2));
        // 1: "a\\u{0301}" -> single grapheme, no inner boundary
        assert_eq!(ctrl.snap_split_char_offset(1, 1), None);
        // 2: "x\\Ny" (x, \, N, y): valid boundaries are 1 (x|\Ny) and 3 (x\N|y). Target 2 ties -> left = 1!
        assert_eq!(ctrl.snap_split_char_offset(2, 2), Some(1));
        // 3: "\\N" -> single unit, no inner boundary
        assert_eq!(ctrl.snap_split_char_offset(3, 1), None);
        // 4: ZWJ sequence (3 chars) + "z" -> valid boundary is 3
        assert_eq!(ctrl.snap_split_char_offset(4, 1), Some(3));
        assert_eq!(ctrl.snap_split_char_offset(4, 2), Some(3));
        // 5: Skin tone (2 chars) + "w" -> valid boundary is 2
        assert_eq!(ctrl.snap_split_char_offset(5, 1), Some(2));
        // 6: Two flag emojis -> valid boundary is 2; target 1 ties between none on left and 2 on right -> 2; target 3 ties between 2 on left and none on right -> 2
        assert_eq!(ctrl.snap_split_char_offset(6, 1), Some(2));
        assert_eq!(ctrl.snap_split_char_offset(6, 3), Some(2));
        // 7: ASCII "ab\\Ncd" (a, b, \, N, c, d): target 3 is inside \N, ties between 2 (ab|\Ncd) and 4 (ab\N|cd) -> left = 2
        assert_eq!(ctrl.snap_split_char_offset(7, 3), Some(2));
        let off = ctrl.snap_split_char_offset(0, 1).expect("snap");
        ctrl.split_at(0, off).expect("split at snapped offset");
        assert_eq!(ctrl.syllable(0).expect("s0").text, "a\u{0301}");
        assert_eq!(ctrl.syllable(1).expect("s1").text, "b");
    }
}
