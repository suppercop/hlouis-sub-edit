//! High-performance view model for the subtitle grid supporting 200,000+ lines
//! (mirrors Aegisub `src/base_grid.cpp` and `src/selection_controller.cpp`).
//!
//! Uses a bitset selection model (O(N/64) select-all in ~1 µs), an interval-sweep overlap index
//! with incremental single-row updates (< 10 µs), O(1) Dialogue/Karaoke line-filter switching,
//! and allocation-free visible-row flag queries.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

pub use ass_core::FoldRange;
use ass_core::{AssEvent, EventKind, ScriptFile};
pub use line_class::{LineClass, LineClassIndex, LineFilter, StyleClassOverride};

/// Font metrics provider for computing grid row height.
pub trait FontMetrics {
    /// Height of one subtitle grid row in logical pixels.
    fn row_height(&self) -> f32;
}

/// Text width measurement provider for auto-sizing grid columns.
pub trait TextMeasure {
    /// Width of `text` in logical pixels.
    fn measure_width(&self, text: &str) -> f32;
}

/// Grid column identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GridColumn {
    LineNumber,
    Layer,
    Start,
    End,
    Cps,
    Style,
    Actor,
    Effect,
    MarginL,
    MarginR,
    MarginV,
    Text,
    Second,
}

/// Column visibility configuration (defaults show `Effect`, `L`, `R`, `V` and hide `Actor`/`Second`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct ColumnVisibility {
    pub line_number: bool,
    pub layer: bool,
    pub start: bool,
    pub end: bool,
    pub cps: bool,
    pub style: bool,
    pub actor: bool,
    pub effect: bool,
    pub margin_l: bool,
    pub margin_r: bool,
    pub margin_v: bool,
    pub text: bool,
    pub second: bool,
}

impl Default for ColumnVisibility {
    fn default() -> Self {
        Self {
            line_number: true,
            layer: true,
            start: true,
            end: true,
            cps: true,
            style: true,
            actor: true,
            effect: true,
            margin_l: true,
            margin_r: true,
            margin_v: true,
            text: true,
            second: false,
        }
    }
}

/// Keyboard navigation actions on the grid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyNav {
    Up,
    Down,
    PageUp,
    PageDown,
    Home,
    End,
}

/// Compact per-row visual state flags returned for visible rows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct RowFlags {
    pub row_index: usize,
    pub is_comment: bool,
    pub is_selected: bool,
    pub is_active: bool,
    pub is_overlapping: bool,
    pub is_visible_on_video_frame: bool,
}

/// Row timing + comment summary stored compactly (12 bytes/row = 2.4 MB for 200k lines).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RowTiming {
    pub start_cs: u32,
    pub end_cs: u32,
    pub is_comment: bool,
}

/// Exponential (galloping) partition point around `hint` on a sorted ascending `u64` slice.
/// Returns the exact same index as `slice.partition_point(|&x| x < key)`, but runs in
/// `O(log |pos - hint|)` with L1-cache locality when `hint` is near the answer.
#[inline]
fn partition_point_near(slice: &[u64], hint: usize, key: u64) -> usize {
    let len = slice.len();
    let mut lo = hint.min(len);
    if lo < len && slice[lo] < key {
        let mut step = 1usize;
        while lo.saturating_add(step) < len && slice[lo + step] < key {
            lo += step;
            step <<= 1;
        }
        let hi = lo.saturating_add(step).min(len);
        lo + slice[lo..hi].partition_point(|&x| x < key)
    } else {
        let mut hi = lo;
        let mut step = 1usize;
        while hi > step && slice[hi - step] >= key {
            hi -= step;
            step <<= 1;
        }
        let start = hi.saturating_sub(step);
        start + slice[start..hi].partition_point(|&x| x < key)
    }
}

/// Fast overlap index supporting full 200k-line rebuild (< 15 ms) and single-edit incremental
/// updates (< 10 µs).
#[derive(Debug, Default, Clone)]
pub struct OverlapIndex {
    rows: Vec<RowTiming>,
    sorted_starts: Vec<u64>,
    prefix_max_end: Vec<u32>,
    overlaps: Vec<u8>,
    scratch_affected: Vec<(usize, usize)>,
    /// `true` iff every active (`!is_comment && end_cs > start_cs`) row has non-decreasing `start_cs`.
    active_starts_sorted: bool,
}

impl OverlapIndex {
    /// Rebuilds the overlap index from a slice of [`RowTiming`] entries.
    pub fn rebuild(&mut self, rows: &[RowTiming]) {
        let n = rows.len();
        if self.rows.len() == n {
            self.rows.copy_from_slice(rows);
        } else {
            self.rows.clear();
            self.rows.extend_from_slice(rows);
        }
        if self.overlaps.len() == n {
            self.overlaps.fill(0);
        } else {
            self.overlaps.clear();
            self.overlaps.resize(n, 0);
        }

        self.sorted_starts.clear();
        self.sorted_starts.reserve(n);
        self.prefix_max_end.clear();
        self.prefix_max_end.reserve(n);

        let mut prev_start = 0u32;
        let mut max_end = 0u32;
        let mut max_end_row = usize::MAX;
        let mut any_overlap = false;
        let mut unsorted_at: Option<(usize, u32)> = None;

        for (i, r) in rows.iter().enumerate() {
            if !r.is_comment && r.end_cs > r.start_cs {
                #[allow(clippy::cast_possible_truncation)]
                let packed = (u64::from(r.start_cs) << 32) | (i as u64);
                self.sorted_starts.push(packed);
                if r.start_cs < prev_start {
                    unsorted_at = Some((i, r.start_cs));
                    break;
                }
                prev_start = r.start_cs;
                if max_end_row != usize::MAX && r.start_cs < max_end {
                    self.overlaps[i] = 1;
                    self.overlaps[max_end_row] = 1;
                    any_overlap = true;
                }
                if r.end_cs > max_end {
                    max_end = r.end_cs;
                    max_end_row = i;
                }
                self.prefix_max_end.push(max_end);
            }
        }

        let Some((break_idx, first_unsorted_start)) = unsorted_at else {
            self.active_starts_sorted = true;
            return;
        };

        self.active_starts_sorted = false;
        let mut rev_sorted = self.sorted_starts.len() == 2;
        let mut prev_rev_start = first_unsorted_start;

        for (offset, r) in rows[break_idx + 1..].iter().enumerate() {
            if !r.is_comment && r.end_cs > r.start_cs {
                let i = break_idx + 1 + offset;
                #[allow(clippy::cast_possible_truncation)]
                let packed = (u64::from(r.start_cs) << 32) | (i as u64);
                self.sorted_starts.push(packed);
                if r.start_cs >= prev_rev_start {
                    rev_sorted = false;
                }
                prev_rev_start = r.start_cs;
            }
        }

        if rev_sorted {
            self.sorted_starts.reverse();
        } else {
            self.sorted_starts.sort_unstable();
        }
        if any_overlap {
            self.overlaps.fill(0);
        }
        self.prefix_max_end.clear();

        let overlaps = self.overlaps.as_mut_slice();
        let prefix_max_end = &mut self.prefix_max_end;
        max_end = 0;
        max_end_row = usize::MAX;
        for &packed in &self.sorted_starts {
            #[allow(clippy::cast_possible_truncation)]
            let idx = (packed & 0xFFFF_FFFF) as usize;
            let start_cs = (packed >> 32) as u32;
            let end_cs = rows[idx].end_cs;
            if max_end_row != usize::MAX && start_cs < max_end {
                overlaps[idx] = 1;
                overlaps[max_end_row] = 1;
            }
            if end_cs > max_end {
                max_end = end_cs;
                max_end_row = idx;
            }
            prefix_max_end.push(max_end);
        }
    }

    /// O(N) fast path for uniform timing shifts (e.g. `Shift Times` without clamping at `0` or
    /// `u32::MAX`). Updates `rows`, `sorted_starts`, and `prefix_max_end` in place while keeping
    /// pairwise overlaps unchanged. Returns `false` if any row changed length, `is_comment`, or
    /// shifted by a different delta so the caller can fall back to [`Self::rebuild`].
    pub fn try_uniform_shift(&mut self, rows: &[RowTiming]) -> bool {
        let Some(&first_new) = rows.first() else {
            return self.rows.is_empty();
        };
        let Some(&first_old) = self.rows.first() else {
            return false;
        };
        if rows.len() != self.rows.len() {
            return false;
        }
        let delta = i64::from(first_new.start_cs) - i64::from(first_old.start_cs);
        for (before, after) in self.rows.iter().zip(rows.iter()) {
            if before.is_comment != after.is_comment
                || i64::from(after.start_cs) - i64::from(before.start_cs) != delta
                || i64::from(after.end_cs) - i64::from(before.end_cs) != delta
            {
                return false;
            }
        }
        self.rows.copy_from_slice(rows);
        if delta != 0 {
            #[allow(clippy::cast_sign_loss)]
            let delta_hi = (delta as u64) << 32;
            for packed in &mut self.sorted_starts {
                *packed = packed.wrapping_add(delta_hi);
            }
            for max_end in &mut self.prefix_max_end {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                {
                    *max_end = (i64::from(*max_end) + delta) as u32;
                }
            }
        }
        true
    }

    #[inline]
    fn is_active_timing(t: RowTiming) -> bool {
        !t.is_comment && t.end_cs > t.start_cs
    }

    #[inline]
    fn has_any_overlap_near(&self, row: usize, hint: usize) -> bool {
        let t = self.rows[row];
        if !Self::is_active_timing(t) {
            return false;
        }
        let key_hi = u64::from(t.end_cs) << 32;
        let mut k = partition_point_near(&self.sorted_starts, hint, key_hi);
        while k > 0 {
            k -= 1;
            if self.prefix_max_end[k] <= t.start_cs {
                break;
            }
            #[allow(clippy::cast_possible_truncation)]
            let other_idx = (self.sorted_starts[k] & 0xFFFF_FFFF) as usize;
            if other_idx == row {
                continue;
            }
            let other = self.rows[other_idx];
            if Self::is_active_timing(other)
                && other.end_cs > t.start_cs
                && other.start_cs < t.end_cs
            {
                return true;
            }
        }
        false
    }

    /// Incrementally updates overlap status for a single edited row. Zero heap allocations in
    /// steady state.
    #[allow(clippy::too_many_lines)]
    pub fn update_row(&mut self, row: usize, new_timing: RowTiming) {
        if row >= self.rows.len() {
            return;
        }
        let old_timing = self.rows[row];
        if old_timing == new_timing {
            return;
        }
        let old_active = Self::is_active_timing(old_timing);
        let new_active = Self::is_active_timing(new_timing);

        #[allow(clippy::cast_possible_truncation)]
        let old_pos = if old_active {
            let old_packed = (u64::from(old_timing.start_cs) << 32) | (row as u64);
            self.sorted_starts.binary_search(&old_packed).ok()
        } else {
            None
        };

        self.scratch_affected.clear();
        if let Some(op) = old_pos {
            let key_hi = u64::from(old_timing.end_cs) << 32;
            let mut k = partition_point_near(&self.sorted_starts, op + 1, key_hi);
            while k > 0 {
                k -= 1;
                if self.prefix_max_end[k] <= old_timing.start_cs {
                    break;
                }
                #[allow(clippy::cast_possible_truncation)]
                let other_idx = (self.sorted_starts[k] & 0xFFFF_FFFF) as usize;
                if other_idx == row {
                    continue;
                }
                let other = self.rows[other_idx];
                if Self::is_active_timing(other)
                    && other.end_cs > old_timing.start_cs
                    && other.start_cs < old_timing.end_cs
                {
                    self.scratch_affected.push((other_idx, k));
                }
            }
        }

        self.rows[row] = new_timing;

        #[allow(clippy::cast_possible_truncation)]
        let new_packed = (u64::from(new_timing.start_cs) << 32) | (row as u64);
        let new_pos = match (old_pos, new_active) {
            (Some(op), true) => {
                let p = partition_point_near(&self.sorted_starts, op, new_packed);
                let target = if p > op { p - 1 } else { p };
                if target > op {
                    self.sorted_starts[op..=target].rotate_left(1);
                    self.active_starts_sorted = false;
                } else if target < op {
                    self.sorted_starts[target..=op].rotate_right(1);
                    self.active_starts_sorted = false;
                }
                self.sorted_starts[target] = new_packed;
                Some(target)
            }
            (Some(op), false) => {
                self.sorted_starts.remove(op);
                self.prefix_max_end.remove(op);
                None
            }
            (None, true) => {
                let pos = self.sorted_starts.partition_point(|&x| x < new_packed);
                self.sorted_starts.insert(pos, new_packed);
                self.prefix_max_end.insert(pos, 0);
                self.active_starts_sorted = false;
                Some(pos)
            }
            (None, false) => None,
        };

        let len = self.sorted_starts.len();
        if len > 0 {
            let start_repair = old_pos.unwrap_or(len).min(new_pos.unwrap_or(len));
            let max_touched = old_pos.unwrap_or(0).max(new_pos.unwrap_or(0));
            if start_repair < len {
                let mut running = if start_repair > 0 {
                    self.prefix_max_end[start_repair - 1]
                } else {
                    0
                };
                for i in start_repair..len {
                    #[allow(clippy::cast_possible_truncation)]
                    let idx = (self.sorted_starts[i] & 0xFFFF_FFFF) as usize;
                    running = running.max(self.rows[idx].end_cs);
                    let prev_val = self.prefix_max_end[i];
                    self.prefix_max_end[i] = running;
                    if i > max_touched && running == prev_val {
                        break;
                    }
                }
            }
        }

        if let Some(np) = new_pos {
            let key_hi = u64::from(new_timing.end_cs) << 32;
            let mut k = partition_point_near(&self.sorted_starts, np + 1, key_hi);
            let mut found_overlap = false;
            while k > 0 {
                k -= 1;
                if self.prefix_max_end[k] <= new_timing.start_cs {
                    break;
                }
                #[allow(clippy::cast_possible_truncation)]
                let other_idx = (self.sorted_starts[k] & 0xFFFF_FFFF) as usize;
                if other_idx == row {
                    continue;
                }
                let other = self.rows[other_idx];
                if Self::is_active_timing(other)
                    && other.end_cs > new_timing.start_cs
                    && other.start_cs < new_timing.end_cs
                {
                    found_overlap = true;
                    self.overlaps[other_idx] = 1;
                }
            }
            self.overlaps[row] = u8::from(found_overlap);
        } else {
            self.overlaps[row] = 0;
        }

        for i in 0..self.scratch_affected.len() {
            let (cand, hint_k) = self.scratch_affected[i];
            self.overlaps[cand] = u8::from(self.has_any_overlap_near(cand, hint_k));
        }
    }

    /// Returns `true` if `row` overlaps another non-comment row.
    #[inline]
    #[must_use]
    pub fn is_overlapping(&self, row: usize) -> bool {
        self.overlaps.get(row).copied().unwrap_or(0) != 0
    }

    /// Returns stored timing for `row`.
    #[inline]
    #[must_use]
    pub fn row_timing(&self, row: usize) -> RowTiming {
        self.rows.get(row).copied().unwrap_or_default()
    }

    /// Total row count.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    /// Whether the index has zero rows.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }
}

/// Fills `dst` with `RowFlags` for rows whose `is_visible_on_video_frame` is known `false`,
/// fast-pathing 4-row chunks where all 4 rows are non-comment and non-overlapping (emitting a
/// single 16-byte store per row with no per-field `pinsrb`).
#[inline]
fn fill_plain_row_flags(
    start_idx: usize,
    rows: &[RowTiming],
    overlaps: &[u8],
    dst: &mut [RowFlags],
) {
    let (dst_chunks, dst_rem) = dst.as_chunks_mut::<4>();
    let (row_chunks, row_rem) = rows.as_chunks::<4>();
    let (ov_chunks, ov_rem) = overlaps.as_chunks::<4>();
    let mut base = start_idx;
    for (d4, (r4, o4)) in dst_chunks
        .iter_mut()
        .zip(row_chunks.iter().zip(ov_chunks.iter()))
    {
        if u32::from_ne_bytes(*o4) == 0
            && !(r4[0].is_comment | r4[1].is_comment | r4[2].is_comment | r4[3].is_comment)
        {
            d4[0] = RowFlags {
                row_index: base,
                is_comment: false,
                is_selected: false,
                is_active: false,
                is_overlapping: false,
                is_visible_on_video_frame: false,
            };
            d4[1] = RowFlags {
                row_index: base + 1,
                is_comment: false,
                is_selected: false,
                is_active: false,
                is_overlapping: false,
                is_visible_on_video_frame: false,
            };
            d4[2] = RowFlags {
                row_index: base + 2,
                is_comment: false,
                is_selected: false,
                is_active: false,
                is_overlapping: false,
                is_visible_on_video_frame: false,
            };
            d4[3] = RowFlags {
                row_index: base + 3,
                is_comment: false,
                is_selected: false,
                is_active: false,
                is_overlapping: false,
                is_visible_on_video_frame: false,
            };
        } else {
            for k in 0..4 {
                d4[k] = RowFlags {
                    row_index: base + k,
                    is_comment: r4[k].is_comment,
                    is_selected: false,
                    is_active: false,
                    is_overlapping: o4[k] != 0,
                    is_visible_on_video_frame: false,
                };
            }
        }
        base += 4;
    }
    for (idx, (slot, (rt, &ov))) in (base..).zip(dst_rem.iter_mut().zip(row_rem.iter().zip(ov_rem)))
    {
        *slot = RowFlags {
            row_index: idx,
            is_comment: rt.is_comment,
            is_selected: false,
            is_active: false,
            is_overlapping: ov != 0,
            is_visible_on_video_frame: false,
        };
    }
}

/// Subtitle grid view model with bitset multi-selection, scroll geometry, incremental overlap
/// tracking, and O(1) Dialogue/Karaoke line filtering.
#[repr(C)]
#[derive(Debug, Default, Clone)]
pub struct GridModel {
    /// Cached fast-path flag: `true` only when `!has_visible_subset && n > 0 && selected_count == n && active_row.is_some()`.
    all_rows_selected: bool,
    /// Cached fast-path flag: `true` iff `visible_map.is_some()` or an active `line_filter` applies.
    has_visible_subset: bool,
    /// Cached fast-path flag: `true` only when `selected_count == 1`, `active_row == Some(r)`,
    /// and `selected_bits` has exclusively bit `r` set.
    single_is_active: bool,
    /// Set when bulk/deferred text or timing edits happen while `LineFilter::All` is active so
    /// `LineClassIndex` is lazily rebuilt before switching to `Dialogue` / `Karaoke`.
    line_class_dirty: bool,
    line_filter: LineFilter,
    selected_count: usize,
    active_row: Option<usize>,
    anchor_row: Option<usize>,
    selected_bits: Vec<u64>,
    overlap: OverlapIndex,
    pub scroll_y: f32,
    pub columns: ColumnVisibility,
    folds: Vec<FoldRange>,
    filter_mask: Option<Vec<u8>>,
    visible_map: Option<Vec<usize>>,
    line_class: LineClassIndex,
    selection_rev: u64,
    timing_rev: u64,
    line_class_rev: u64,
}

impl GridModel {
    /// Creates an empty grid model with default column visibility.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Monotonic revision bumped whenever `selected_bits`, `selected_count`, or `active_row` changes.
    #[inline]
    #[must_use]
    pub const fn selection_rev(&self) -> u64 {
        self.selection_rev
    }

    /// Monotonic revision bumped whenever row timings or comment flags change.
    #[inline]
    #[must_use]
    pub const fn timing_rev(&self) -> u64 {
        self.timing_rev
    }

    /// Cache key for class replacements and changes, including text-only sibling reclassification.
    #[inline]
    #[must_use]
    pub const fn line_class_rev(&self) -> u64 {
        self.line_class_rev
    }

    #[inline]
    fn bump_line_class_rev(&mut self) {
        self.line_class_rev = self.line_class_rev.wrapping_add(1);
    }

    #[inline]
    fn bump_selection_rev(&mut self) {
        self.selection_rev = self.selection_rev.wrapping_add(1);
    }

    #[inline]
    fn bump_timing_rev(&mut self) {
        self.timing_rev = self.timing_rev.wrapping_add(1);
    }

    /// Syncs the model with a slice of [`RowTiming`] entries and rebuilds the overlap index.
    pub fn load_rows(&mut self, rows: &[RowTiming]) {
        let n = rows.len();
        self.overlap.rebuild(rows);
        let words = n.div_ceil(64);
        self.selected_bits.clear();
        self.selected_bits.resize(words, 0);
        self.selected_count = 0;
        self.single_is_active = false;
        self.all_rows_selected = false;
        if n > 0 {
            self.set_bit(0, true);
            self.active_row = Some(0);
            self.anchor_row = Some(0);
            self.single_is_active = true;
        } else {
            self.active_row = None;
            self.anchor_row = None;
        }
        self.folds.retain(|f| f.start < f.end && f.end < n);
        if let Some(mask) = &self.filter_mask
            && mask.len() != n
        {
            self.filter_mask = None;
        }
        if self.line_class.len() != n {
            self.line_class = LineClassIndex::new();
            self.bump_line_class_rev();
            self.line_filter = LineFilter::All;
            self.line_class_dirty = n > 0;
        }
        self.rebuild_visible_map();
        self.sync_visible_subset_flag();
        self.bump_selection_rev();
        self.bump_timing_rev();
    }

    /// Syncs timings together with a pre-built [`LineClassIndex`], preserving `line_filter`.
    pub fn load_rows_with_class(&mut self, rows: &[RowTiming], line_class: LineClassIndex) {
        let prev_filter = self.line_filter;
        self.line_class = line_class;
        self.bump_line_class_rev();
        self.line_class_dirty = false;
        self.line_filter = prev_filter;
        self.load_rows(rows);
        if self.line_filter != LineFilter::All {
            self.ensure_active_row_visible();
        }
    }

    /// Fast path for timing-only commits (`CommitType::TIMES`): updates [`OverlapIndex`] in place
    /// without rebuilding `LineClassIndex`, selection bitset, or `visible_map`.
    ///
    /// Falls back to [`Self::load_rows`] if `rows.len() != self.row_count()`.
    pub fn update_timings_only(&mut self, rows: &[RowTiming]) {
        if rows.len() != self.row_count() {
            self.load_rows(rows);
            return;
        }
        if !self.overlap.try_uniform_shift(rows) {
            self.overlap.rebuild(rows);
        }
        self.bump_timing_rev();
    }

    /// Replaces the cached [`LineClassIndex`] without rebuilding timings or selection.
    pub fn set_line_class(&mut self, line_class: LineClassIndex) {
        self.line_class = line_class;
        self.bump_line_class_rev();
        self.line_class_dirty = false;
        if self.line_filter != LineFilter::All {
            self.rebuild_visible_map();
            self.sync_visible_subset_flag();
            self.ensure_active_row_visible();
        }
    }

    /// Marks cached [`LineClassIndex`] as stale (used when bulk/deferred text edits occur under
    /// `LineFilter::All` so it can be lazily rebuilt on leaving `All` or syncing `SecondSub`).
    #[inline]
    pub fn mark_line_class_dirty(&mut self) {
        self.line_class_dirty = true;
    }

    /// Returns `true` when [`LineClassIndex`] needs a lazy rebuild from the script.
    #[inline]
    #[must_use]
    pub const fn is_line_class_dirty(&self) -> bool {
        self.line_class_dirty
    }

    /// Loads events and classifies every line in a single pass, building pre-computed Dialogue and
    /// Karaoke index lists for O(1) filter switching.
    pub fn load_script(&mut self, script: &ScriptFile) {
        let line_class = LineClassIndex::from_script(script);
        let rows: Vec<RowTiming> = script
            .events()
            .map(|ev| RowTiming {
                start_cs: ev.start().as_cs(),
                end_cs: ev.end().as_cs(),
                is_comment: ev.kind() == EventKind::Comment,
            })
            .collect();
        self.load_rows_with_class(&rows, line_class);
    }

    /// Convenience helper building [`RowTiming`] entries directly from an `ass_core::AssEvent`
    /// iterator.
    pub fn load_events<'a, I>(&mut self, events: I)
    where
        I: IntoIterator<Item = &'a AssEvent>,
    {
        let rows: Vec<RowTiming> = events
            .into_iter()
            .map(|ev| RowTiming {
                start_cs: ev.start().as_cs(),
                end_cs: ev.end().as_cs(),
                is_comment: ev.kind() == EventKind::Comment,
            })
            .collect();
        self.load_rows(&rows);
    }

    /// Incrementally updates a single row's timing/comment state without rebuilding the whole
    /// overlap index.
    pub fn update_row_timing(&mut self, row: usize, timing: RowTiming) {
        self.overlap.update_row(row, timing);
        self.bump_timing_rev();
    }

    /// Incrementally reclassifies a single edited row (zero heap allocations in steady state).
    pub fn update_row_class(&mut self, row: usize, ev: &AssEvent) -> bool {
        self.update_row_class_fields(row, ev.style(), ev.effect(), ev.text())
    }

    /// Incrementally reclassifies a single edited row using borrowed `(style, effect, text)`
    /// slices (zero heap allocations in steady state).
    pub fn update_row_class_fields(
        &mut self,
        row: usize,
        style: &str,
        effect: &str,
        text: &str,
    ) -> bool {
        self.update_row_class_fields_with_times(row, style, effect, text, None)
    }

    /// Incrementally reclassifies a single edited row using borrowed `(style, effect, text)`
    /// slices and optional updated `(start_cs, end_cs)` timings (zero heap allocations in steady
    /// state).
    pub fn update_row_class_fields_with_times(
        &mut self,
        row: usize,
        style: &str,
        effect: &str,
        text: &str,
        times: Option<(u32, u32)>,
    ) -> bool {
        if self.line_class.len() != self.row_count() {
            self.line_class_dirty = true;
            return false;
        }
        let changed = self
            .line_class
            .update_line_fields_with_times(row, style, effect, text, times);
        if changed {
            self.bump_line_class_rev();
            if self.visible_map.is_some() {
                self.rebuild_visible_map();
            }
            if self.line_filter != LineFilter::All {
                self.ensure_active_row_visible();
            }
        }
        changed
    }

    /// Returns the active [`LineFilter`] (`All` / `Dialogue` / `Karaoke`).
    #[inline]
    #[must_use]
    pub const fn line_filter(&self) -> LineFilter {
        self.line_filter
    }

    /// Returns a reference to the underlying [`LineClassIndex`].
    #[inline]
    #[must_use]
    pub const fn line_class_index(&self) -> &LineClassIndex {
        &self.line_class
    }

    /// Returns the classification of `row`, if classified.
    #[inline]
    #[must_use]
    pub fn line_class_of(&self, row: usize) -> Option<LineClass> {
        self.line_class.class_of(row)
    }

    /// Returns the manual style-class override currently active for `row`'s style.
    #[inline]
    #[must_use]
    pub fn style_class_override_for_row(&self, row: usize) -> StyleClassOverride {
        self.line_class.style_override_for_row(row)
    }

    /// Applies a manual style override in memory and updates visibility if filtered.
    pub fn set_style_class_override(&mut self, style: &str, mode: StyleClassOverride) {
        self.line_class.set_style_override(style, mode);
        self.bump_line_class_rev();
        if self.visible_map.is_some() {
            self.rebuild_visible_map();
        }
        if self.line_filter != LineFilter::All {
            self.ensure_active_row_visible();
        }
    }

    /// Switches the active line filter (`All` / `Dialogue` / `Karaoke`) in O(1) when no folds or
    /// quick-filter are active, keeping the active line visible (or snapping to the nearest
    /// visible row).
    #[inline]
    pub fn set_line_filter(&mut self, filter: LineFilter) {
        if self.line_filter == filter {
            return;
        }
        self.line_filter = filter;
        if self.visible_map.is_some() {
            self.rebuild_visible_map();
        }
        self.sync_visible_subset_flag();
        self.ensure_active_row_visible();
    }

    fn ensure_active_row_visible(&mut self) {
        if !self.has_visible_subset {
            if self.active_row.is_none() && self.row_count() > 0 {
                self.click(0);
            }
            return;
        }
        // Fast path when only `line_filter` is active (no folds or quick-filter mask):
        // O(1) class check + bounded outward scan around `active_row` before any binary search.
        if self.visible_map.is_none()
            && self.line_filter != LineFilter::All
            && self.line_class.len() == self.row_count()
        {
            let lf = self.line_filter;
            let Some(vis) = self.line_class.rows_for_filter(lf) else {
                return;
            };
            if vis.is_empty() {
                self.clear_selection();
                self.active_row = None;
                self.anchor_row = None;
                self.bump_selection_rev();
                return;
            }
            if let Some(active) = self.active_row {
                let classes = self.line_class.classes();
                if active < classes.len() && classes[active].matches_filter(lf) {
                    if self.selected_count > 1 {
                        self.prune_hidden_selections();
                    }
                    return;
                }
                // Check `active - d` before `active + d` for d = 1..=16, preserving exact
                // `active - prev <= next - active` tie-breaking with L1 locality.
                let n = classes.len();
                for d in 1..=16usize {
                    if active >= d && classes[active - d].matches_filter(lf) {
                        self.click(active - d);
                        return;
                    }
                    if active + d < n && classes[active + d].matches_filter(lf) {
                        self.click(active + d);
                        return;
                    }
                }
                let pos = vis.partition_point(|&r| r < active);
                let nearest = if pos == 0 {
                    vis[0]
                } else if pos >= vis.len() {
                    vis[vis.len() - 1]
                } else {
                    let prev = vis[pos - 1];
                    let next = vis[pos];
                    if active - prev <= next - active {
                        prev
                    } else {
                        next
                    }
                };
                self.click(nearest);
            } else {
                let first = vis[0];
                self.click(first);
            }
            return;
        }
        self.ensure_active_row_visible_slow();
    }

    #[cold]
    #[inline(never)]
    fn ensure_active_row_visible_slow(&mut self) {
        let Some(vis) = self.visible_slice() else {
            if self.active_row.is_none() && self.row_count() > 0 {
                self.click(0);
            }
            return;
        };
        if vis.is_empty() {
            self.clear_selection();
            self.active_row = None;
            self.anchor_row = None;
            self.bump_selection_rev();
            return;
        }

        if let Some(active) = self.active_row {
            match vis.binary_search(&active) {
                Ok(_) => {
                    if self.selected_count > 1 {
                        self.prune_hidden_selections();
                    }
                }
                Err(pos) => {
                    let nearest = if pos == 0 {
                        vis[0]
                    } else if pos >= vis.len() {
                        vis[vis.len() - 1]
                    } else {
                        let prev = vis[pos - 1];
                        let next = vis[pos];
                        if active - prev <= next - active {
                            prev
                        } else {
                            next
                        }
                    };
                    self.click(nearest);
                }
            }
        } else {
            let first = vis[0];
            self.click(first);
        }
    }

    fn prune_hidden_selections(&mut self) {
        let mut any_cleared = false;
        let n = self.row_count();
        for wi in 0..self.selected_bits.len() {
            let mut w = self.selected_bits[wi];
            if w == 0 {
                continue;
            }
            let mut cleared = 0u64;
            while w != 0 {
                let tz = w.trailing_zeros() as usize;
                let row = (wi << 6) + tz;
                if row < n && self.visible_index_of(row).is_none() {
                    cleared |= 1u64 << tz;
                    self.selected_count -= 1;
                }
                w &= w - 1;
            }
            if cleared != 0 {
                self.selected_bits[wi] &= !cleared;
                any_cleared = true;
            }
        }
        self.single_is_active =
            self.selected_count == 1 && self.active_row.is_some_and(|a| self.is_selected(a));
        self.all_rows_selected = false;
        if any_cleared {
            self.bump_selection_rev();
        }
    }

    /// Prunes any newly hidden selections after fold collapse and snaps `active_row` to the
    /// outermost visible collapsed fold header (or first visible row).
    fn reconcile_selection_after_fold_collapse(&mut self) {
        if self.has_visible_subset && self.selected_count > 0 {
            self.prune_hidden_selections();
        }
        if let Some(active) = self.active_row
            && self.visible_index_of(active).is_none()
        {
            self.active_row = None;
            let target = self
                .outermost_collapsed_header(active)
                .filter(|&h| self.visible_index_of(h).is_some())
                .or_else(|| self.logical_row_at_visible(0));
            if let Some(row) = target {
                self.click(row);
            } else {
                self.clear_selection();
                self.active_row = None;
                self.anchor_row = None;
                self.bump_selection_rev();
            }
        }
    }

    /// Returns the active sorted visible-row index slice, or `None` when all `0..row_count()` rows
    /// are visible contiguously.
    #[inline]
    #[must_use]
    pub fn visible_slice(&self) -> Option<&[usize]> {
        if !self.has_visible_subset {
            return None;
        }
        self.visible_slice_filtered()
    }

    #[cold]
    fn visible_slice_filtered(&self) -> Option<&[usize]> {
        if let Some(ref map) = self.visible_map {
            Some(map.as_slice())
        } else if self.line_filter != LineFilter::All && self.line_class.len() == self.row_count() {
            self.line_class.rows_for_filter(self.line_filter)
        } else {
            None
        }
    }

    #[inline]
    fn sync_visible_subset_flag(&mut self) {
        self.has_visible_subset = self.visible_map.is_some()
            || (self.line_filter != LineFilter::All && self.line_class.len() == self.row_count());
        if self.has_visible_subset {
            self.all_rows_selected = false;
        }
    }

    /// Total row count (logical rows in the script, including folded/filtered rows).
    #[inline]
    #[must_use]
    pub fn row_count(&self) -> usize {
        self.overlap.len()
    }

    /// Returns `true` if `row` overlaps another non-comment row in time.
    #[inline]
    #[must_use]
    pub fn is_overlapping(&self, row: usize) -> bool {
        self.overlap.is_overlapping(row)
    }

    /// Returns `true` if `row` overlaps the currently active row in time.
    #[inline]
    #[must_use]
    pub fn overlaps_active(&self, row: usize) -> bool {
        let Some(active) = self.active_row else {
            return false;
        };
        if active == row {
            return false;
        }
        let a = self.overlap.row_timing(active);
        let b = self.overlap.row_timing(row);
        OverlapIndex::is_active_timing(a)
            && OverlapIndex::is_active_timing(b)
            && a.start_cs < b.end_cs
            && b.start_cs < a.end_cs
    }

    /// Returns cached timing summary for `row` in O(1) without scanning `EventsSection`.
    #[inline]
    #[must_use]
    pub fn row_timing(&self, row: usize) -> RowTiming {
        self.overlap.row_timing(row)
    }

    /// Number of rows currently visible in the grid. O(1).
    #[inline]
    #[must_use]
    pub fn visible_row_count(&self) -> usize {
        self.visible_slice()
            .map_or_else(|| self.row_count(), <[usize]>::len)
    }

    /// Maps a visible grid slot `vis_idx` to its logical script row index.
    #[inline]
    #[must_use]
    pub fn logical_row_at_visible(&self, vis_idx: usize) -> Option<usize> {
        if let Some(map) = self.visible_slice() {
            map.get(vis_idx).copied()
        } else if vis_idx < self.row_count() {
            Some(vis_idx)
        } else {
            None
        }
    }

    /// Maps a logical script row index to its visible grid slot (or `None` if hidden).
    #[inline]
    #[must_use]
    pub fn visible_index_of(&self, logical_row: usize) -> Option<usize> {
        if let Some(map) = self.visible_slice() {
            map.binary_search(&logical_row).ok()
        } else if logical_row < self.row_count() {
            Some(logical_row)
        } else {
            None
        }
    }

    /// Returns the next visible logical row strictly after `from`, skipping folded/filtered rows.
    #[must_use]
    pub fn next_visible_row(&self, from: usize) -> Option<usize> {
        if let Some(map) = self.visible_slice() {
            let pos = map.partition_point(|&r| r <= from);
            map.get(pos).copied()
        } else {
            from.checked_add(1).filter(|&n| n < self.row_count())
        }
    }

    /// Returns the previous visible logical row strictly before `from`, skipping folded/filtered rows.
    #[must_use]
    pub fn prev_visible_row(&self, from: usize) -> Option<usize> {
        if let Some(map) = self.visible_slice() {
            let pos = map.partition_point(|&r| r < from);
            pos.checked_sub(1).and_then(|i| map.get(i).copied())
        } else {
            from.min(self.row_count()).checked_sub(1)
        }
    }

    /// Returns the current list of folds.
    #[inline]
    #[must_use]
    pub fn folds(&self) -> &[FoldRange] {
        &self.folds
    }

    fn outermost_collapsed_header(&self, row: usize) -> Option<usize> {
        self.folds
            .iter()
            .find(|f| f.collapsed && row > f.start && row <= f.end)
            .map(|f| f.start)
    }

    /// Replaces the fold list (e.g. loaded from `[Aegisub Extradata]` `_aegi_folddata`).
    pub fn set_folds(&mut self, mut folds: Vec<FoldRange>) {
        let n = self.row_count();
        folds.retain(|f| f.start < f.end && f.end < n);
        folds.sort_by(|a, b| a.start.cmp(&b.start).then_with(|| b.end.cmp(&a.end)));
        self.folds = folds;
        self.rebuild_visible_map();
        self.reconcile_selection_after_fold_collapse();
    }

    /// If a fold starts at `row`, returns `Some((collapsed, line_count))`.
    #[inline]
    #[must_use]
    pub fn fold_header_at(&self, row: usize) -> Option<(bool, usize)> {
        let f = &self.folds[self.fold_header_index(row)?];
        Some((f.collapsed, f.end.saturating_sub(f.start) + 1))
    }

    // Match the gutter: prefer a collapsed sibling, otherwise the outermost header.
    fn fold_header_index(&self, row: usize) -> Option<usize> {
        let mut first = None;
        for (i, f) in self.folds.iter().enumerate() {
            if f.start == row {
                if f.collapsed {
                    return Some(i);
                }
                first.get_or_insert(i);
            }
        }
        first
    }

    fn fold_target_at(&self, row: usize) -> Option<usize> {
        self.fold_header_index(row).or_else(|| {
            self.folds
                .iter()
                .rposition(|f| row > f.start && row <= f.end)
        })
    }

    /// Returns `true` when `row` is the header of or inside an existing fold.
    #[inline]
    #[must_use]
    pub fn has_fold_at(&self, row: usize) -> bool {
        self.fold_target_at(row).is_some()
    }

    /// Returns `Some((start, end))` for the outermost collapsed fold starting at `row`.
    /// Since `self.folds` is sorted by `(start, Reverse(end))`, the first collapsed match is
    /// guaranteed to enclose any nested collapsed sub-folds (`Opus #33`).
    #[inline]
    #[must_use]
    pub fn collapsed_fold_span_at(&self, row: usize) -> Option<(usize, usize)> {
        self.folds
            .iter()
            .find(|f| f.collapsed && f.start == row && f.start < f.end && f.end < self.row_count())
            .map(|f| (f.start, f.end))
    }

    #[inline]
    fn partition_move_blocks(
        &self,
        n: usize,
        sel_sorted: &[usize],
    ) -> (Vec<[usize; 3]>, Vec<usize>) {
        // Entry: `[start, end, selected_flag]` (`1` = selected unit, `0` = unselected or gap).
        if let Some(vis) = self.visible_slice() {
            let mut blocks = Vec::with_capacity(vis.len() + 4);
            let mut unit_slots = Vec::with_capacity(vis.len());
            let mut cur = 0usize;
            for &v in vis {
                if v >= n || v < cur {
                    continue;
                }
                if cur < v {
                    blocks.push([cur, v - 1, 0]);
                }
                let unit_end = self
                    .collapsed_fold_span_at(v)
                    .map_or(v, |(_, e)| e)
                    .min(n - 1);
                let sel = usize::from(
                    sel_sorted.partition_point(|&s| s < v)
                        < sel_sorted.partition_point(|&s| s <= unit_end),
                );
                unit_slots.push(blocks.len());
                blocks.push([v, unit_end, sel]);
                cur = unit_end + 1;
            }
            if cur < n {
                blocks.push([cur, n - 1, 0]);
            }
            (blocks, unit_slots)
        } else {
            let blocks = (0..n)
                .map(|r| [r, r, usize::from(sel_sorted.binary_search(&r).is_ok())])
                .collect();
            let unit_slots = (0..n).collect();
            (blocks, unit_slots)
        }
    }

    /// Computes a full-script event permutation `order` (`order[new_idx] = old_idx`) for
    /// moving `selected` visible rows/blocks up (`move_down == false`) or down (`move_down == true`).
    ///
    /// Collapsed folds starting at a visible row move atomically as one indivisible unit
    /// (`[header, ..body]`) across the adjacent visible unit while keeping filtered-out gaps intact,
    /// so `ass_core::extradata::remapped_folds_preserving_order` never buries or corrupts `{=id}`
    /// fold headers (`Opus #33`). Returns `None` when already at the boundary or nothing moves.
    #[must_use]
    pub fn move_selection_permutation(
        &self,
        move_down: bool,
        selected: &[usize],
    ) -> Option<Vec<usize>> {
        let n = self.row_count();
        if n <= 1 || selected.is_empty() {
            return None;
        }
        let mut sel_sorted: Vec<usize> = selected.iter().copied().filter(|&r| r < n).collect();
        if sel_sorted.is_empty() {
            return None;
        }
        sel_sorted.sort_unstable();
        sel_sorted.dedup();

        let (mut blocks, unit_slots) = self.partition_move_blocks(n, &sel_sorted);
        if unit_slots.len() <= 1 {
            return None;
        }
        let first_sel_k = unit_slots.iter().position(|&bi| blocks[bi][2] != 0)?;
        let last_sel_k = unit_slots.iter().rposition(|&bi| blocks[bi][2] != 0)?;
        if (!move_down && first_sel_k == 0) || (move_down && last_sel_k + 1 >= unit_slots.len()) {
            return None;
        }

        let mut moved = false;
        if move_down {
            for k in (0..unit_slots.len() - 1).rev() {
                let (b0, b1) = (unit_slots[k], unit_slots[k + 1]);
                if blocks[b0][2] != 0 && blocks[b1][2] == 0 {
                    blocks.swap(b0, b1);
                    moved = true;
                }
            }
        } else {
            for k in 1..unit_slots.len() {
                let (b0, b1) = (unit_slots[k - 1], unit_slots[k]);
                if blocks[b0][2] == 0 && blocks[b1][2] != 0 {
                    blocks.swap(b0, b1);
                    moved = true;
                }
            }
        }
        if !moved {
            return None;
        }

        let mut order = Vec::with_capacity(n);
        for [s, e, _] in blocks {
            order.extend(s..=e);
        }
        Some(order)
    }

    /// Computes a full-script permutation swapping two rows/units (`row_a`, `row_b`), moving any
    /// collapsed fold anchored at either row atomically so `{=id}` fold headers remain valid
    /// (`Opus #33`).
    #[must_use]
    pub fn swap_lines_permutation(&self, row_a: usize, row_b: usize) -> Option<Vec<usize>> {
        let n = self.row_count();
        if row_a == row_b || row_a >= n || row_b >= n {
            return None;
        }
        let (lo, hi) = if row_a < row_b {
            (row_a, row_b)
        } else {
            (row_b, row_a)
        };
        let span_lo = self.collapsed_fold_span_at(lo).unwrap_or((lo, lo));
        let span_hi = self.collapsed_fold_span_at(hi).unwrap_or((hi, hi));
        if span_lo.1 >= span_hi.0 {
            return None;
        }
        let mut order = Vec::with_capacity(n);
        order.extend(0..span_lo.0);
        order.extend(span_hi.0..=span_hi.1);
        order.extend((span_lo.1 + 1)..span_hi.0);
        order.extend(span_lo.0..=span_lo.1);
        order.extend((span_hi.1 + 1)..n);
        Some(order)
    }

    fn fold_span_from_selection(&self) -> Option<(usize, usize)> {
        if self.selected_count < 2 {
            return None;
        }
        let start = self.first_selected()?;
        let end = self.last_selected()?;
        if start >= end || end >= self.row_count() {
            return None;
        }
        for f in &self.folds {
            if f.start == start && f.end == end {
                return None;
            }
            let disjoint = end < f.start || start > f.end;
            let inside = start >= f.start && end <= f.end;
            let contains = start <= f.start && end >= f.end;
            if !(disjoint || inside || contains) {
                return None;
            }
        }
        // Audit #12: refuse to span rows hidden by an active quick or line-class filter so
        // hidden rows are never silently swallowed into a collapsed `[+N]` fold.
        if let Some(mask) = &self.filter_mask
            && mask.get(start..=end).is_none_or(|span| span.contains(&0))
        {
            return None;
        }
        if self.line_filter != LineFilter::All && self.line_class.len() == self.row_count() {
            let classes = self.line_class.classes();
            let lf = self.line_filter;
            if classes[start..=end]
                .iter()
                .any(|cls| !cls.matches_filter(lf))
            {
                return None;
            }
        }
        Some((start, end))
    }

    /// Returns `true` when the current selection can legally create a fold (at least 2 rows,
    /// compatible with existing fold nesting, and no intermediate rows hidden by active filters).
    #[inline]
    #[must_use]
    pub fn can_create_fold_from_selection(&self) -> bool {
        self.fold_span_from_selection().is_some()
    }

    /// Creates a new collapsed fold spanning the selected rows (`min..=max`).
    pub fn create_fold_from_selection(&mut self) -> bool {
        let Some((start, end)) = self.fold_span_from_selection() else {
            return false;
        };
        let next_id = self
            .folds
            .iter()
            .map(|f| f.id)
            .max()
            .map_or(0, |m| m.saturating_add(1));
        self.folds.push(FoldRange {
            id: next_id,
            start,
            end,
            collapsed: true,
        });
        self.folds
            .sort_by(|a, b| a.start.cmp(&b.start).then_with(|| b.end.cmp(&a.end)));
        self.rebuild_visible_map();
        if self.visible_index_of(start).is_some() {
            self.click(start);
        } else {
            self.reconcile_selection_after_fold_collapse();
        }
        true
    }

    /// Toggles collapse/expand on the fold starting at `row` (or innermost fold containing `row`).
    pub fn toggle_fold_at(&mut self, row: usize) -> bool {
        let Some(idx) = self.fold_target_at(row) else {
            return false;
        };
        self.folds[idx].collapsed = !self.folds[idx].collapsed;
        self.rebuild_visible_map();
        if self.folds[idx].collapsed {
            self.reconcile_selection_after_fold_collapse();
        } else if self.active_row.is_none() {
            self.ensure_active_row_visible();
        }
        true
    }

    /// Removes the fold starting at `row` (or innermost fold containing `row`).
    pub fn remove_fold_at(&mut self, row: usize) -> bool {
        let Some(idx) = self.fold_target_at(row) else {
            return false;
        };
        self.folds.remove(idx);
        self.rebuild_visible_map();
        if self.active_row.is_none() {
            self.ensure_active_row_visible();
        }
        true
    }

    /// Expands all folds. Returns `true` if any fold changed.
    pub fn expand_all_folds(&mut self) -> bool {
        let mut changed = false;
        for f in &mut self.folds {
            if f.collapsed {
                f.collapsed = false;
                changed = true;
            }
        }
        if changed {
            self.rebuild_visible_map();
            if self.active_row.is_none() {
                self.ensure_active_row_visible();
            }
        }
        changed
    }

    /// Collapses all folds. Returns `true` if any fold changed.
    pub fn collapse_all_folds(&mut self) -> bool {
        let mut changed = false;
        for f in &mut self.folds {
            if !f.collapsed {
                f.collapsed = true;
                changed = true;
            }
        }
        if changed {
            self.rebuild_visible_map();
            self.reconcile_selection_after_fold_collapse();
        }
        changed
    }

    /// Takes the existing filter-mask buffer (cleared, retaining capacity) so callers can reuse
    /// its allocation across consecutive filter updates.
    pub fn take_filter_mask_buf(&mut self) -> Vec<u8> {
        let mut buf = self.filter_mask.take().unwrap_or_default();
        buf.clear();
        buf
    }

    /// Sets or clears the quick-filter mask (`1` = visible, `0` = hidden).
    pub fn set_filter_mask(&mut self, mask: Option<Vec<u8>>) {
        self.filter_mask = mask.filter(|m| m.len() == self.row_count());
        self.rebuild_visible_map();
        if self.has_visible_subset && self.selected_count > 0 {
            self.prune_hidden_selections();
        }
        let active_hidden = self
            .active_row
            .is_some_and(|active| self.visible_index_of(active).is_none());
        if active_hidden {
            // Active row's bit was pruned above; clear `active_row` so `click` never assumes
            // `active_row` is the sole selected bit.
            self.active_row = None;
        }
        if active_hidden || (self.active_row.is_none() && self.visible_row_count() > 0) {
            if let Some(first) = self.logical_row_at_visible(0) {
                self.click(first);
            } else {
                self.clear_selection();
                self.active_row = None;
                self.anchor_row = None;
                self.bump_selection_rev();
            }
        } else if self.visible_row_count() == 0 {
            self.clear_selection();
            self.active_row = None;
            self.anchor_row = None;
            self.bump_selection_rev();
        }
    }

    /// Clears any active quick-filter mask.
    pub fn clear_filter(&mut self) {
        if self.filter_mask.is_some() {
            self.filter_mask = None;
            self.rebuild_visible_map();
            self.ensure_active_row_visible();
        }
    }

    /// Updates a single row's entry in an active quick-filter mask in O(1)/O(log V) without
    /// rebuilding the entire mask. Returns `true` if visibility changed.
    pub fn update_filter_mask_row(&mut self, row: usize, pass: bool) -> bool {
        if row >= self.row_count() {
            return false;
        }
        let val = u8::from(pass);
        let Some(mask) = self.filter_mask.as_mut() else {
            return false;
        };
        if mask.get(row).copied() == Some(val) {
            return false;
        }
        if let Some(slot) = mask.get_mut(row) {
            *slot = val;
        } else {
            return false;
        }
        let can_patch_vis =
            self.line_filter == LineFilter::All && !self.folds.iter().any(|f| f.collapsed);
        if can_patch_vis {
            let vis = self.visible_map.get_or_insert_with(Vec::new);
            let pos = vis.partition_point(|&r| r < row);
            if pass {
                if vis.get(pos).copied() != Some(row) {
                    vis.insert(pos, row);
                }
            } else if vis.get(pos).copied() == Some(row) {
                vis.remove(pos);
            }
            self.sync_visible_subset_flag();
        } else {
            self.rebuild_visible_map();
        }
        if !pass && self.is_selected(row) {
            self.set_bit(row, false);
            if self.active_row == Some(row) {
                self.active_row = self.first_selected();
            }
            if self.anchor_row == Some(row) {
                self.anchor_row = self.active_row;
            }
        }
        if self.active_row.is_none() && self.visible_row_count() > 0 {
            if let Some(first) = self.logical_row_at_visible(0) {
                self.click(first);
            }
        } else if self.visible_row_count() == 0 {
            self.clear_selection();
            self.active_row = None;
            self.anchor_row = None;
            self.bump_selection_rev();
        } else {
            self.single_is_active =
                self.selected_count == 1 && self.active_row.is_some_and(|a| self.is_selected(a));
            self.bump_selection_rev();
        }
        true
    }

    /// Returns `true` when either a quick filter or a line-class filter is active.
    #[inline]
    #[must_use]
    pub const fn is_filtered(&self) -> bool {
        self.filter_mask.is_some() || !matches!(self.line_filter, LineFilter::All)
    }

    /// Returns `true` when an explicit quick-filter mask is currently installed.
    #[inline]
    #[must_use]
    pub const fn has_filter_mask(&self) -> bool {
        self.filter_mask.is_some()
    }

    fn rebuild_visible_map(&mut self) {
        let has_collapsed = self.folds.iter().any(|f| f.collapsed);
        if !has_collapsed && self.filter_mask.is_none() {
            self.visible_map = None;
            self.sync_visible_subset_flag();
            return;
        }
        let n = self.row_count();
        let use_line_filter = self.line_filter != LineFilter::All && self.line_class.len() == n;
        let mut vis = self.visible_map.take().unwrap_or_default();
        vis.clear();
        if !has_collapsed
            && !use_line_filter
            && let Some(mask) = &self.filter_mask
        {
            for (row, &m) in mask.iter().enumerate() {
                if m != 0 {
                    vis.push(row);
                }
            }
            self.visible_map = Some(vis);
            self.sync_visible_subset_flag();
            return;
        }
        let mut diff = if has_collapsed {
            vec![0i32; n + 1]
        } else {
            Vec::new()
        };
        if has_collapsed {
            for f in &self.folds {
                if f.collapsed && f.start < f.end && f.end < n {
                    diff[f.start + 1] += 1;
                    diff[f.end + 1] -= 1;
                }
            }
        }
        let classes = self.line_class.classes();
        let lf = self.line_filter;
        let mut depth = 0i32;
        for row in 0..n {
            if has_collapsed {
                depth += diff[row];
                if depth > 0 {
                    continue;
                }
            }
            if let Some(mask) = &self.filter_mask
                && mask[row] == 0
            {
                continue;
            }
            if use_line_filter && !classes[row].matches_filter(lf) {
                continue;
            }
            vis.push(row);
        }
        self.visible_map = Some(vis);
        self.sync_visible_subset_flag();
    }

    /// Currently active (focused) row.
    #[inline]
    #[must_use]
    pub const fn active_row(&self) -> Option<usize> {
        self.active_row
    }

    /// Number of selected rows.
    #[inline]
    #[must_use]
    pub const fn selected_count(&self) -> usize {
        self.selected_count
    }

    /// If exactly one row is selected and equals `active_row`, returns `Some(row)` in O(1)
    /// without allocating a `Vec<usize>`.
    #[inline]
    #[must_use]
    pub const fn single_selected_active(&self) -> Option<usize> {
        if self.single_is_active {
            self.active_row
        } else {
            None
        }
    }

    /// Returns `true` if `row` is selected.
    #[inline]
    #[must_use]
    pub fn is_selected(&self, row: usize) -> bool {
        let w = row >> 6;
        self.selected_bits
            .get(w)
            .is_some_and(|&word| (word & (1u64 << (row & 63))) != 0)
    }

    /// Returns all currently selected row indices in ascending grid order.
    #[must_use]
    pub fn selected_indices(&self) -> Vec<usize> {
        let n = self.row_count();
        if self.single_is_active {
            return match self.active_row {
                Some(r) if r < n => vec![r],
                _ => Vec::new(),
            };
        }
        let mut out = Vec::with_capacity(self.selected_count);
        for (wi, &word_init) in self.selected_bits.iter().enumerate() {
            let mut w = word_init;
            while w != 0 {
                let tz = w.trailing_zeros() as usize;
                let row = (wi << 6) + tz;
                if row < n {
                    out.push(row);
                }
                w &= w - 1;
            }
        }
        out
    }

    /// Replaces the current selection with `selected` (clamped to row count) and sets `active`.
    pub fn set_selection(&mut self, active: Option<usize>, selected: &[usize]) {
        let n = self.row_count();
        self.clear_selection();
        for &r in selected {
            if r < n {
                self.set_bit(r, true);
            }
        }
        let clamped_active = active.filter(|&r| r < n).or_else(|| self.first_selected());
        if let Some(a) = clamped_active
            && !self.is_selected(a)
        {
            self.set_bit(a, true);
        }
        self.active_row = clamped_active;
        self.anchor_row = clamped_active;
        self.single_is_active =
            self.selected_count == 1 && clamped_active.is_some_and(|a| self.is_selected(a));
        self.bump_selection_rev();
    }

    /// Plain click: selects only `row` and sets both active & anchor.
    #[inline]
    pub fn click(&mut self, row: usize) {
        if row >= self.row_count() {
            return;
        }
        if self.single_is_active
            && let Some(prev) = self.active_row
        {
            let prev_w = prev >> 6;
            let row_w = row >> 6;
            let bits = self.selected_bits.as_mut_slice();
            if prev_w.max(row_w) < bits.len() {
                bits[prev_w] = 0;
                bits[row_w] = 1u64 << (row & 63);
                self.active_row = Some(row);
                self.anchor_row = Some(row);
                self.single_is_active = true;
                self.bump_selection_rev();
                return;
            }
        }
        self.click_slow(row);
    }

    #[cold]
    #[inline(never)]
    fn click_slow(&mut self, row: usize) {
        self.clear_selection();
        if let Some(word) = self.selected_bits.get_mut(row >> 6) {
            *word = 1u64 << (row & 63);
            self.selected_count = 1;
            self.active_row = Some(row);
            self.anchor_row = Some(row);
            self.single_is_active = true;
            self.bump_selection_rev();
        }
    }

    /// Shift+click: selects inclusive visible range `[anchor..=row]`.
    pub fn shift_click(&mut self, row: usize) {
        if row >= self.row_count() {
            return;
        }
        if self.visible_index_of(row).is_none() {
            return;
        }
        let anchor = self.anchor_row.or(self.active_row).unwrap_or(row);
        self.clear_selection();
        let (lo, hi) = if anchor <= row {
            (anchor, row)
        } else {
            (row, anchor)
        };
        let n = self.row_count();
        let vis_opt = if let Some(ref map) = self.visible_map {
            Some(map.as_slice())
        } else if self.line_filter != LineFilter::All && self.line_class.len() == n {
            self.line_class.rows_for_filter(self.line_filter)
        } else {
            None
        };
        if let Some(vis) = vis_opt {
            let start = vis.partition_point(|&r| r < lo);
            let end = vis.partition_point(|&r| r <= hi);
            let mut count = 0usize;
            for &r in &vis[start..end] {
                self.selected_bits[r >> 6] |= 1u64 << (r & 63);
                count += 1;
            }
            self.selected_count = count;
        } else {
            for r in lo..=hi {
                self.selected_bits[r >> 6] |= 1u64 << (r & 63);
            }
            self.selected_count = hi - lo + 1;
        }
        self.active_row = Some(row);
        self.anchor_row = Some(anchor);
        self.single_is_active = self.selected_count == 1 && self.is_selected(row);
        self.bump_selection_rev();
    }

    /// Ctrl+click: toggles `row`, NEVER leaving zero rows selected.
    pub fn ctrl_click(&mut self, row: usize) {
        if row >= self.row_count() {
            return;
        }
        if self.has_visible_subset && self.visible_index_of(row).is_none() {
            return;
        }
        if self.is_selected(row) {
            if self.selected_count <= 1 {
                self.active_row = Some(row);
                self.single_is_active = true;
                self.bump_selection_rev();
                return;
            }
            self.set_bit(row, false);
            if self.active_row == Some(row) {
                self.active_row = self.first_selected();
            }
            if self.anchor_row == Some(row) {
                self.anchor_row = self.active_row;
            }
        } else {
            self.set_bit(row, true);
            self.active_row = Some(row);
            self.anchor_row = Some(row);
        }
        self.single_is_active =
            self.selected_count == 1 && self.active_row.is_some_and(|a| self.is_selected(a));
        self.bump_selection_rev();
    }

    /// Selects all visible rows in O(N/64) (~1 µs for 200,000 rows), or O(V) when filtered.
    #[inline]
    pub fn select_all(&mut self) {
        if self.all_rows_selected {
            return;
        }
        self.select_all_slow();
    }

    #[cold]
    #[inline(never)]
    fn select_all_slow(&mut self) {
        let n = self.row_count();
        if n == 0 {
            return;
        }
        if self.has_visible_subset {
            self.select_all_filtered();
            return;
        }
        if self.selected_count == n {
            if self.active_row.is_none() {
                self.active_row = Some(0);
                self.bump_selection_rev();
            }
            self.single_is_active = n == 1;
            self.all_rows_selected = true;
            return;
        }
        let full_words = n / 64;
        self.selected_bits[..full_words].fill(u64::MAX);
        let rem = n % 64;
        if rem > 0 {
            self.selected_bits[full_words] = (1u64 << rem) - 1;
        }
        self.selected_count = n;
        self.single_is_active = n == 1;
        if self.active_row.is_none() {
            self.active_row = Some(0);
        }
        self.all_rows_selected = true;
        self.bump_selection_rev();
    }

    #[cold]
    #[inline(never)]
    fn select_all_filtered(&mut self) {
        let n = self.row_count();
        let vis_opt = if let Some(ref map) = self.visible_map {
            Some(map.as_slice())
        } else if self.line_filter != LineFilter::All && self.line_class.len() == n {
            self.line_class.rows_for_filter(self.line_filter)
        } else {
            None
        };
        if let Some(vis) = vis_opt {
            self.selected_bits.fill(0);
            for &r in vis {
                self.selected_bits[r >> 6] |= 1u64 << (r & 63);
            }
            self.selected_count = vis.len();
            if self.active_row.is_none() {
                self.active_row = vis.first().copied();
            }
            self.single_is_active = vis.len() == 1 && self.active_row == vis.first().copied();
            self.bump_selection_rev();
        }
    }

    /// Keyboard navigation with optional Shift range extension (skips folded/filtered lines).
    pub fn key_move(&mut self, nav: KeyNav, shift: bool, page_rows: usize) {
        let step = page_rows.max(1);
        let next = if let Some(map) = self.visible_slice() {
            let vn = map.len();
            if vn == 0 {
                return;
            }
            let cur_vis = self
                .active_row
                .map_or(0, |r| map.partition_point(|&x| x < r).min(vn - 1));
            let next_vis = match nav {
                KeyNav::Up => cur_vis.saturating_sub(1),
                KeyNav::Down => (cur_vis + 1).min(vn - 1),
                KeyNav::PageUp => cur_vis.saturating_sub(step),
                KeyNav::PageDown => (cur_vis + step).min(vn - 1),
                KeyNav::Home => 0,
                KeyNav::End => vn - 1,
            };
            map[next_vis]
        } else {
            let n = self.row_count();
            if n == 0 {
                return;
            }
            let cur = self.active_row.unwrap_or(0);
            match nav {
                KeyNav::Up => cur.saturating_sub(1),
                KeyNav::Down => (cur + 1).min(n - 1),
                KeyNav::PageUp => cur.saturating_sub(step),
                KeyNav::PageDown => (cur + step).min(n - 1),
                KeyNav::Home => 0,
                KeyNav::End => n - 1,
            }
        };
        if shift {
            self.shift_click(next);
        } else {
            self.click(next);
        }
    }

    /// Computes the visible row range `[start..end)` from `scroll_y`, `viewport_height`, and
    /// `font.row_height()`, and fills `out` with [`RowFlags`] (zero allocations on reuse).
    #[inline]
    #[allow(clippy::too_many_lines)]
    pub fn visible_rows_into(
        &self,
        viewport_height: f32,
        font: &dyn FontMetrics,
        video_time_cs: Option<u32>,
        out: &mut Vec<RowFlags>,
    ) {
        if self.has_visible_subset {
            self.visible_rows_filtered(viewport_height, font, video_time_cs, out);
            return;
        }
        let n = self.row_count();
        if n == 0 || !(viewport_height > 0.0 && viewport_height < f32::INFINITY) {
            out.clear();
            return;
        }
        let rh = font.row_height().max(1.0);
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let first = if self.scroll_y > 0.0 {
            (self.scroll_y / rh) as usize
        } else {
            0
        };
        let ratio = viewport_height / rh;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let trunc = ratio as usize;
        #[allow(clippy::cast_precision_loss)]
        let count = trunc + usize::from((trunc as f32) < ratio) + 1;
        let start = first.min(n);
        let end = first.saturating_add(count).min(n);
        if start >= end {
            out.clear();
            return;
        }

        let len = end - start;
        if out.len() != len {
            out.resize(len, RowFlags::default());
        }
        let dst = &mut out[..len];
        let rows = &self.overlap.rows[start..end];
        let overlaps = &self.overlap.overlaps[start..end];

        if let Some(vt) = video_time_cs {
            if self.overlap.active_starts_sorted {
                let mut split = 0usize;
                for (slot, (rt, &ov)) in dst.iter_mut().zip(rows.iter().zip(overlaps)) {
                    if !rt.is_comment && rt.end_cs > rt.start_cs {
                        if rt.start_cs > vt {
                            break;
                        }
                        *slot = RowFlags {
                            row_index: start + split,
                            is_comment: false,
                            is_selected: false,
                            is_active: false,
                            is_overlapping: ov != 0,
                            is_visible_on_video_frame: vt < rt.end_cs,
                        };
                    } else {
                        *slot = RowFlags {
                            row_index: start + split,
                            is_comment: rt.is_comment,
                            is_selected: false,
                            is_active: false,
                            is_overlapping: ov != 0,
                            is_visible_on_video_frame: false,
                        };
                    }
                    split += 1;
                }
                if split < len {
                    fill_plain_row_flags(
                        start + split,
                        &rows[split..],
                        &overlaps[split..],
                        &mut dst[split..],
                    );
                }
            } else {
                for (idx, (slot, (rt, &ov))) in
                    (start..).zip(dst.iter_mut().zip(rows.iter().zip(overlaps)))
                {
                    *slot = RowFlags {
                        row_index: idx,
                        is_comment: rt.is_comment,
                        is_selected: false,
                        is_active: false,
                        is_overlapping: ov != 0,
                        is_visible_on_video_frame: !rt.is_comment
                            && vt >= rt.start_cs
                            && vt < rt.end_cs,
                    };
                }
            }
        } else {
            fill_plain_row_flags(start, rows, overlaps, dst);
        }

        let active_idx = self.active_row.unwrap_or(usize::MAX);
        if self.selected_count == 0 {
            if active_idx >= start && active_idx < end {
                dst[active_idx - start].is_active = true;
            }
        } else if self.selected_count == 1
            && active_idx != usize::MAX
            && self.is_selected(active_idx)
        {
            if active_idx >= start && active_idx < end {
                let slot = &mut dst[active_idx - start];
                slot.is_active = true;
                slot.is_selected = true;
            }
        } else {
            self.patch_multi_selection(start, active_idx, dst);
        }
    }

    #[cold]
    #[inline(never)]
    fn patch_multi_selection(&self, start: usize, active_idx: usize, dst: &mut [RowFlags]) {
        let sel_bits = &self.selected_bits;
        for (offset, slot) in dst.iter_mut().enumerate() {
            let row = start + offset;
            slot.is_selected = (sel_bits[row >> 6] & (1u64 << (row & 63))) != 0;
        }
        if active_idx >= start && active_idx - start < dst.len() {
            dst[active_idx - start].is_active = true;
        }
    }

    #[cold]
    #[inline(never)]
    fn visible_rows_filtered(
        &self,
        viewport_height: f32,
        font: &dyn FontMetrics,
        video_time_cs: Option<u32>,
        out: &mut Vec<RowFlags>,
    ) {
        out.clear();
        let Some(map) = self.visible_slice_filtered() else {
            return;
        };
        let n = map.len();
        if n == 0 || !(viewport_height > 0.0 && viewport_height < f32::INFINITY) {
            return;
        }
        let rh = font.row_height().max(1.0);
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let first = if self.scroll_y > 0.0 {
            (self.scroll_y / rh) as usize
        } else {
            0
        };
        let ratio = viewport_height / rh;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let trunc = ratio as usize;
        #[allow(clippy::cast_precision_loss)]
        let count = trunc + usize::from((trunc as f32) < ratio) + 1;
        let start = first.min(n);
        let end = first.saturating_add(count).min(n);
        if start >= end {
            return;
        }
        let has_sel = self.selected_count > 0;
        let active_idx = self.active_row.unwrap_or(usize::MAX);
        out.extend(map[start..end].iter().map(|&row| {
            let rt = self.overlap.row_timing(row);
            let on_frame = video_time_cs
                .is_some_and(|vt| !rt.is_comment && vt >= rt.start_cs && vt < rt.end_cs);
            RowFlags {
                row_index: row,
                is_comment: rt.is_comment,
                is_selected: has_sel && self.is_selected(row),
                is_active: row == active_idx,
                is_overlapping: self.overlap.is_overlapping(row),
                is_visible_on_video_frame: on_frame,
            }
        }));
    }

    /// Adjusts `scroll_y` minimally so `active_row` is fully visible inside `viewport_height`.
    pub fn scroll_to_active(&mut self, viewport_height: f32, font: &dyn FontMetrics) {
        if !(viewport_height > 0.0 && viewport_height.is_finite()) {
            return;
        }
        let Some(row) = self.active_row else {
            return;
        };
        let Some(vis_idx) = self.visible_index_of(row) else {
            return;
        };
        let rh = font.row_height().max(1.0);
        #[allow(clippy::cast_precision_loss)]
        let row_top = (vis_idx as f32) * rh;
        let row_bot = row_top + rh;
        if row_top < self.scroll_y {
            self.scroll_y = row_top;
        } else if row_bot > self.scroll_y + viewport_height {
            self.scroll_y = (row_bot - viewport_height).max(0.0);
        }
    }

    /// Finds the next visible row index (wrapping around) matching `predicate`, starting after
    /// `active_row`.
    #[must_use]
    pub fn find_next<F>(&self, mut predicate: F) -> Option<usize>
    where
        F: FnMut(usize) -> bool,
    {
        if let Some(vis) = self.visible_slice() {
            let vn = vis.len();
            if vn == 0 {
                return None;
            }
            let start = self
                .active_row
                .map_or(0, |r| vis.partition_point(|&x| x <= r) % vn);
            for offset in 0..vn {
                let idx = vis[(start + offset) % vn];
                if predicate(idx) {
                    return Some(idx);
                }
            }
            return None;
        }
        let n = self.row_count();
        if n == 0 {
            return None;
        }
        let start = self.active_row.map_or(0, |r| (r + 1) % n);
        for offset in 0..n {
            let idx = (start + offset) % n;
            if predicate(idx) {
                return Some(idx);
            }
        }
        None
    }

    /// Finds the previous visible row index (wrapping around) matching `predicate`, starting
    /// before `active_row`.
    #[must_use]
    pub fn find_prev<F>(&self, mut predicate: F) -> Option<usize>
    where
        F: FnMut(usize) -> bool,
    {
        if let Some(vis) = self.visible_slice() {
            let vn = vis.len();
            if vn == 0 {
                return None;
            }
            let start = self.active_row.map_or(vn - 1, |r| {
                let pos = vis.partition_point(|&x| x < r);
                if pos == 0 { vn - 1 } else { pos - 1 }
            });
            for offset in 0..vn {
                let idx = vis[(start + vn - offset) % vn];
                if predicate(idx) {
                    return Some(idx);
                }
            }
            return None;
        }
        let n = self.row_count();
        if n == 0 {
            return None;
        }
        let start = self.active_row.map_or(n - 1, |r| (r + n - 1) % n);
        for offset in 0..n {
            let idx = (start + n - offset) % n;
            if predicate(idx) {
                return Some(idx);
            }
        }
        None
    }

    #[inline]
    fn set_bit(&mut self, row: usize, val: bool) {
        let w = row >> 6;
        let mask = 1u64 << (row & 63);
        let word = &mut self.selected_bits[w];
        let had = (*word & mask) != 0;
        if val && !had {
            *word |= mask;
            self.selected_count += 1;
            self.single_is_active = false;
        } else if !val && had {
            *word &= !mask;
            self.selected_count -= 1;
            self.all_rows_selected = false;
            self.single_is_active = false;
        }
    }

    fn clear_selection(&mut self) {
        if self.selected_count == 0 {
            return;
        }
        self.all_rows_selected = false;
        let was_single = self.single_is_active;
        self.single_is_active = false;
        if was_single
            && let Some(r) = self.active_row
            && (r >> 6) < self.selected_bits.len()
        {
            self.selected_bits[r >> 6] = 0;
            self.selected_count = 0;
            return;
        }
        self.selected_bits.fill(0);
        self.selected_count = 0;
    }

    fn first_selected(&self) -> Option<usize> {
        for (wi, &word) in self.selected_bits.iter().enumerate() {
            if word != 0 {
                return Some(wi * 64 + word.trailing_zeros() as usize);
            }
        }
        None
    }

    fn last_selected(&self) -> Option<usize> {
        let n = self.row_count();
        for (wi, &word_raw) in self.selected_bits.iter().enumerate().rev() {
            let base = wi * 64;
            if base >= n {
                continue;
            }
            let rem = n - base;
            let word = if rem < 64 {
                word_raw & ((1u64 << rem) - 1)
            } else {
                word_raw
            };
            if word != 0 {
                return Some(base + (63 - word.leading_zeros() as usize));
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FixedFont;
    impl FontMetrics for FixedFont {
        fn row_height(&self) -> f32 {
            20.0
        }
    }

    #[test]
    fn column_visibility_defaults_show_effect_and_margins() {
        let vis = ColumnVisibility::default();
        assert!(vis.line_number && vis.layer && vis.start && vis.end && vis.cps && vis.style);
        assert!(
            vis.actor && vis.effect && vis.margin_l && vis.margin_r && vis.margin_v && vis.text
        );
        assert!(!vis.second);
    }

    #[test]
    fn selection_semantics_overlap_and_visible_rows() {
        let mut grid = GridModel::new();
        assert!(
            grid.columns.actor
                && grid.columns.effect
                && grid.columns.margin_l
                && grid.columns.margin_r
                && grid.columns.margin_v
                && grid.columns.cps
        );

        let rows = vec![
            RowTiming {
                start_cs: 0,
                end_cs: 200,
                is_comment: false,
            },
            RowTiming {
                start_cs: 150,
                end_cs: 300,
                is_comment: false,
            },
            RowTiming {
                start_cs: 400,
                end_cs: 500,
                is_comment: false,
            },
            RowTiming {
                start_cs: 450,
                end_cs: 550,
                is_comment: true,
            },
        ];
        grid.load_rows(&rows);

        grid.ctrl_click(0);
        assert_eq!(grid.selected_count(), 1);
        assert!(grid.is_selected(0));

        assert!(grid.overlaps_active(1));
        assert!(!grid.overlaps_active(0));
        assert!(!grid.overlaps_active(2));
        assert!(!grid.overlaps_active(3));

        grid.shift_click(2);
        assert_eq!(grid.selected_count(), 3);
        assert_eq!(grid.active_row(), Some(2));

        let mut vis = Vec::new();
        grid.visible_rows_into(100.0, &FixedFont, Some(175), &mut vis);
        assert_eq!(vis.len(), 4);
        assert!(vis[0].is_overlapping && vis[0].is_visible_on_video_frame);
        assert!(vis[1].is_overlapping && vis[1].is_visible_on_video_frame);
        assert!(!vis[2].is_overlapping && !vis[2].is_visible_on_video_frame);
        assert!(vis[3].is_comment);

        grid.select_all();
        assert_eq!(grid.selected_count(), 4);
        grid.key_move(KeyNav::End, false, 10);
        assert_eq!(grid.active_row(), Some(3));
        assert_eq!(grid.find_prev(|i| i == 1), Some(1));
    }

    #[test]
    fn incremental_update_row_matches_full_rebuild_randomized() {
        let mut state: u64 = 0x5EED_CAFE_1234_5678;
        let mut next_u32 = || -> u32 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            #[allow(clippy::cast_possible_truncation)]
            (state as u32)
        };

        let n = 64usize;
        let mut rows: Vec<RowTiming> = (0..n)
            .map(|_| {
                let start = next_u32() % 400;
                let dur = next_u32() % 60;
                RowTiming {
                    start_cs: start,
                    end_cs: start + dur,
                    is_comment: (next_u32() % 5) == 0,
                }
            })
            .collect();

        let mut inc = OverlapIndex::default();
        inc.rebuild(&rows);

        for step in 0..400usize {
            let row = (next_u32() as usize) % n;
            let start = next_u32() % 400;
            let dur = if (next_u32() % 8) == 0 {
                0
            } else {
                next_u32() % 80
            };
            let timing = RowTiming {
                start_cs: start,
                end_cs: start + dur,
                is_comment: (next_u32() % 4) == 0,
            };
            rows[row] = timing;
            inc.update_row(row, timing);

            let mut fresh = OverlapIndex::default();
            fresh.rebuild(&rows);
            for r in 0..n {
                assert_eq!(
                    inc.is_overlapping(r),
                    fresh.is_overlapping(r),
                    "mismatch at step {step}, row {r} after editing row {row}"
                );
            }
        }
    }

    #[test]
    fn nested_folds_and_quick_filter_skip_hidden_rows_and_scale_to_200k() {
        let mut model = GridModel::default();
        let timings: Vec<RowTiming> = (0..10)
            .map(|i| RowTiming {
                start_cs: i * 100,
                end_cs: i * 100 + 80,
                is_comment: false,
            })
            .collect();
        model.load_rows(&timings);
        model.set_selection(Some(4), &[4, 5, 6]);
        assert!(model.create_fold_from_selection());
        model.set_selection(Some(2), &[2, 3, 4, 5, 6, 7, 8]);
        assert!(model.create_fold_from_selection());
        assert_eq!(model.visible_row_count(), 4);
        assert_eq!(model.logical_row_at_visible(2), Some(2));
        assert_eq!(model.logical_row_at_visible(3), Some(9));

        model.click(2);
        model.key_move(KeyNav::Down, false, 10);
        assert_eq!(model.active_row(), Some(9));
        model.key_move(KeyNav::Up, false, 10);
        assert_eq!(model.active_row(), Some(2));

        assert!(model.toggle_fold_at(2));
        assert_eq!(model.visible_row_count(), 8);
        assert_eq!(model.next_visible_row(4), Some(7));

        let mask: Vec<u8> = (0..10).map(|i| u8::from(i % 2 == 0)).collect();
        model.set_filter_mask(Some(mask));
        assert_eq!(model.visible_row_count(), 4);
        model.clear_filter();
        assert!(model.expand_all_folds());
        assert_eq!(model.visible_row_count(), 10);

        let big: Vec<RowTiming> = (0..200_000u32)
            .map(|i| RowTiming {
                start_cs: i * 10,
                end_cs: i * 10 + 8,
                is_comment: false,
            })
            .collect();
        model.load_rows(&big);
        model.set_folds(vec![
            FoldRange {
                id: 0,
                start: 100,
                end: 150_000,
                collapsed: true,
            },
            FoldRange {
                id: 1,
                start: 1_000,
                end: 50_000,
                collapsed: true,
            },
        ]);
        assert_eq!(model.visible_row_count(), 50_100);
    }

    #[test]
    fn filter_fold_selection_scroll_and_visible_nav_edge_cases() {
        let empty = GridModel::new();
        assert_eq!(empty.prev_visible_row(1), None);
        assert_eq!(empty.next_visible_row(usize::MAX), None);

        let rows: Vec<RowTiming> = (0..100u32)
            .map(|i| RowTiming {
                start_cs: i * 10,
                end_cs: i * 10 + 8,
                is_comment: false,
            })
            .collect();
        let mut model = GridModel::new();
        model.load_rows(&rows);
        assert_eq!(model.prev_visible_row(500), Some(99));

        model.set_folds(vec![FoldRange {
            id: 0,
            start: 0,
            end: 90,
            collapsed: true,
        }]);
        model.click(95);
        model.scroll_to_active(100.0, &FixedFont);
        assert!(model.scroll_y < 100.0);

        model.set_folds(Vec::new());
        let mut mask = vec![0u8; 100];
        for &r in &[1usize, 5, 9] {
            mask[r] = 1;
        }
        model.set_filter_mask(Some(mask));
        model.click(1);
        model.shift_click(9);
        assert_eq!(model.selected_indices(), vec![1, 5, 9]);
        model.select_all();
        assert_eq!(model.selected_indices(), vec![1, 5, 9]);

        model.set_filter_mask(Some(vec![0u8; 100]));
        assert_eq!(model.active_row(), None);
        assert_eq!(model.selected_count(), 0);
    }

    #[test]
    fn regression_shift_click_ignores_filtered_row_and_collapse_all_keeps_fold_header() {
        let rows: Vec<RowTiming> = (0..20u32)
            .map(|i| RowTiming {
                start_cs: i * 10,
                end_cs: i * 10 + 8,
                is_comment: false,
            })
            .collect();
        let mut model = GridModel::new();
        model.load_rows(&rows);

        model.set_folds(vec![FoldRange {
            id: 0,
            start: 10,
            end: 15,
            collapsed: false,
        }]);
        model.click(13);
        assert!(model.collapse_all_folds());
        assert_eq!(model.active_row(), Some(10));
        assert_eq!(model.selected_indices(), vec![10]);

        model.set_folds(Vec::new());
        let mut mask = vec![0u8; 20];
        mask[2] = 1;
        mask[8] = 1;
        model.set_filter_mask(Some(mask));
        model.click(2);
        model.shift_click(5);
        assert_eq!(model.active_row(), Some(2));
        assert_eq!(model.selected_indices(), vec![2]);
    }

    #[test]
    fn line_filter_swaps_in_o1_keeps_nearest_active_and_scopes_select_all() {
        let mut script = ScriptFile::new_default();
        let sec = script.ensure_events_section_mut();
        for i in 0..6u32 {
            let mut ev = AssEvent::dialogue(
                ass_core::AssTime::from_cs(i * 100),
                ass_core::AssTime::from_cs(i * 100 + 80),
                if i == 1 || i == 4 {
                    r"{\k30}Ka{\kf40}ra".to_owned()
                } else {
                    format!(r"{{\fad(0,500)\an8}}Dialogue {i}")
                },
            );
            if i == 1 || i == 4 {
                ev.set_style("OP-Romaji".to_owned());
            }
            sec.push_event(ev);
        }

        let mut model = GridModel::new();
        model.load_script(&script);
        assert_eq!(model.visible_row_count(), 6);

        model.click(2);
        model.set_line_filter(LineFilter::Karaoke);
        assert_eq!(model.visible_row_count(), 2);
        assert_eq!(model.active_row(), Some(1));
        assert_eq!(model.next_visible_row(1), Some(4));

        model.select_all();
        assert_eq!(model.selected_indices(), vec![1, 4]);

        model.set_line_filter(LineFilter::Dialogue);
        assert_eq!(model.visible_row_count(), 4);
        assert_eq!(model.active_row(), Some(0));
        model.select_all();
        assert_eq!(model.selected_indices(), vec![0, 2, 3, 5]);
    }

    #[test]
    fn single_selected_active_tracks_exact_single_row_state() {
        let mut model = GridModel::new();
        assert_eq!(model.single_selected_active(), None);

        let rows: Vec<RowTiming> = (0..10u32)
            .map(|i| RowTiming {
                start_cs: i * 100,
                end_cs: i * 100 + 80,
                is_comment: false,
            })
            .collect();
        model.load_rows(&rows);
        assert_eq!(model.single_selected_active(), Some(0));

        model.key_move(KeyNav::End, false, 5);
        assert_eq!(model.single_selected_active(), Some(9));

        model.shift_click(7);
        assert_eq!(model.single_selected_active(), None);

        model.click(4);
        assert_eq!(model.single_selected_active(), Some(4));

        model.ctrl_click(6);
        assert_eq!(model.single_selected_active(), None);

        model.ctrl_click(4);
        assert_eq!(model.single_selected_active(), Some(6));

        model.set_selection(Some(2), &[2]);
        assert_eq!(model.single_selected_active(), Some(2));

        model.select_all();
        assert_eq!(model.single_selected_active(), None);
    }

    #[test]
    fn uniform_shift_fast_path_matches_rebuild_and_clamped_shift_falls_back() {
        let base = vec![
            RowTiming {
                start_cs: 500,
                end_cs: 700,
                is_comment: false,
            },
            RowTiming {
                start_cs: 650,
                end_cs: 800,
                is_comment: false,
            },
            RowTiming {
                start_cs: 900,
                end_cs: 1_100,
                is_comment: false,
            },
            // Unsorted start + comment + zero-duration edge cases.
            RowTiming {
                start_cs: 680,
                end_cs: 920,
                is_comment: true,
            },
            RowTiming {
                start_cs: 400,
                end_cs: 450,
                is_comment: false,
            },
            RowTiming {
                start_cs: 850,
                end_cs: 850,
                is_comment: false,
            },
        ];
        let assert_matches_fresh = |fast: &GridModel, rows: &[RowTiming]| {
            let mut fresh = GridModel::new();
            fresh.load_rows(rows);
            assert_eq!(fast.overlap.overlaps, fresh.overlap.overlaps);
            assert_eq!(fast.overlap.sorted_starts, fresh.overlap.sorted_starts);
            assert_eq!(fast.overlap.prefix_max_end, fresh.overlap.prefix_max_end);
            assert_eq!(fast.overlap.rows, fresh.overlap.rows);
        };

        let mut model = GridModel::new();
        model.load_rows(&base);

        // 1. Zero-delta shift hits fast path and keeps state identical.
        assert!(model.overlap.try_uniform_shift(&base));
        assert_matches_fresh(&model, &base);

        // 2. Uniform forward shift (+350 cs) updates timings in O(N) identically to rebuild.
        let fwd: Vec<RowTiming> = base
            .iter()
            .map(|r| RowTiming {
                start_cs: r.start_cs + 350,
                end_cs: r.end_cs + 350,
                is_comment: r.is_comment,
            })
            .collect();
        assert!(model.overlap.try_uniform_shift(&fwd));
        assert_matches_fresh(&model, &fwd);

        // 3. Unclamped uniform backward shift (-150 cs from fwd) hits fast path identically.
        let back_unclamped: Vec<RowTiming> = fwd
            .iter()
            .map(|r| RowTiming {
                start_cs: r.start_cs - 150,
                end_cs: r.end_cs - 150,
                is_comment: r.is_comment,
            })
            .collect();
        assert!(model.overlap.try_uniform_shift(&back_unclamped));
        assert_matches_fresh(&model, &back_unclamped);

        // Follow-up incremental single-row edit after fast-path shift remains exact.
        let edited_row = RowTiming {
            start_cs: 600,
            end_cs: 900,
            is_comment: false,
        };
        let mut after_edit = back_unclamped.clone();
        after_edit[2] = edited_row;
        model.update_row_timing(2, edited_row);
        assert_matches_fresh(&model, &after_edit);

        // 4. Clamped-at-zero backward shift (-750 cs) introduces new overlap -> must fall back.
        let back_clamped: Vec<RowTiming> = after_edit
            .iter()
            .map(|r| RowTiming {
                start_cs: r.start_cs.saturating_sub(750),
                end_cs: r.end_cs.saturating_sub(750),
                is_comment: r.is_comment,
            })
            .collect();
        assert!(!model.overlap.try_uniform_shift(&back_clamped));
        model.update_timings_only(&back_clamped);
        assert_matches_fresh(&model, &back_clamped);
    }

    #[test]
    fn select_all_single_row_and_filtered_single_row_update_single_selected_active() {
        let mut model = GridModel::new();
        let single_row = [RowTiming {
            start_cs: 0,
            end_cs: 100,
            is_comment: false,
        }];
        model.load_rows(&single_row);
        assert_eq!(model.single_selected_active(), Some(0));

        model.clear_selection();
        assert_eq!(model.single_selected_active(), None);

        model.select_all();
        assert_eq!(model.single_selected_active(), Some(0));
        // Second call hits the all_rows_selected early return cleanly.
        model.select_all();
        assert_eq!(model.single_selected_active(), Some(0));

        // Filtered 1-row subset: if active_row is hidden (Some(0)) while only row 1 is visible,
        // single_selected_active must stay None; when active_row is None it selects row 1.
        let mut script = ScriptFile::new_default();
        let sec = script.ensure_events_section_mut();
        sec.push_event(AssEvent::dialogue(
            ass_core::AssTime::from_cs(0),
            ass_core::AssTime::from_cs(100),
            r"{\an8}Dialogue 0".to_owned(),
        ));
        let mut karaoke_ev = AssEvent::dialogue(
            ass_core::AssTime::from_cs(120),
            ass_core::AssTime::from_cs(220),
            r"{\k30}Ka".to_owned(),
        );
        karaoke_ev.set_style("OP-Romaji".to_owned());
        sec.push_event(karaoke_ev);

        model.load_script(&script);
        model.set_line_filter(LineFilter::Karaoke);
        model.set_selection(Some(0), &[0]);
        model.select_all();
        assert_eq!(model.selected_indices(), vec![1]);
        assert_eq!(model.single_selected_active(), None);

        model.set_selection(None, &[]);
        model.select_all();
        assert_eq!(model.active_row(), Some(1));
        assert_eq!(model.single_selected_active(), Some(1));

        // Large-model click across different bitset words via fast & slow paths.
        let many: Vec<RowTiming> = (0..200u32)
            .map(|i| RowTiming {
                start_cs: i * 10,
                end_cs: i * 10 + 5,
                is_comment: false,
            })
            .collect();
        model.load_rows(&many);
        model.click(130);
        assert_eq!(model.single_selected_active(), Some(130));
        model.clear_selection();
        model.click(130);
        assert_eq!(model.single_selected_active(), Some(130));
    }

    #[test]
    fn prune_hidden_selections_preserves_single_is_active_invariant() {
        let mut model = GridModel::new();
        let rows = vec![
            RowTiming {
                start_cs: 0,
                end_cs: 100,
                is_comment: false,
            },
            RowTiming {
                start_cs: 100,
                end_cs: 200,
                is_comment: false,
            },
            RowTiming {
                start_cs: 200,
                end_cs: 300,
                is_comment: false,
            },
        ];
        model.load_rows(&rows);
        // Select rows 0 and 2, with row 0 active, then filter to mask out row 2.
        model.set_selection(Some(0), &[0, 2]);
        model.set_filter_mask(Some(vec![1, 1, 0]));
        assert_eq!(model.selected_indices(), vec![0]);
        assert_eq!(
            model.single_selected_active(),
            Some(0),
            "single_is_active must reflect remaining single active selection after pruning hidden rows"
        );
    }

    #[test]
    fn ctrl_click_deselect_updates_anchor_and_delta_filter_updates_visibility() {
        let mut model = GridModel::new();
        let rows = (0..4)
            .map(|i| RowTiming {
                start_cs: i * 100,
                end_cs: (i + 1) * 100,
                is_comment: false,
            })
            .collect::<Vec<_>>();
        model.load_rows(&rows);
        model.click(1);
        model.ctrl_click(3); // anchor_row = Some(3), selected = {1, 3}
        model.ctrl_click(3); // deselects 3 -> anchor_row must move from 3 to remaining active (1)
        model.shift_click(0); // should select 0..=1, NOT 0..=3
        assert_eq!(model.selected_indices(), vec![0, 1]);

        model.set_filter_mask(Some(vec![1, 0, 1, 1]));
        assert_eq!(model.visible_row_count(), 3);
        assert!(model.update_filter_mask_row(1, true));
        assert_eq!(model.visible_row_count(), 4);
        assert_eq!(model.logical_row_at_visible(1), Some(1));
        assert!(model.update_filter_mask_row(2, false));
        assert_eq!(model.visible_row_count(), 3);
        assert_eq!(model.logical_row_at_visible(2), Some(3));
    }

    #[test]
    fn opus_33_move_and_swap_preserve_collapsed_and_nested_folds() {
        let mut model = GridModel::new();
        let rows: Vec<RowTiming> = (0..7)
            .map(|i| RowTiming {
                start_cs: i * 100,
                end_cs: (i + 1) * 100,
                is_comment: false,
            })
            .collect();
        model.load_rows(&rows);
        // Collapsed outer fold 1..=4 (containing nested collapsed fold 2..=3).
        let folds = vec![
            FoldRange {
                id: 1,
                start: 1,
                end: 4,
                collapsed: true,
            },
            FoldRange {
                id: 2,
                start: 2,
                end: 3,
                collapsed: true,
            },
        ];
        model.set_folds(folds.clone());
        assert_eq!(model.collapsed_fold_span_at(1), Some((1, 4)));

        // Move collapsed header row 1 down past row 5 -> entire [1, 2, 3, 4] block shifts to 2..=5.
        let order_down = model
            .move_selection_permutation(true, &[1])
            .expect("collapsed fold moves down atomically");
        assert_eq!(order_down, vec![0, 5, 1, 2, 3, 4, 6]);
        let remapped = ass_core::extradata::remapped_folds_preserving_order(&folds, &order_down);
        assert_eq!(
            remapped,
            vec![
                FoldRange {
                    id: 1,
                    start: 2,
                    end: 5,
                    collapsed: true,
                },
                FoldRange {
                    id: 2,
                    start: 3,
                    end: 4,
                    collapsed: true,
                },
            ]
        );

        // Moving row 0 up is a no-op; swapping collapsed fold header 1 with row 6 stays atomic.
        assert_eq!(model.move_selection_permutation(false, &[0]), None);
        let swap_order = model
            .swap_lines_permutation(1, 6)
            .expect("swap collapsed fold with tail row");
        assert_eq!(swap_order, vec![0, 6, 5, 1, 2, 3, 4]);
        let swap_remapped =
            ass_core::extradata::remapped_folds_preserving_order(&folds, &swap_order);
        assert_eq!(
            swap_remapped,
            vec![
                FoldRange {
                    id: 1,
                    start: 3,
                    end: 6,
                    collapsed: true,
                },
                FoldRange {
                    id: 2,
                    start: 4,
                    end: 5,
                    collapsed: true,
                },
            ]
        );

        // Filtered gap at row 5 while collapsed fold 1..=4 moves down across row 6: fold stays contiguous.
        model.set_filter_mask(Some(vec![1, 1, 1, 1, 1, 0, 1]));
        let filtered_down = model
            .move_selection_permutation(true, &[1])
            .expect("filtered move down");
        assert_eq!(filtered_down, vec![0, 6, 5, 1, 2, 3, 4]);
        let filtered_remapped =
            ass_core::extradata::remapped_folds_preserving_order(&folds, &filtered_down);
        assert_eq!(filtered_remapped[0].start, 3);
        assert_eq!(filtered_remapped[0].end, 6);
    }

    #[test]
    fn w24_12_create_fold_from_selection_refuses_line_filter_hidden_rows() {
        let mut script = ScriptFile::new_default();
        let sec = script.ensure_events_section_mut();
        for i in 0..5u32 {
            let mut ev = AssEvent::dialogue(
                ass_core::AssTime::from_cs(i * 100),
                ass_core::AssTime::from_cs(i * 100 + 80),
                if i == 2 {
                    r"{\k30}Ka{\kf40}ra".to_owned()
                } else {
                    format!(r"{{\fad(0,200)}}Dial {i}")
                },
            );
            if i == 2 {
                ev.set_style("OP-Romaji".to_owned());
            }
            sec.push_event(ev);
        }

        let mut model = GridModel::new();
        model.load_script(&script);
        model.set_line_filter(LineFilter::Dialogue);
        model.click(1);
        model.shift_click(3);
        assert_eq!(model.selected_indices(), vec![1, 3]);

        assert!(
            !model.create_fold_from_selection(),
            "must refuse folding across row 2 hidden by LineFilter::Dialogue"
        );
        assert_eq!(model.folds(), []);

        // Clear line filter: now 1..=3 is contiguous and folds cleanly.
        model.set_line_filter(LineFilter::All);
        model.click(1);
        model.shift_click(3);
        assert!(model.create_fold_from_selection());
        assert_eq!(model.folds().len(), 1);
    }
}
