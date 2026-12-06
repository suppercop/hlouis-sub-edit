//! Pure-Rust `[UPGRADE]` replacement for Aegisub `select-overlaps.moon` fixing the
//! missed-overlap bug via `max_end_cs` monotonic sweep.

use ass_core::{EventEntry, EventKind, ScriptFile};

/// Finds all overlapping active non-comment dialogue lines.
///
/// - When `selected_rows.len() <= 1`, scans all non-comment `Dialogue` lines in `script`.
/// - When `selected_rows.len() > 1`, scans only the specified `selected_rows`.
///
/// Returns sorted script row indices of every overlapping line.
#[must_use]
pub fn find_overlapping_lines(script: &ScriptFile, selected_rows: &[usize]) -> Vec<usize> {
    let Some(sec) = script.events_section() else {
        return Vec::new();
    };
    let mut items: Vec<(u32, u32, usize)> = Vec::new();
    if selected_rows.len() <= 1 {
        let entries = sec.entries();
        let all_events = entries.len() == sec.event_count();
        if all_events {
            for (idx, entry) in entries.iter().enumerate() {
                if let EventEntry::Event(ev) = entry
                    && ev.kind() == EventKind::Dialogue
                {
                    items.push((ev.start().as_cs(), ev.end().as_cs(), idx));
                }
            }
        } else {
            for idx in 0..sec.event_count() {
                if let Some(ev) = sec.get_event(idx)
                    && ev.kind() == EventKind::Dialogue
                {
                    items.push((ev.start().as_cs(), ev.end().as_cs(), idx));
                }
            }
        }
    } else {
        let mut unique_rows: Vec<usize> = selected_rows.to_vec();
        unique_rows.sort_unstable();
        unique_rows.dedup();
        for idx in unique_rows {
            if let Some(ev) = sec.get_event(idx)
                && ev.kind() == EventKind::Dialogue
            {
                items.push((ev.start().as_cs(), ev.end().as_cs(), idx));
            }
        }
    }

    if items.len() < 2 {
        return Vec::new();
    }

    items.sort_unstable_by_key(|&(start_cs, _end_cs, row_idx)| (start_cs, row_idx));

    let mut flagged = vec![false; items.len()];
    let mut max_end_cs = items[0].1;
    let mut max_end_item_idx = 0usize;

    for i in 1..items.len() {
        let (start_cs, end_cs, _) = items[i];
        if start_cs < max_end_cs {
            flagged[i] = true;
            flagged[max_end_item_idx] = true;
            if end_cs > max_end_cs {
                max_end_cs = end_cs;
                max_end_item_idx = i;
            }
        } else if end_cs > max_end_cs {
            max_end_cs = end_cs;
            max_end_item_idx = i;
        }
    }

    let mut result: Vec<usize> = items
        .iter()
        .enumerate()
        .filter_map(|(i, &(_, _, row_idx))| flagged[i].then_some(row_idx))
        .collect();
    result.sort_unstable();
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use ass_core::{AssEvent, AssTime};

    #[test]
    fn upgrades_aegisub_missed_nested_overlap_bug() {
        // Line 0 spans [0..500], Line 1 spans [100..200], Line 2 spans [300..400].
        // Original Aegisub compared Line 2 only to Line 1's end (200) and missed 0 vs 2!
        let mut s = ScriptFile::new_default();
        let sec = s.ensure_events_section_mut();
        sec.push_event(AssEvent::dialogue(
            AssTime::from_cs(0),
            AssTime::from_cs(500),
            "L0",
        ));
        sec.push_event(AssEvent::dialogue(
            AssTime::from_cs(100),
            AssTime::from_cs(200),
            "L1",
        ));
        sec.push_event(AssEvent::dialogue(
            AssTime::from_cs(300),
            AssTime::from_cs(400),
            "L2",
        ));
        sec.push_event(AssEvent::dialogue(
            AssTime::from_cs(500),
            AssTime::from_cs(600),
            "L3",
        ));
        let mut cmt = AssEvent::dialogue(AssTime::from_cs(100), AssTime::from_cs(200), "Comment");
        cmt.set_kind(EventKind::Comment);
        sec.push_event(cmt);

        assert_eq!(find_overlapping_lines(&s, &[]), vec![0, 1, 2]);
        assert_eq!(find_overlapping_lines(&s, &[1, 3]), Vec::<usize>::new());
    }
}
