//! Precomputed interval index (sorted starts + prefix max-end) for O(log n) time-overlap
//! matching between main subtitle lines and second subtitle lines.
//!
//! Designed so a per-line group classifier (e.g. from the upcoming `line-class` crate:
//! `Dialogue`, `Karaoke`, `KaraokeTranslation`, `Template`, `Generated`) can be plugged in
//! with a single call without depending on that crate.

use ass_core::{EventKind, ScriptFile};

/// Matching group for a subtitle line.
///
/// Only lines in the same non-[`MatchGroup::Excluded`] group match each other.
/// When the `line-class` crate lands (`Dialogue`, `Karaoke`, `KaraokeTranslation`,
/// `Template`, `Generated`), map:
/// - `Dialogue` -> `MatchGroup::Dialogue`
/// - `Karaoke` -> `MatchGroup::Karaoke`
/// - `KaraokeTranslation` -> `MatchGroup::Custom(1)` (or `Dialogue` as desired)
/// - `Template` / `Generated` -> `MatchGroup::Excluded`
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum MatchGroup {
    /// Normal dialogue line.
    #[default]
    Dialogue,
    /// Karaoke line.
    Karaoke,
    /// Custom group tag for future classifications.
    Custom(u8),
    /// Never matched (e.g. `Template`, `Generated`, or comment lines).
    Excluded,
}

impl MatchGroup {
    /// Default group when no external classifier is plugged in.
    #[inline]
    #[must_use]
    pub const fn default_for_kind(kind: EventKind) -> Self {
        match kind {
            EventKind::Dialogue => Self::Dialogue,
            EventKind::Comment => Self::Excluded,
        }
    }
}

/// One time-overlap match in the second subtitle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MatchHit {
    /// 0-based event index in the second subtitle script.
    pub second_row: usize,
    /// Overlap duration in centiseconds (`> 0`).
    pub overlap_cs: u32,
    /// Start time of the second-subtitle event in centiseconds.
    pub start_cs: u32,
    /// End time of the second-subtitle event in centiseconds.
    pub end_cs: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct IntervalEntry {
    start_cs: u32,
    end_cs: u32,
    group: MatchGroup,
}

#[inline]
const fn pack_key(start_cs: u32, row: usize) -> u64 {
    ((start_cs as u64) << 32) | ((row as u64) & 0xFFFF_FFFF)
}

#[inline]
const fn unpack_row(key: u64) -> usize {
    (key & 0xFFFF_FFFF) as usize
}

/// Sorted-starts + prefix-max-end interval index supporting O(log n) overlap queries
/// and incremental single-row updates.
#[derive(Debug, Default, Clone)]
pub struct IntervalIndex {
    entries: Vec<IntervalEntry>,
    /// Packed `(start_cs << 32) | row_idx`, sorted ascending.
    sorted_starts: Vec<u64>,
    /// `prefix_max_end[i] = max(entries[unpack_row(sorted_starts[j])].end_cs for j in 0..=i)`.
    prefix_max_end: Vec<u32>,
    /// Monotonic revision bumped on every rebuild, row update, or group change.
    revision: u64,
}

impl IntervalIndex {
    /// Creates an empty interval index.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of indexed rows.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` when empty.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Current revision counter (incremented on every mutation).
    #[inline]
    #[must_use]
    pub const fn revision(&self) -> u64 {
        self.revision
    }

    /// Rebuilds the index from `script` using default [`MatchGroup::default_for_kind`] groups.
    pub fn rebuild_from_script(&mut self, script: &ScriptFile) {
        self.rebuild_from_script_with_groups(script, &[]);
    }

    /// Rebuilds the index from `script` with an optional per-line group slice.
    ///
    /// Rows beyond `groups.len()` fall back to [`MatchGroup::default_for_kind`].
    pub fn rebuild_from_script_with_groups(&mut self, script: &ScriptFile, groups: &[MatchGroup]) {
        let count = script
            .events_section()
            .map_or(0, ass_core::EventsSection::event_count);
        self.entries.clear();
        self.entries.reserve(count);
        self.sorted_starts.clear();
        self.sorted_starts.reserve(count);

        for (row, ev) in script.events().enumerate() {
            let start_cs = ev.start().as_cs();
            let end_cs = ev.end().as_cs().max(start_cs);
            let group = groups
                .get(row)
                .copied()
                .unwrap_or_else(|| MatchGroup::default_for_kind(ev.kind()));
            self.entries.push(IntervalEntry {
                start_cs,
                end_cs,
                group,
            });
            self.sorted_starts.push(pack_key(start_cs, row));
        }

        self.sorted_starts.sort_unstable();
        self.recompute_prefix_max_from(0);
        self.revision = self.revision.wrapping_add(1);
    }

    /// Plugs in a per-line group classification in one call (e.g. from `line-class`).
    ///
    /// Rows beyond `groups.len()` keep their existing group.
    pub fn set_groups(&mut self, groups: &[MatchGroup]) {
        let limit = self.entries.len().min(groups.len());
        let mut changed = false;
        for i in 0..limit {
            if self.entries[i].group != groups[i] {
                self.entries[i].group = groups[i];
                changed = true;
            }
        }
        if changed {
            self.revision = self.revision.wrapping_add(1);
        }
    }

    /// Updates the group of a single row without touching interval geometry.
    pub fn set_row_group(&mut self, row: usize, group: MatchGroup) {
        if let Some(entry) = self.entries.get_mut(row)
            && entry.group != group
        {
            entry.group = group;
            self.revision = self.revision.wrapping_add(1);
        }
    }

    /// Incrementally updates one row's start/end timing (and optionally group) in O(log n)
    /// search + local `prefix_max_end` repair.
    pub fn update_row(
        &mut self,
        row: usize,
        start_cs: u32,
        end_cs: u32,
        group: Option<MatchGroup>,
    ) {
        let Some(entry) = self.entries.get_mut(row) else {
            return;
        };
        let end_cs = end_cs.max(start_cs);
        let old_start = entry.start_cs;
        let old_end = entry.end_cs;
        let new_group = group.unwrap_or(entry.group);
        if old_start == start_cs && old_end == end_cs && entry.group == new_group {
            return;
        }

        entry.start_cs = start_cs;
        entry.end_cs = end_cs;
        entry.group = new_group;

        if old_start != start_cs {
            let old_key = pack_key(old_start, row);
            let new_key = pack_key(start_cs, row);
            if let Ok(old_pos) = self.sorted_starts.binary_search(&old_key) {
                self.sorted_starts.remove(old_pos);
                let new_pos = self.sorted_starts.partition_point(|&k| k < new_key);
                self.sorted_starts.insert(new_pos, new_key);
                let repair_from = old_pos.min(new_pos);
                self.recompute_prefix_max_from(repair_from);
            } else {
                self.sorted_starts.sort_unstable();
                self.recompute_prefix_max_from(0);
            }
        } else if old_end != end_cs {
            let key = pack_key(start_cs, row);
            if let Ok(pos) = self.sorted_starts.binary_search(&key) {
                self.repair_prefix_max_local(pos);
            } else {
                self.recompute_prefix_max_from(0);
            }
        }

        self.revision = self.revision.wrapping_add(1);
    }

    fn recompute_prefix_max_from(&mut self, from: usize) {
        self.prefix_max_end.resize(self.sorted_starts.len(), 0);
        let mut running = if from > 0 {
            self.prefix_max_end[from - 1]
        } else {
            0
        };
        for i in from..self.sorted_starts.len() {
            let r = unpack_row(self.sorted_starts[i]);
            let end_cs = self.entries[r].end_cs;
            if end_cs > running {
                running = end_cs;
            }
            self.prefix_max_end[i] = running;
        }
    }

    fn repair_prefix_max_local(&mut self, from: usize) {
        let mut running = if from > 0 {
            self.prefix_max_end[from - 1]
        } else {
            0
        };
        for i in from..self.sorted_starts.len() {
            let r = unpack_row(self.sorted_starts[i]);
            let end_cs = self.entries[r].end_cs;
            if end_cs > running {
                running = end_cs;
            }
            if self.prefix_max_end[i] == running {
                break;
            }
            self.prefix_max_end[i] = running;
        }
    }

    /// Queries all second-subtitle rows overlapping `[start_cs, end_cs)` with matching `query_group`.
    ///
    /// Results are written into `out` (reusing its capacity: **0 heap allocations** once warmed)
    /// sorted by **best overlap first** (largest `overlap_cs`, tie-broken by closest start time,
    /// then ascending `second_row`).
    pub fn query_overlaps_into(
        &self,
        start_cs: u32,
        end_cs: u32,
        query_group: MatchGroup,
        out: &mut Vec<MatchHit>,
    ) {
        out.clear();
        if query_group == MatchGroup::Excluded
            || self.sorted_starts.is_empty()
            || end_cs <= start_cs
        {
            return;
        }

        let hi_key = pack_key(end_cs, 0);
        let hi = self.sorted_starts.partition_point(|&k| k < hi_key);
        if hi == 0 {
            return;
        }

        let mut i = hi;
        while i > 0 {
            i -= 1;
            if self.prefix_max_end[i] <= start_cs {
                break;
            }
            let row = unpack_row(self.sorted_starts[i]);
            let entry = self.entries[row];
            if entry.group != query_group {
                continue;
            }
            if entry.end_cs > start_cs && entry.start_cs < end_cs {
                let ov_start = entry.start_cs.max(start_cs);
                let ov_end = entry.end_cs.min(end_cs);
                let overlap_cs = ov_end.saturating_sub(ov_start);
                if overlap_cs > 0 {
                    out.push(MatchHit {
                        second_row: row,
                        overlap_cs,
                        start_cs: entry.start_cs,
                        end_cs: entry.end_cs,
                    });
                }
            }
        }

        if out.len() > 1 {
            out.sort_unstable_by(|a, b| {
                b.overlap_cs
                    .cmp(&a.overlap_cs)
                    .then_with(|| {
                        a.start_cs
                            .abs_diff(start_cs)
                            .cmp(&b.start_cs.abs_diff(start_cs))
                    })
                    .then_with(|| a.second_row.cmp(&b.second_row))
            });
        }
    }

    /// Returns the single best overlapping match in O(log n) with **zero heap allocations**.
    #[inline]
    #[must_use]
    pub fn best_match(
        &self,
        start_cs: u32,
        end_cs: u32,
        query_group: MatchGroup,
    ) -> Option<MatchHit> {
        if query_group == MatchGroup::Excluded
            || self.sorted_starts.is_empty()
            || end_cs <= start_cs
        {
            return None;
        }

        let hi_key = pack_key(end_cs, 0);
        let hi = self.sorted_starts.partition_point(|&k| k < hi_key);
        if hi == 0 {
            return None;
        }

        let mut best: Option<MatchHit> = None;
        let mut i = hi;
        while i > 0 {
            i -= 1;
            if self.prefix_max_end[i] <= start_cs {
                break;
            }
            let row = unpack_row(self.sorted_starts[i]);
            let entry = self.entries[row];
            if entry.group != query_group {
                continue;
            }
            if entry.end_cs > start_cs && entry.start_cs < end_cs {
                let ov_start = entry.start_cs.max(start_cs);
                let ov_end = entry.end_cs.min(end_cs);
                let overlap_cs = ov_end.saturating_sub(ov_start);
                if overlap_cs == 0 {
                    continue;
                }
                let cand = MatchHit {
                    second_row: row,
                    overlap_cs,
                    start_cs: entry.start_cs,
                    end_cs: entry.end_cs,
                };
                let is_better = match best {
                    None => true,
                    Some(cur) => {
                        cand.overlap_cs > cur.overlap_cs
                            || (cand.overlap_cs == cur.overlap_cs
                                && (cand.start_cs.abs_diff(start_cs)
                                    < cur.start_cs.abs_diff(start_cs)
                                    || (cand.start_cs.abs_diff(start_cs)
                                        == cur.start_cs.abs_diff(start_cs)
                                        && cand.second_row < cur.second_row)))
                    }
                };
                if is_better {
                    best = Some(cand);
                }
            }
        }
        best
    }
}
