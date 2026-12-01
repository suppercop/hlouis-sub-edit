//! Precomputed interval index (sorted starts + prefix max-end) for O(log n) time-overlap
//! matching between main subtitle lines and second subtitle lines.
//!
//! Supports both the generic [`MatchGroup`] filter hook and full `line-class` classification
//! (`Dialogue`, `Karaoke`, `KaraokeTranslation`, `Template`, `Generated`) with same-style-first
//! and same-role-second karaoke ranking, plus zero-allocation incremental single-row updates.

use ass_core::{EventKind, ScriptFile};
use line_class::LineClass;

/// Matching group for a subtitle line.
///
/// Only lines in the same non-[`MatchGroup::Excluded`] group match each other.
/// `LineClass` mapping:
/// - `LineClass::Dialogue` -> `MatchGroup::Dialogue`
/// - `LineClass::Karaoke` / `LineClass::KaraokeTranslation` -> `MatchGroup::Karaoke`
/// - `LineClass::Template` / `LineClass::Generated` -> `MatchGroup::Excluded`
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum MatchGroup {
    /// Normal dialogue line.
    #[default]
    Dialogue,
    /// Karaoke or karaoke-translation line.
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

    /// Maps a [`LineClass`] to its [`MatchGroup`].
    ///
    /// - `Dialogue` -> `Dialogue`
    /// - `Karaoke` / `KaraokeTranslation` -> `Karaoke`
    /// - `Template` / `Generated` -> `Excluded` (never matched)
    #[inline]
    #[must_use]
    pub const fn from_line_class(cls: LineClass) -> Self {
        match cls {
            LineClass::Dialogue => Self::Dialogue,
            LineClass::Karaoke | LineClass::KaraokeTranslation => Self::Karaoke,
            LineClass::Template | LineClass::Generated => Self::Excluded,
        }
    }
}

/// Sub-role within [`MatchGroup::Karaoke`] used to prefer `\k <-> \k` and
/// `translation <-> translation` when style names differ.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum KaraokeRole {
    /// Not a karaoke line (or unclassified).
    #[default]
    None = 0,
    /// Timed karaoke line (`LineClass::Karaoke`).
    Karaoke = 1,
    /// Karaoke translation line (`LineClass::KaraokeTranslation`).
    Translation = 2,
}

impl KaraokeRole {
    /// Maps a [`LineClass`] to its [`KaraokeRole`].
    #[inline]
    #[must_use]
    pub const fn from_line_class(cls: LineClass) -> Self {
        match cls {
            LineClass::Karaoke => Self::Karaoke,
            LineClass::KaraokeTranslation => Self::Translation,
            LineClass::Dialogue | LineClass::Template | LineClass::Generated => Self::None,
        }
    }
}

/// Fast, zero-allocation 32-bit FNV-1a hash of a style name (`0` reserved for empty).
#[inline]
#[must_use]
pub const fn style_name_hash(style: &str) -> u32 {
    let bytes = style.as_bytes();
    if bytes.is_empty() {
        return 0;
    }
    let mut h: u32 = 0x811c_9dc5;
    let mut i = 0;
    while i < bytes.len() {
        h ^= bytes[i] as u32;
        h = h.wrapping_mul(0x0100_0193);
        i += 1;
    }
    if h == 0 { 1 } else { h }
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
    role: KaraokeRole,
}

const _: () = assert!(std::mem::size_of::<IntervalEntry>() == 12);

#[inline]
const fn pack_key(start_cs: u32, row: usize) -> u64 {
    ((start_cs as u64) << 32) | ((row as u64) & 0xFFFF_FFFF)
}

#[inline]
const fn unpack_row(key: u64) -> usize {
    (key & 0xFFFF_FFFF) as usize
}

/// Priority tier for karaoke matching:
/// - `3`: same style name AND same karaoke role
/// - `2`: same style name (different role)
/// - `1`: different style name, same role (`\k <-> \k` or `translation <-> translation`)
/// - `0`: different style name and different role (or non-karaoke)
#[inline]
const fn karaoke_priority_tier(
    entry: IntervalEntry,
    entry_style_hash: u32,
    query_group: MatchGroup,
    query_role: KaraokeRole,
    query_style_hash: u32,
) -> u8 {
    if !matches!(query_group, MatchGroup::Karaoke) {
        return 0;
    }
    let same_style = query_style_hash != 0 && entry_style_hash == query_style_hash;
    let same_role = !matches!(query_role, KaraokeRole::None)
        && matches!(
            (entry.role, query_role),
            (KaraokeRole::Karaoke, KaraokeRole::Karaoke)
                | (KaraokeRole::Translation, KaraokeRole::Translation)
        );
    match (same_style, same_role) {
        (true, true) => 3,
        (true, false) => 2,
        (false, true) => 1,
        (false, false) => 0,
    }
}

/// Sorted-starts + prefix-max-end interval index supporting O(log n) overlap queries
/// and incremental single-row updates.
#[derive(Debug, Default, Clone)]
pub struct IntervalIndex {
    entries: Vec<IntervalEntry>,
    /// Optional per-row style-name hash (populated only for classified indexes so unclassified
    /// `entries` stays 12 bytes/row with zero extra memory traffic).
    style_hashes: Vec<u32>,
    /// Packed `(start_cs << 32) | row_idx`, sorted ascending.
    sorted_starts: Vec<u64>,
    /// `prefix_max_end[i] = max(entries[unpack_row(sorted_starts[j])].end_cs for j in 0..=i)`.
    prefix_max_end: Vec<u32>,
    /// Monotonic revision bumped on every rebuild, row update, group change, or filter change.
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

    /// Bumps the revision counter (invalidates downstream grid/panel caches with zero allocations).
    #[inline]
    pub fn bump_revision(&mut self) {
        self.revision = self.revision.wrapping_add(1);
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
        self.style_hashes.clear();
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
                role: KaraokeRole::None,
            });
            self.sorted_starts.push(pack_key(start_cs, row));
        }

        self.sorted_starts.sort_unstable();
        self.recompute_prefix_max_from(0);
        self.revision = self.revision.wrapping_add(1);
    }

    /// Rebuilds the index from `script` using `line-class` classifications and style hashes.
    pub fn rebuild_from_script_classified(&mut self, script: &ScriptFile, classes: &[LineClass]) {
        let count = script
            .events_section()
            .map_or(0, ass_core::EventsSection::event_count);
        self.entries.clear();
        self.entries.reserve(count);
        self.style_hashes.clear();
        self.style_hashes.reserve(count);
        self.sorted_starts.clear();
        self.sorted_starts.reserve(count);

        for (row, ev) in script.events().enumerate() {
            let start_cs = ev.start().as_cs();
            let end_cs = ev.end().as_cs().max(start_cs);
            let (group, role) = classes.get(row).copied().map_or_else(
                || (MatchGroup::default_for_kind(ev.kind()), KaraokeRole::None),
                |cls| {
                    (
                        MatchGroup::from_line_class(cls),
                        KaraokeRole::from_line_class(cls),
                    )
                },
            );
            let style_hash = if matches!(group, MatchGroup::Karaoke) {
                style_name_hash(ev.style())
            } else {
                0
            };
            self.entries.push(IntervalEntry {
                start_cs,
                end_cs,
                group,
                role,
            });
            self.style_hashes.push(style_hash);
            self.sorted_starts.push(pack_key(start_cs, row));
        }

        self.sorted_starts.sort_unstable();
        self.recompute_prefix_max_from(0);
        self.revision = self.revision.wrapping_add(1);
    }

    /// Updates per-row classifications and style hashes in-place without rebuilding intervals.
    pub fn apply_classifications(&mut self, classes: &[LineClass], script: &ScriptFile) {
        let mut changed = false;
        if let Some(sec) = script.events_section() {
            if self.style_hashes.len() < self.entries.len() {
                self.style_hashes.resize(self.entries.len(), 0);
            }
            let limit = self.entries.len().min(classes.len());
            for (row, &cls) in classes.iter().enumerate().take(limit) {
                let group = MatchGroup::from_line_class(cls);
                let role = KaraokeRole::from_line_class(cls);
                let style_hash = if matches!(group, MatchGroup::Karaoke) {
                    sec.get_event(row)
                        .map_or(0, |ev| style_name_hash(ev.style()))
                } else {
                    0
                };
                let entry = &mut self.entries[row];
                if entry.group != group
                    || entry.role != role
                    || self.style_hashes[row] != style_hash
                {
                    entry.group = group;
                    entry.role = role;
                    self.style_hashes[row] = style_hash;
                    changed = true;
                }
            }
        }
        if changed {
            self.revision = self.revision.wrapping_add(1);
        }
    }

    /// Plugs in a per-line group classification in one call.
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
    /// search + local `prefix_max_end` repair. Zero heap allocations.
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
        self.repair_after_timing_change(row, old_start, old_end, start_cs, end_cs);
        self.revision = self.revision.wrapping_add(1);
    }

    /// Incrementally updates one row's timing, [`LineClass`], and style hash in O(log n)
    /// with **zero heap allocations**.
    pub fn update_row_classified(
        &mut self,
        row: usize,
        start_cs: u32,
        end_cs: u32,
        cls: LineClass,
        style_hash: u32,
    ) {
        let Some(entry) = self.entries.get_mut(row) else {
            return;
        };
        let end_cs = end_cs.max(start_cs);
        let old_start = entry.start_cs;
        let old_end = entry.end_cs;
        let new_group = MatchGroup::from_line_class(cls);
        let new_role = KaraokeRole::from_line_class(cls);
        let new_hash = if matches!(new_group, MatchGroup::Karaoke) {
            style_hash
        } else {
            0
        };
        let old_hash = self.style_hashes.get(row).copied().unwrap_or(0);
        if old_start == start_cs
            && old_end == end_cs
            && entry.group == new_group
            && entry.role == new_role
            && old_hash == new_hash
        {
            return;
        }

        entry.start_cs = start_cs;
        entry.end_cs = end_cs;
        entry.group = new_group;
        entry.role = new_role;
        if let Some(slot) = self.style_hashes.get_mut(row) {
            *slot = new_hash;
        }
        self.repair_after_timing_change(row, old_start, old_end, start_cs, end_cs);
        self.revision = self.revision.wrapping_add(1);
    }

    fn repair_after_timing_change(
        &mut self,
        row: usize,
        old_start: u32,
        old_end: u32,
        start_cs: u32,
        end_cs: u32,
    ) {
        if old_start != start_cs {
            let old_key = pack_key(old_start, row);
            let new_key = pack_key(start_cs, row);
            if let Ok(old_pos) = self.sorted_starts.binary_search(&old_key) {
                self.sorted_starts.remove(old_pos);
                let new_pos = self.sorted_starts.partition_point(|&k| k < new_key);
                self.sorted_starts.insert(new_pos, new_key);
                let repair_from = old_pos.min(new_pos);
                let must_reach = old_pos.max(new_pos);
                self.repair_prefix_max_local(repair_from, must_reach);
            } else {
                self.sorted_starts.sort_unstable();
                self.recompute_prefix_max_from(0);
            }
        } else if old_end != end_cs {
            let key = pack_key(start_cs, row);
            if let Ok(pos) = self.sorted_starts.binary_search(&key) {
                self.repair_prefix_max_local(pos, pos);
            } else {
                self.recompute_prefix_max_from(0);
            }
        }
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

    /// Repairs `prefix_max_end` starting at `from`, stopping as soon as `i > must_reach`
    /// and the recomputed running max matches the existing `prefix_max_end[i]`.
    fn repair_prefix_max_local(&mut self, from: usize, must_reach: usize) {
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
            if i > must_reach && self.prefix_max_end[i] == running {
                break;
            }
            self.prefix_max_end[i] = running;
        }
    }

    /// Collects all overlapping hits into `out` without sorting.
    fn collect_overlaps_into(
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
        self.collect_overlaps_into(start_cs, end_cs, query_group, out);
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

    /// Class-, style-, and role-aware overlap query (Rules 1–3).
    ///
    /// For `MatchGroup::Karaoke`, ranks matches by:
    /// 1. Same style name first (and same role before cross-role when style matches)
    /// 2. Same role (`\k <-> \k`, `translation <-> translation`)
    /// 3. Largest overlap duration, closest start time, ascending row index.
    ///
    /// Zero heap allocations when `out` has capacity.
    pub fn query_overlaps_classified_into(
        &self,
        start_cs: u32,
        end_cs: u32,
        query_group: MatchGroup,
        query_role: KaraokeRole,
        query_style_hash: u32,
        out: &mut Vec<MatchHit>,
    ) {
        if !matches!(query_group, MatchGroup::Karaoke) {
            self.query_overlaps_into(start_cs, end_cs, query_group, out);
            return;
        }
        self.collect_overlaps_into(start_cs, end_cs, query_group, out);
        if out.len() > 1 {
            out.sort_unstable_by(|a, b| {
                let ta = karaoke_priority_tier(
                    self.entries[a.second_row],
                    self.style_hashes.get(a.second_row).copied().unwrap_or(0),
                    query_group,
                    query_role,
                    query_style_hash,
                );
                let tb = karaoke_priority_tier(
                    self.entries[b.second_row],
                    self.style_hashes.get(b.second_row).copied().unwrap_or(0),
                    query_group,
                    query_role,
                    query_style_hash,
                );
                tb.cmp(&ta)
                    .then_with(|| b.overlap_cs.cmp(&a.overlap_cs))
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
        self.best_match_classified(start_cs, end_cs, query_group, KaraokeRole::None, 0)
    }

    /// Returns the single best overlapping match honoring class, style name, and karaoke role
    /// priority in O(log n) with **zero heap allocations**.
    #[inline]
    #[must_use]
    pub fn best_match_classified(
        &self,
        start_cs: u32,
        end_cs: u32,
        query_group: MatchGroup,
        query_role: KaraokeRole,
        query_style_hash: u32,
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

        let mut best: Option<(u8, MatchHit)> = None;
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
                let entry_style_hash = self.style_hashes.get(row).copied().unwrap_or(0);
                let tier = karaoke_priority_tier(
                    entry,
                    entry_style_hash,
                    query_group,
                    query_role,
                    query_style_hash,
                );
                let cand = MatchHit {
                    second_row: row,
                    overlap_cs,
                    start_cs: entry.start_cs,
                    end_cs: entry.end_cs,
                };
                let is_better = match best {
                    None => true,
                    Some((cur_tier, cur)) => {
                        tier > cur_tier
                            || (tier == cur_tier
                                && (cand.overlap_cs > cur.overlap_cs
                                    || (cand.overlap_cs == cur.overlap_cs
                                        && (cand.start_cs.abs_diff(start_cs)
                                            < cur.start_cs.abs_diff(start_cs)
                                            || (cand.start_cs.abs_diff(start_cs)
                                                == cur.start_cs.abs_diff(start_cs)
                                                && cand.second_row < cur.second_row)))))
                    }
                };
                if is_better {
                    best = Some((tier, cand));
                }
            }
        }
        best.map(|(_, hit)| hit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ass_core::{AssEvent, AssTime};

    #[test]
    fn incremental_timing_repairs_and_best_match_equal_full_rebuild() {
        let mut script = ScriptFile::new_default();
        let mut classes = Vec::new();
        let styles = ["Default", "OP-Romaji", "OP-TL", "ED-Romaji"];
        let mut seed: u64 = 0x5EED_1234_ABCD;
        let next_u32 = |s: &mut u64| -> u32 {
            *s = s.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            (*s >> 32) as u32
        };

        {
            let sec = script.ensure_events_section_mut();
            for i in 0..80usize {
                let start = (next_u32(&mut seed) % 2000) * 10;
                let dur = 50 + (next_u32(&mut seed) % 600);
                let mut ev = AssEvent::dialogue(
                    AssTime::from_cs(start),
                    AssTime::from_cs(start + dur),
                    format!("Line {i}"),
                );
                let style = styles[i % styles.len()];
                ev.set_style(style);
                let cls = match i % 4 {
                    0 => LineClass::Dialogue,
                    2 => LineClass::KaraokeTranslation,
                    _ => LineClass::Karaoke,
                };
                classes.push(cls);
                sec.push_event(ev);
            }
        }

        let mut inc = IntervalIndex::new();
        inc.rebuild_from_script_classified(&script, &classes);

        // Perform 60 mixed start-time and end-time incremental edits.
        for _ in 0..60 {
            let row = (next_u32(&mut seed) as usize) % 80;
            let new_start = (next_u32(&mut seed) % 2000) * 10;
            let new_dur = 20 + (next_u32(&mut seed) % 800);
            let new_end = new_start + new_dur;
            let ev = script
                .ensure_events_section_mut()
                .get_event_mut(row)
                .expect("ev");
            ev.set_start(AssTime::from_cs(new_start));
            ev.set_end(AssTime::from_cs(new_end));
            let sh = style_name_hash(ev.style());
            inc.update_row_classified(row, new_start, new_end, classes[row], sh);
        }

        let mut rebuilt = IntervalIndex::new();
        rebuilt.rebuild_from_script_classified(&script, &classes);
        assert_eq!(inc.sorted_starts, rebuilt.sorted_starts);
        assert_eq!(inc.prefix_max_end, rebuilt.prefix_max_end);

        let mut out_inc = Vec::new();
        let mut out_reb = Vec::new();
        for q in 0..40 {
            let qs = (next_u32(&mut seed) % 2000) * 10;
            let qe = qs + 50 + (next_u32(&mut seed) % 500);
            let (grp, role, sh) = if q % 2 == 0 {
                (
                    MatchGroup::Karaoke,
                    KaraokeRole::Karaoke,
                    style_name_hash("OP-Romaji"),
                )
            } else {
                (MatchGroup::Dialogue, KaraokeRole::None, 0)
            };
            inc.query_overlaps_classified_into(qs, qe, grp, role, sh, &mut out_inc);
            rebuilt.query_overlaps_classified_into(qs, qe, grp, role, sh, &mut out_reb);
            assert_eq!(out_inc, out_reb);
            let best = inc.best_match_classified(qs, qe, grp, role, sh);
            assert_eq!(best, out_inc.first().copied());
        }
    }
}
