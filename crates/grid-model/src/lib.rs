//! High-performance view model for the subtitle grid supporting 200,000+ lines
//! (mirrors Aegisub `src/base_grid.cpp` and `src/selection_controller.cpp`).
//!
//! Uses a bitset selection model (O(N/64) select-all in ~1 µs), an interval-sweep overlap index
//! with incremental single-row updates (< 10 µs), and allocation-free visible-row flag queries.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

pub use ass_core::FoldRange;
use ass_core::{AssEvent, EventKind};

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

/// Column visibility configuration (defaults hide `Actor` and `Margins` per user preference).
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
            actor: false,
            effect: false,
            margin_l: false,
            margin_r: false,
            margin_v: false,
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
        while lo + step < len && slice[lo + step] < key {
            lo += step;
            step <<= 1;
        }
        let hi = (lo + step).min(len);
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
    /// Packed `(start_cs << 32) | row_idx` sorted ascending for fast sweep & range queries.
    sorted_starts: Vec<u64>,
    /// Running maximum `end_cs` up to each position in `sorted_starts` (enables O(log N) pruning).
    prefix_max_end: Vec<u32>,
    /// Overlap flag per logical row (`0` = no overlap, `1` = overlaps another non-comment row).
    overlaps: Vec<u8>,
    /// Reusable scratch buffer of `(row_idx, hint_pos)` for incremental neighbour re-evaluation
    /// (0 allocs in steady state).
    scratch_affected: Vec<(usize, usize)>,
}

impl OverlapIndex {
    /// Rebuilds the overlap index from a slice of [`RowTiming`] entries.
    ///
    /// Runs in a single O(N) pass when `rows` are already ordered by `start_cs` (the common case
    /// for subtitle scripts), falling back to an O(N log N) sort + sweep otherwise.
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

        let mut sorted = true;
        let mut prev_start = 0u32;
        let mut max_end = 0u32;
        let mut max_end_row = usize::MAX;

        for (i, r) in rows.iter().enumerate() {
            if !r.is_comment && r.end_cs > r.start_cs {
                #[allow(clippy::cast_possible_truncation)]
                let packed = (u64::from(r.start_cs) << 32) | (i as u64);
                self.sorted_starts.push(packed);
                if sorted {
                    if r.start_cs < prev_start {
                        sorted = false;
                    } else {
                        prev_start = r.start_cs;
                        if max_end_row != usize::MAX && r.start_cs < max_end {
                            self.overlaps[i] = 1;
                            self.overlaps[max_end_row] = 1;
                        }
                        if r.end_cs > max_end {
                            max_end = r.end_cs;
                            max_end_row = i;
                        }
                        self.prefix_max_end.push(max_end);
                    }
                }
            }
        }

        if !sorted {
            self.sorted_starts.sort_unstable();
            self.overlaps.fill(0);
            self.prefix_max_end.clear();

            max_end = 0;
            max_end_row = usize::MAX;
            for &packed in &self.sorted_starts {
                #[allow(clippy::cast_possible_truncation)]
                let idx = (packed & 0xFFFF_FFFF) as usize;
                let r = self.rows[idx];
                if max_end_row != usize::MAX && r.start_cs < max_end {
                    self.overlaps[idx] = 1;
                    self.overlaps[max_end_row] = 1;
                }
                if r.end_cs > max_end {
                    max_end = r.end_cs;
                    max_end_row = idx;
                }
                self.prefix_max_end.push(max_end);
            }
        }
    }

    #[inline]
    fn is_active_timing(t: RowTiming) -> bool {
        !t.is_comment && t.end_cs > t.start_cs
    }

    /// Returns `true` if `row` overlaps at least one other active row in the current index,
    /// using `hint` as a starting position in `sorted_starts`.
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

    /// Incrementally updates overlap status for a single edited row, maintaining exact overlap
    /// flags for `row` AND every neighbour that gained or lost an overlap (bit-identical to
    /// [`OverlapIndex::rebuild`]). Zero heap allocations in steady state.
    #[allow(clippy::too_many_lines)]
    pub fn update_row(&mut self, row: usize, new_timing: RowTiming) {
        if row >= self.rows.len() {
            return;
        }
        let old_timing = self.rows[row];
        let old_active = Self::is_active_timing(old_timing);
        let new_active = Self::is_active_timing(new_timing);

        // Locate `row`'s current entry once (single binary search).
        #[allow(clippy::cast_possible_truncation)]
        let old_pos = if old_active {
            let old_packed = (u64::from(old_timing.start_cs) << 32) | (row as u64);
            self.sorted_starts.binary_search(&old_packed).ok()
        } else {
            None
        };

        // 1. Collect previous neighbours of `row` before mutating `sorted_starts`, using
        //    galloping search from `old_pos` instead of a full-array binary search.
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

        // 2. Re-position the packed entry. When the row stays active (the common edit) it is
        //    located via local gallop from `old_pos` and moved with a bounded rotate.
        self.rows[row] = new_timing;

        #[allow(clippy::cast_possible_truncation)]
        let new_packed = (u64::from(new_timing.start_cs) << 32) | (row as u64);
        let new_pos = match (old_pos, new_active) {
            (Some(op), true) => {
                let p = partition_point_near(&self.sorted_starts, op, new_packed);
                let target = if p > op { p - 1 } else { p };
                if target > op {
                    self.sorted_starts[op..=target].rotate_left(1);
                } else if target < op {
                    self.sorted_starts[target..=op].rotate_right(1);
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
                Some(pos)
            }
            (None, false) => None,
        };

        // 3. Repair `prefix_max_end` from the earliest touched position until values converge.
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

        // 4. Mark `row` and all its new neighbours (galloping from `new_pos`).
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

        // 5. Re-evaluate every previous neighbour so cleared overlaps are reset accurately.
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

/// Subtitle grid view model with bitset multi-selection, scroll geometry, and incremental overlap
/// tracking.
#[derive(Debug, Default, Clone)]
pub struct GridModel {
    pub columns: ColumnVisibility,
    pub scroll_y: f32,
    active_row: Option<usize>,
    anchor_row: Option<usize>,
    selected_bits: Vec<u64>,
    selected_count: usize,
    overlap: OverlapIndex,
    /// Aegisub-compatible line folds (`_aegi_folddata`), sorted by `(start, Reverse(end))`.
    folds: Vec<FoldRange>,
    /// Optional quick-filter pass mask (`1` = passes filter, `0` = hidden). `None` when inactive.
    filter_mask: Option<Vec<u8>>,
    /// Sorted logical row indices currently visible when any fold is collapsed or filter is active.
    /// `None` in the common unfiltered/unfolded case (zero per-frame overhead).
    visible_map: Option<Vec<usize>>,
}

impl GridModel {
    /// Creates an empty grid model with default column visibility.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Syncs the model with a slice of [`RowTiming`] entries and rebuilds the overlap index.
    pub fn load_rows(&mut self, rows: &[RowTiming]) {
        let n = rows.len();
        self.overlap.rebuild(rows);
        let words = n.div_ceil(64);
        self.selected_bits.clear();
        self.selected_bits.resize(words, 0);
        self.selected_count = 0;
        if n > 0 {
            self.set_bit(0, true);
            self.active_row = Some(0);
            self.anchor_row = Some(0);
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
        self.rebuild_visible_map();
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

    /// Returns `true` if `row` overlaps the currently active row in time (Aegisub `BaseGrid`
    /// collision highlight, ignoring comments and zero-duration lines).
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

    /// Number of rows currently visible in the grid (after collapsed folds and quick filter).
    #[inline]
    #[must_use]
    pub fn visible_row_count(&self) -> usize {
        self.visible_map
            .as_ref()
            .map_or_else(|| self.row_count(), Vec::len)
    }

    /// Maps a visible grid slot `vis_idx` to its logical script row index.
    #[inline]
    #[must_use]
    pub fn logical_row_at_visible(&self, vis_idx: usize) -> Option<usize> {
        if let Some(map) = &self.visible_map {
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
        if let Some(map) = &self.visible_map {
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
        if let Some(map) = &self.visible_map {
            let pos = map.partition_point(|&r| r <= from);
            map.get(pos).copied()
        } else {
            from.checked_add(1).filter(|&n| n < self.row_count())
        }
    }

    /// Returns the previous visible logical row strictly before `from`, skipping folded/filtered rows.
    #[must_use]
    pub fn prev_visible_row(&self, from: usize) -> Option<usize> {
        if let Some(map) = &self.visible_map {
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

    /// Finds the outermost collapsed fold header containing `row`, if any.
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
        if let Some(active) = self.active_row
            && self.visible_index_of(active).is_none()
        {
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
            }
        }
    }

    /// If a fold starts at `row`, returns `Some((collapsed, line_count))`.
    #[inline]
    #[must_use]
    pub fn fold_header_at(&self, row: usize) -> Option<(bool, usize)> {
        if self.folds.is_empty() {
            return None;
        }
        let mut best: Option<(bool, usize)> = None;
        for f in &self.folds {
            if f.start == row {
                let count = f.end.saturating_sub(f.start) + 1;
                if f.collapsed {
                    return Some((true, count));
                }
                best = Some((false, count));
            }
        }
        best
    }

    /// Returns the fold nesting depth of `row` (`0` when not inside any fold).
    #[inline]
    #[must_use]
    pub fn fold_depth_at(&self, row: usize) -> usize {
        if self.folds.is_empty() {
            return 0;
        }
        self.folds
            .iter()
            .filter(|f| row >= f.start && row <= f.end)
            .count()
    }

    /// Creates a new collapsed fold spanning the selected rows (`min..=max`), allowing nested
    /// folds while rejecting partial crossings. Returns `true` if a fold was created.
    pub fn create_fold_from_selection(&mut self) -> bool {
        let sel = self.selected_indices();
        if sel.len() < 2 {
            return false;
        }
        let start = sel[0];
        let end = sel[sel.len() - 1];
        if start >= end || end >= self.row_count() {
            return false;
        }
        for f in &self.folds {
            if f.start == start && f.end == end {
                return false;
            }
            let disjoint = end < f.start || start > f.end;
            let inside = start >= f.start && end <= f.end;
            let contains = start <= f.start && end >= f.end;
            if !(disjoint || inside || contains) {
                return false;
            }
        }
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
        self.click(start);
        true
    }

    /// Toggles collapse/expand on the fold starting at `row` (or innermost fold containing `row`).
    pub fn toggle_fold_at(&mut self, row: usize) -> bool {
        if self.folds.is_empty() {
            return false;
        }
        let target = self
            .folds
            .iter()
            .enumerate()
            .find(|(_, f)| f.start == row && f.collapsed)
            .or_else(|| {
                self.folds
                    .iter()
                    .enumerate()
                    .rev()
                    .find(|(_, f)| f.start == row)
            })
            .or_else(|| {
                self.folds
                    .iter()
                    .enumerate()
                    .rev()
                    .find(|(_, f)| row >= f.start && row <= f.end)
            })
            .map(|(i, _)| i);
        let Some(idx) = target else {
            return false;
        };
        let start = self.folds[idx].start;
        self.folds[idx].collapsed = !self.folds[idx].collapsed;
        self.rebuild_visible_map();
        if self.folds[idx].collapsed
            && let Some(active) = self.active_row
            && self.visible_index_of(active).is_none()
        {
            self.click(start);
        }
        true
    }

    /// Removes the fold starting at `row` (or innermost fold containing `row`).
    pub fn remove_fold_at(&mut self, row: usize) -> bool {
        if self.folds.is_empty() {
            return false;
        }
        let target = self
            .folds
            .iter()
            .enumerate()
            .rev()
            .find(|(_, f)| f.start == row)
            .or_else(|| {
                self.folds
                    .iter()
                    .enumerate()
                    .rev()
                    .find(|(_, f)| row >= f.start && row <= f.end)
            })
            .map(|(i, _)| i);
        let Some(idx) = target else {
            return false;
        };
        self.folds.remove(idx);
        self.rebuild_visible_map();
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
            if let Some(active) = self.active_row
                && self.visible_index_of(active).is_none()
            {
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
                }
            }
        }
        changed
    }

    /// Sets or clears the quick-filter mask (`1` = visible, `0` = hidden).
    pub fn set_filter_mask(&mut self, mask: Option<Vec<u8>>) {
        self.filter_mask = mask.filter(|m| m.len() == self.row_count());
        self.rebuild_visible_map();
        if self.filter_mask.is_some() {
            let n = self.row_count();
            for r in 0..n {
                if self.filter_mask.as_ref().is_some_and(|m| m[r] == 0) && self.is_selected(r) {
                    self.set_bit(r, false);
                }
            }
        }
        let active_hidden = self
            .active_row
            .is_some_and(|active| self.visible_index_of(active).is_none());
        if active_hidden || (self.active_row.is_none() && self.visible_row_count() > 0) {
            if let Some(first) = self.logical_row_at_visible(0) {
                self.click(first);
            } else {
                self.clear_selection();
                self.active_row = None;
                self.anchor_row = None;
            }
        } else if self.visible_row_count() == 0 {
            self.clear_selection();
            self.active_row = None;
            self.anchor_row = None;
        }
    }

    /// Clears any active quick-filter mask.
    pub fn clear_filter(&mut self) {
        if self.filter_mask.is_some() {
            self.filter_mask = None;
            self.rebuild_visible_map();
        }
    }

    /// Returns `true` when a quick filter is active.
    #[inline]
    #[must_use]
    pub const fn is_filtered(&self) -> bool {
        self.filter_mask.is_some()
    }

    /// Rebuilds `visible_map` in O(N + F) using a difference-array sweep for nested folds.
    fn rebuild_visible_map(&mut self) {
        let has_collapsed = self.folds.iter().any(|f| f.collapsed);
        if !has_collapsed && self.filter_mask.is_none() {
            self.visible_map = None;
            return;
        }
        let n = self.row_count();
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
        let mut vis = Vec::with_capacity(n);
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
            vis.push(row);
        }
        self.visible_map = Some(vis);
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
    }

    /// Plain click: selects only `row` and sets both active & anchor.
    pub fn click(&mut self, row: usize) {
        if row >= self.row_count() {
            return;
        }
        self.clear_selection();
        self.set_bit(row, true);
        self.active_row = Some(row);
        self.anchor_row = Some(row);
    }

    /// Shift+click: selects inclusive range `[anchor..=row]`.
    pub fn shift_click(&mut self, row: usize) {
        if row >= self.row_count() {
            return;
        }
        if self
            .filter_mask
            .as_ref()
            .is_some_and(|m| m.get(row).copied().unwrap_or(0) == 0)
        {
            return;
        }
        let anchor = self.anchor_row.or(self.active_row).unwrap_or(row);
        self.clear_selection();
        let (lo, hi) = if anchor <= row {
            (anchor, row)
        } else {
            (row, anchor)
        };
        if let Some(mask) = &self.filter_mask {
            let mut count = 0usize;
            for (r, &vis) in mask.iter().enumerate().take(hi + 1).skip(lo) {
                if vis != 0 {
                    self.selected_bits[r >> 6] |= 1u64 << (r & 63);
                    count += 1;
                }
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
    }

    /// Ctrl+click: toggles `row`, NEVER leaving zero rows selected (matches Aegisub
    /// `BaseGrid::OnMouseEvent` / Phase 0 invariant).
    pub fn ctrl_click(&mut self, row: usize) {
        if row >= self.row_count() {
            return;
        }
        if self.is_selected(row) {
            if self.selected_count <= 1 {
                // Keep the sole selected row selected.
                self.active_row = Some(row);
                return;
            }
            self.set_bit(row, false);
            if self.active_row == Some(row) {
                self.active_row = self.first_selected();
            }
        } else {
            self.set_bit(row, true);
            self.active_row = Some(row);
            self.anchor_row = Some(row);
        }
    }

    /// Selects all rows in O(N/64) (~1 µs for 200,000 rows), or O(1) if already all selected.
    pub fn select_all(&mut self) {
        let n = self.row_count();
        if n == 0 {
            return;
        }
        if let Some(mask) = &self.filter_mask {
            self.selected_bits.fill(0);
            let mut count = 0usize;
            for (r, &vis) in mask.iter().enumerate() {
                if vis != 0 {
                    self.selected_bits[r >> 6] |= 1u64 << (r & 63);
                    count += 1;
                }
            }
            self.selected_count = count;
            if self.active_row.is_none() {
                self.active_row = self.logical_row_at_visible(0);
            }
        } else {
            if self.selected_count == n {
                if self.active_row.is_none() {
                    self.active_row = self.logical_row_at_visible(0);
                }
                return;
            }
            let full_words = n / 64;
            self.selected_bits[..full_words].fill(u64::MAX);
            let rem = n % 64;
            if rem > 0 {
                self.selected_bits[full_words] = (1u64 << rem) - 1;
            }
            self.selected_count = n;
            if self.active_row.is_none() {
                self.active_row = self.logical_row_at_visible(0);
            }
        }
    }

    /// Keyboard navigation with optional Shift range extension (skips folded/filtered lines).
    pub fn key_move(&mut self, nav: KeyNav, shift: bool, page_rows: usize) {
        let step = page_rows.max(1);
        let next = if let Some(map) = &self.visible_map {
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
        out.clear();
        let n = self.visible_row_count();
        let rh = font.row_height().max(1.0);
        if n == 0 || viewport_height <= 0.0 {
            return;
        }
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let first = (self.scroll_y.max(0.0) / rh).floor() as usize;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let count = (viewport_height / rh).ceil() as usize + 1;
        let start = first.min(n);
        let end = first.saturating_add(count).min(n);
        if start >= end {
            return;
        }

        let has_sel = self.selected_count > 0;
        let active_idx = self.active_row.unwrap_or(usize::MAX);

        if let Some(map) = &self.visible_map {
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
            return;
        }

        // Fast contiguous path using TrustedLen `extend` + pre-sliced buffers (zero per-row
        // capacity or bounds checks).
        let rows = &self.overlap.rows[start..end];
        let overlaps = &self.overlap.overlaps[start..end];
        let single_active_sel =
            self.selected_count == 1 && active_idx != usize::MAX && self.is_selected(active_idx);

        if let Some(vt) = video_time_cs {
            if !has_sel {
                out.extend(rows.iter().zip(overlaps.iter()).enumerate().map(
                    |(offset, (&rt, &ov))| {
                        let row = start + offset;
                        RowFlags {
                            row_index: row,
                            is_comment: rt.is_comment,
                            is_selected: false,
                            is_active: row == active_idx,
                            is_overlapping: ov != 0,
                            is_visible_on_video_frame: !rt.is_comment
                                && vt >= rt.start_cs
                                && vt < rt.end_cs,
                        }
                    },
                ));
            } else if single_active_sel {
                out.extend(rows.iter().zip(overlaps.iter()).enumerate().map(
                    |(offset, (&rt, &ov))| {
                        let row = start + offset;
                        let is_act = row == active_idx;
                        RowFlags {
                            row_index: row,
                            is_comment: rt.is_comment,
                            is_selected: is_act,
                            is_active: is_act,
                            is_overlapping: ov != 0,
                            is_visible_on_video_frame: !rt.is_comment
                                && vt >= rt.start_cs
                                && vt < rt.end_cs,
                        }
                    },
                ));
            } else {
                let sel_bits = &self.selected_bits;
                out.extend(rows.iter().zip(overlaps.iter()).enumerate().map(
                    |(offset, (&rt, &ov))| {
                        let row = start + offset;
                        RowFlags {
                            row_index: row,
                            is_comment: rt.is_comment,
                            is_selected: (sel_bits[row >> 6] & (1u64 << (row & 63))) != 0,
                            is_active: row == active_idx,
                            is_overlapping: ov != 0,
                            is_visible_on_video_frame: !rt.is_comment
                                && vt >= rt.start_cs
                                && vt < rt.end_cs,
                        }
                    },
                ));
            }
        } else if !has_sel {
            out.extend(
                rows.iter()
                    .zip(overlaps.iter())
                    .enumerate()
                    .map(|(offset, (&rt, &ov))| {
                        let row = start + offset;
                        RowFlags {
                            row_index: row,
                            is_comment: rt.is_comment,
                            is_selected: false,
                            is_active: row == active_idx,
                            is_overlapping: ov != 0,
                            is_visible_on_video_frame: false,
                        }
                    }),
            );
        } else if single_active_sel {
            out.extend(
                rows.iter()
                    .zip(overlaps.iter())
                    .enumerate()
                    .map(|(offset, (&rt, &ov))| {
                        let row = start + offset;
                        let is_act = row == active_idx;
                        RowFlags {
                            row_index: row,
                            is_comment: rt.is_comment,
                            is_selected: is_act,
                            is_active: is_act,
                            is_overlapping: ov != 0,
                            is_visible_on_video_frame: false,
                        }
                    }),
            );
        } else {
            let sel_bits = &self.selected_bits;
            out.extend(
                rows.iter()
                    .zip(overlaps.iter())
                    .enumerate()
                    .map(|(offset, (&rt, &ov))| {
                        let row = start + offset;
                        RowFlags {
                            row_index: row,
                            is_comment: rt.is_comment,
                            is_selected: (sel_bits[row >> 6] & (1u64 << (row & 63))) != 0,
                            is_active: row == active_idx,
                            is_overlapping: ov != 0,
                            is_visible_on_video_frame: false,
                        }
                    }),
            );
        }
    }

    /// Adjusts `scroll_y` minimally so `active_row` is fully visible inside `viewport_height`.
    pub fn scroll_to_active(&mut self, viewport_height: f32, font: &dyn FontMetrics) {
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

    /// Computes auto-fitted widths for `Style`, `Actor`, and `Effect` columns using `measure`.
    #[must_use]
    pub fn auto_column_width<'a, I>(
        &self,
        samples: I,
        measure: &dyn TextMeasure,
        pad_px: f32,
    ) -> f32
    where
        I: IntoIterator<Item = &'a str>,
    {
        let mut max_w = 0.0_f32;
        for s in samples {
            let w = measure.measure_width(s);
            if w > max_w {
                max_w = w;
            }
        }
        max_w + pad_px
    }

    /// Finds the next row index (wrapping around) matching `predicate`, starting after
    /// `active_row`.
    #[must_use]
    pub fn find_next<F>(&self, mut predicate: F) -> Option<usize>
    where
        F: FnMut(usize) -> bool,
    {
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

    /// Finds the previous row index (wrapping around) matching `predicate`, starting before
    /// `active_row`.
    #[must_use]
    pub fn find_prev<F>(&self, mut predicate: F) -> Option<usize>
    where
        F: FnMut(usize) -> bool,
    {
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
        } else if !val && had {
            *word &= !mask;
            self.selected_count -= 1;
        }
    }

    fn clear_selection(&mut self) {
        if self.selected_count == 0 {
            return;
        }
        if self.selected_count == 1
            && let Some(r) = self.active_row
            && self.is_selected(r)
        {
            self.selected_bits[r >> 6] &= !(1u64 << (r & 63));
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
    fn selection_semantics_overlap_and_visible_rows() {
        let mut grid = GridModel::new();
        assert!(!grid.columns.actor && !grid.columns.margin_l && grid.columns.cps);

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
            }, // overlaps 0
            RowTiming {
                start_cs: 400,
                end_cs: 500,
                is_comment: false,
            },
            RowTiming {
                start_cs: 450,
                end_cs: 550,
                is_comment: true,
            }, // comment ignored for overlap
        ];
        grid.load_rows(&rows);

        // Ctrl+click on the sole selected row keeps it selected
        grid.ctrl_click(0);
        assert_eq!(grid.selected_count(), 1);
        assert!(grid.is_selected(0));

        // Active-row collision check (Aegisub parity)
        assert!(grid.overlaps_active(1));
        assert!(!grid.overlaps_active(0));
        assert!(!grid.overlaps_active(2));
        assert!(!grid.overlaps_active(3));

        // Shift+click range
        grid.shift_click(2);
        assert_eq!(grid.selected_count(), 3);
        assert_eq!(grid.active_row(), Some(2));

        // Visible rows + flags at video time 175 cs (both 0 and 1 visible & overlapping)
        let mut vis = Vec::new();
        grid.visible_rows_into(100.0, &FixedFont, Some(175), &mut vis);
        assert_eq!(vis.len(), 4);
        assert!(vis[0].is_overlapping && vis[0].is_visible_on_video_frame);
        assert!(vis[1].is_overlapping && vis[1].is_visible_on_video_frame);
        assert!(!vis[2].is_overlapping && !vis[2].is_visible_on_video_frame);
        assert!(vis[3].is_comment);

        // Select all & keyboard navigation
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
        // Inner fold [4..=6], outer fold [2..=8]
        model.set_selection(Some(4), &[4, 5, 6]);
        assert!(model.create_fold_from_selection());
        model.set_selection(Some(2), &[2, 3, 4, 5, 6, 7, 8]);
        assert!(model.create_fold_from_selection());
        // Outer fold is collapsed: rows 3..=8 hidden -> visible: [0, 1, 2, 9]
        assert_eq!(model.visible_row_count(), 4);
        assert_eq!(model.logical_row_at_visible(2), Some(2));
        assert_eq!(model.logical_row_at_visible(3), Some(9));

        // Navigation skips folded rows: from row 2, Down lands on row 9, Up returns to row 2.
        model.click(2);
        model.key_move(KeyNav::Down, false, 10);
        assert_eq!(model.active_row(), Some(9));
        model.key_move(KeyNav::Up, false, 10);
        assert_eq!(model.active_row(), Some(2));

        // Expand outer fold -> inner fold [4..=6] is still collapsed -> visible: [0,1,2,3,4,7,8,9]
        assert!(model.toggle_fold_at(2));
        assert_eq!(model.visible_row_count(), 8);
        assert_eq!(model.next_visible_row(4), Some(7));

        // Quick filter mask keeping only even rows -> intersects with inner collapsed fold.
        let mask: Vec<u8> = (0..10).map(|i| u8::from(i % 2 == 0)).collect();
        model.set_filter_mask(Some(mask));
        // Even rows not in 5..=6: [0, 2, 4, 8]
        assert_eq!(model.visible_row_count(), 4);
        model.clear_filter();
        assert!(model.expand_all_folds());
        assert_eq!(model.visible_row_count(), 10);

        // 200k-line fold + filter performance sanity check.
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

        // Fold 0..=90 -> row 95 is at visible index 5, so scroll_to_active stays near top.
        model.set_folds(vec![FoldRange {
            id: 0,
            start: 0,
            end: 90,
            collapsed: true,
        }]);
        model.click(95);
        model.scroll_to_active(100.0, &FixedFont);
        assert!(model.scroll_y < 100.0);

        // Filter to [1, 5, 9]: shift_click and select_all must not select hidden rows.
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

        // All-zero filter clears active_row and selection.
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

        // Collapse all folds while active is inside fold [10..=15]: active must land on header 10.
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

        // Shift-clicking a filtered-out row must not leave active_row pointing to a hidden row.
        model.set_folds(Vec::new());
        let mut mask = vec![0u8; 20];
        mask[2] = 1;
        mask[8] = 1;
        model.set_filter_mask(Some(mask));
        model.click(2);
        model.shift_click(5); // row 5 is hidden
        assert_eq!(model.active_row(), Some(2));
        assert_eq!(model.selected_indices(), vec![2]);
    }
}
