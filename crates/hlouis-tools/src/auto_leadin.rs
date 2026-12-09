//! Pure-Rust Aegisub `karaoke-auto-leadin.lua` replacement with strict consecutive-start gating.

use ass_core::{AssTime, EditCommand, EventEntry, EventTimeChange, ScriptFile};

use crate::tag_util::sorted_unique_valid_rows;

/// Execution telemetry returned by [`apply_auto_leadin`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AutoLeadinReport {
    pub modified_lines: usize,
    pub total_leadin_cs: u64,
}

fn verify_ordered_starts(
    events_sec: &ass_core::EventsSection,
    rows: impl Iterator<Item = usize>,
) -> bool {
    let mut count = 0usize;
    let mut prev_start: Option<u32> = None;
    for row_idx in rows {
        let Some(ev) = events_sec.get_event(row_idx) else {
            return false;
        };
        let start_cs = ev.start().as_cs();
        if let Some(prev) = prev_start
            && start_cs <= prev
        {
            return false;
        }
        prev_start = Some(start_cs);
        count += 1;
    }
    count >= 2
}

/// Returns `true` iff at least two valid subtitle events are selected and every consecutive line
/// in script order starts strictly later than its predecessor (`curr.start > prev.start`).
#[must_use]
pub fn can_run_auto_leadin(script: &ScriptFile, selected_rows: &[usize]) -> bool {
    if selected_rows.len() < 2 {
        return false;
    }
    let Some(sec) = script.events_section() else {
        return false;
    };
    let entries = sec.entries();
    let event_count = sec.event_count();
    if entries.is_empty() || event_count < 2 {
        return false;
    }

    // Zero-allocation fast check when caller already passes strictly sorted row indices.
    if selected_rows.windows(2).all(|w| w[0] < w[1]) {
        if selected_rows.iter().any(|&i| i >= event_count) {
            return false;
        }
        // Verify entries map 1:1 to `EventEntry::Event` via `get_event`.
        if entries.len() == event_count {
            return verify_ordered_starts_entries(entries, selected_rows.iter().copied());
        }
        return verify_ordered_starts(sec, selected_rows.iter().copied());
    }

    let rows = sorted_unique_valid_rows(script, selected_rows);
    if rows.len() < 2 {
        return false;
    }
    verify_ordered_starts(sec, rows.into_iter())
}

fn verify_ordered_starts_entries(
    entries: &[EventEntry],
    rows: impl Iterator<Item = usize>,
) -> bool {
    let mut count = 0usize;
    let mut prev_start: Option<u32> = None;
    for row_idx in rows {
        let Some(EventEntry::Event(ev)) = entries.get(row_idx) else {
            return false;
        };
        let start_cs = ev.start().as_cs();
        if let Some(prev) = prev_start
            && start_cs <= prev
        {
            return false;
        }
        prev_start = Some(start_cs);
        count += 1;
    }
    count >= 2
}

/// Prepends `{\k<gap_cs>}` and extends `curr.start = prev.end` for consecutive selected lines
/// where `curr.start > prev.end`, returning ONE atomic [`EditCommand`].
pub fn apply_auto_leadin(
    script: &ScriptFile,
    selected_rows: &[usize],
) -> Result<Option<(EditCommand, AutoLeadinReport)>, String> {
    if !can_run_auto_leadin(script, selected_rows) {
        return Err(
            "Select at least 2 lines where every subsequent line starts strictly after the previous line."
                .to_owned(),
        );
    }
    let Some(sec) = script.events_section() else {
        return Ok(None);
    };
    let rows = sorted_unique_valid_rows(script, selected_rows);
    let mut cmds = Vec::new();
    let mut modified_lines = 0usize;
    let mut total_leadin_cs = 0u64;

    for pair in rows.windows(2) {
        let prev_idx = pair[0];
        let curr_idx = pair[1];
        let (Some(prev), Some(curr)) = (sec.get_event(prev_idx), sec.get_event(curr_idx)) else {
            continue;
        };
        let a_end_cs = prev.end().as_cs();
        let b_start_cs = curr.start().as_cs();
        if b_start_cs > a_end_cs {
            let interdur_cs = b_start_cs.saturating_sub(a_end_cs);
            let before = curr.text().to_owned();
            let plen = ass_core::extradata::event_extradata_prefix_len(&before);
            let after = format!("{}{{\\k{interdur_cs}}}{}", &before[..plen], &before[plen..]);
            cmds.push(EditCommand::ModifyEventTime(EventTimeChange {
                index: curr_idx,
                before_start: curr.start(),
                before_end: curr.end(),
                after_start: AssTime::from_cs(a_end_cs),
                after_end: curr.end(),
            }));
            cmds.push(EditCommand::ModifyEventText {
                index: curr_idx,
                before,
                after,
            });
            modified_lines += 1;
            total_leadin_cs = total_leadin_cs.saturating_add(u64::from(interdur_cs));
        }
    }

    if cmds.is_empty() {
        Ok(None)
    } else {
        Ok(Some((
            EditCommand::Batch(cmds),
            AutoLeadinReport {
                modified_lines,
                total_leadin_cs,
            },
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ass_core::AssEvent;

    fn script_with_times(times: &[(u32, u32, &str)]) -> ScriptFile {
        let mut s = ScriptFile::new_default();
        let sec = s.ensure_events_section_mut();
        for &(st, en, txt) in times {
            sec.push_event(AssEvent::dialogue(
                AssTime::from_cs(st),
                AssTime::from_cs(en),
                txt.to_owned(),
            ));
        }
        s
    }

    #[test]
    fn gating_requires_two_lines_with_strictly_increasing_starts() {
        let s = script_with_times(&[
            (0, 100, "a"),
            (100, 200, "b"),
            (100, 250, "c"),
            (300, 400, "d"),
        ]);
        assert!(!can_run_auto_leadin(&s, &[]));
        assert!(!can_run_auto_leadin(&s, &[0]));
        assert!(can_run_auto_leadin(&s, &[0, 1]));
        assert!(!can_run_auto_leadin(&s, &[1, 2])); // equal start 100 == 100
        assert!(!can_run_auto_leadin(&s, &[0, 1, 2]));
        assert!(can_run_auto_leadin(&s, &[3, 0])); // unsorted selection still checked in script order
    }

    #[test]
    fn leadin_prepends_k_and_extends_start_atomically() {
        let mut s = script_with_times(&[
            (0, 100, "Line A"),
            (185, 300, "Line B"),
            (300, 450, "Line C"),
        ]);
        let (cmd, rep) = apply_auto_leadin(&s, &[0, 1, 2])
            .expect("ok")
            .expect("some edit");
        assert_eq!(rep.modified_lines, 1);
        assert_eq!(rep.total_leadin_cs, 85);

        cmd.apply(&mut s).expect("apply");
        let ev1 = s.events_section().expect("sec").get_event(1).expect("ev1");
        assert_eq!(ev1.start().as_cs(), 100);
        assert_eq!(ev1.end().as_cs(), 300);
        assert_eq!(ev1.text(), r"{\k85}Line B");

        cmd.revert(&mut s).expect("undo");
        let ev1_undo = s.events_section().expect("sec").get_event(1).expect("ev1");
        assert_eq!(ev1_undo.start().as_cs(), 185);
        assert_eq!(ev1_undo.text(), "Line B");
    }

    #[test]
    fn auto_leadin_preserves_leading_extradata_prefix() {
        let mut s = script_with_times(&[(0, 100, "Prev"), (150, 300, "{=1}Plain")]);
        let (cmd, rep) = apply_auto_leadin(&s, &[0, 1]).expect("ok").expect("edit");
        assert_eq!(rep.modified_lines, 1);
        cmd.apply(&mut s).expect("apply");
        assert_eq!(
            s.events_section().unwrap().get_event(1).unwrap().text(),
            r"{=1}{\k50}Plain"
        );
    }
}
