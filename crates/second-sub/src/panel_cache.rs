//! Zero-allocation cached panel snapshot for the second-subtitle panel above the edit box.

use crate::{EditTarget, MatchHit, SecondSubController, SecondSubMode};
use ass_core::ScriptFile;
use edit_ops::{CpsOptions, count_text_metrics};
use std::fmt::Write as _;

/// Pre-formatted single matched line displayed in the second-subtitle panel.
#[derive(Debug, Clone, Default)]
pub struct CachedMatchRow {
    pub second_row: usize,
    pub overlap_cs: u32,
    pub time_range: String,
    pub cps: u32,
    pub cps_label: String,
    pub text: String,
}

/// Key identifying the exact state a [`SecondSubPanelCache`] snapshot was built for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PanelCacheKey {
    main_row: Option<usize>,
    main_non_text_rev: u64,
    second_commit_id: u64,
    second_non_text_rev: u64,
    second_amend_rev: u64,
    second_ctrl_rev: u64,
    index_rev: u64,
    mode: SecondSubMode,
    edit_target: EditTarget,
}

/// Reusable, zero-allocation steady-state cache for the edit-box second-subtitle panel.
#[derive(Debug, Default, Clone)]
pub struct SecondSubPanelCache {
    key: Option<PanelCacheKey>,
    rows: Vec<CachedMatchRow>,
    active_len: usize,
    hits_scratch: Vec<MatchHit>,
    generation: u64,
}

impl SecondSubPanelCache {
    /// Creates an empty panel cache with pre-reserved scratch capacity.
    #[must_use]
    pub fn new() -> Self {
        Self {
            key: None,
            rows: Vec::with_capacity(4),
            active_len: 0,
            hits_scratch: Vec::with_capacity(8),
            generation: 0,
        }
    }

    /// Monotonic counter incremented whenever the cached snapshot is cleared or refreshed.
    #[inline]
    #[must_use]
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    /// Invalidates the cache (e.g. when closing or replacing the second subtitle).
    pub fn clear(&mut self) {
        self.key = None;
        self.active_len = 0;
        self.generation = self.generation.wrapping_add(1);
    }

    /// Refreshes the cached match rows if any input key changed.
    ///
    /// On steady-state frames (same active line, `main_non_text_rev`, second commit IDs, mode,
    /// target), this is an O(1) comparison with **0 heap allocations**.
    pub fn refresh(
        &mut self,
        main_script: &ScriptFile,
        main_row: Option<usize>,
        main_non_text_rev: u64,
        second: &SecondSubController,
    ) {
        // Monotonic non-zero tag while an un-flushed amend is active (incorporating commit_id,
        // line index, and zero-alloc 64-bit FNV-1a content hash) vs 0 when settled so every
        // keystroke — including same-length replacements — invalidates cleanly (`[C3]`).
        let second_amend_rev = match second.doc.amended_text_line() {
            Some((line_idx, txt)) => {
                let mut text_hash: u64 = 0xcbf2_9ce4_8422_2325;
                for &b in txt.as_bytes() {
                    text_hash ^= u64::from(b);
                    text_hash = text_hash.wrapping_mul(0x0100_0000_01b3);
                }
                (second.doc.commit_id().wrapping_add(1).rotate_left(17)
                    ^ ((line_idx as u64).wrapping_add(1).rotate_left(37))
                    ^ text_hash)
                    | 1
            }
            None => 0,
        };
        let key = PanelCacheKey {
            main_row,
            main_non_text_rev,
            second_commit_id: second.doc.commit_id(),
            second_non_text_rev: second.doc.non_text_revision(),
            second_amend_rev,
            second_ctrl_rev: second.amend_revision(),
            index_rev: second.index.revision(),
            mode: second.mode,
            edit_target: second.edit_target,
        };
        if self.key == Some(key) {
            return;
        }
        self.key = Some(key);
        self.active_len = 0;
        self.generation = self.generation.wrapping_add(1);

        let Some(row_idx) = main_row else {
            return;
        };
        let Some(main_ev) = main_script
            .events_section()
            .and_then(|s| s.get_event(row_idx))
        else {
            return;
        };

        second.match_for_main_event_into(row_idx, main_ev, &mut self.hits_scratch);
        let second_sec = second.doc.script().events_section();
        let cps_opts = CpsOptions::default();

        for hit in &self.hits_scratch {
            let Some(sec_ev) = second_sec.and_then(|s| s.get_event(hit.second_row)) else {
                continue;
            };
            let out_idx = self.active_len;
            if out_idx >= self.rows.len() {
                self.rows.push(CachedMatchRow::default());
            }
            let entry = &mut self.rows[out_idx];
            entry.second_row = hit.second_row;
            entry.overlap_cs = hit.overlap_cs;

            entry.time_range.clear();
            format_ass_time_cs(hit.start_cs, &mut entry.time_range);
            entry.time_range.push_str(" -> ");
            format_ass_time_cs(hit.end_cs, &mut entry.time_range);

            let eff_text = second
                .doc
                .effective_event_text(hit.second_row)
                .unwrap_or_else(|| sec_ev.text());
            let (char_count, _max_line_len, _line_count) = count_text_metrics(eff_text, cps_opts);
            let raw_dur_cs = i64::from(sec_ev.end().as_cs()) - i64::from(sec_ev.start().as_cs());
            #[allow(clippy::cast_precision_loss)]
            let cps = if char_count == 0 || raw_dur_cs <= 0 {
                0.0
            } else {
                let dur_cs = raw_dur_cs.max(cps_opts.min_duration_cs.max(1));
                (char_count as f64) * 100.0 / (dur_cs as f64)
            };
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let cps_rounded = cps.round().max(0.0) as u32;
            entry.cps = cps_rounded;
            entry.cps_label.clear();
            let _ = write!(entry.cps_label, "{cps_rounded} CPS");

            entry.text.clear();
            entry.text.push_str(eff_text);
            self.active_len = out_idx + 1;
        }
    }

    /// Returns the currently matched formatted rows (empty means no match -> display `"—"`).
    #[inline]
    #[must_use]
    pub fn rows(&self) -> &[CachedMatchRow] {
        &self.rows[..self.active_len]
    }
}

/// Formats centiseconds as `H:MM:SS.cc` into `out` without allocating when capacity suffices.
#[inline]
pub fn format_ass_time_cs(cs: u32, out: &mut String) {
    let c = cs % 100;
    let total_s = cs / 100;
    let s = total_s % 60;
    let total_m = total_s / 60;
    let m = total_m % 60;
    let h = total_m / 60;
    let _ = write!(out, "{h}:{m:02}:{s:02}.{c:02}");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SecondSubFormat;
    use ass_core::{AssEvent, AssTime, EditCommand};
    use document::CommitType;

    fn make_script(lines: &[(u32, u32, &str)]) -> ScriptFile {
        let mut s = ScriptFile::new_default();
        let sec = s.ensure_events_section_mut();
        for &(st, en, txt) in lines {
            sec.push_event(AssEvent::dialogue(
                AssTime::from_cs(st),
                AssTime::from_cs(en),
                txt.to_owned(),
            ));
        }
        s
    }

    #[test]
    fn refresh_skips_missing_second_event_without_panic_or_stale_rows() {
        let main = make_script(&[(100, 300, "Main")]);
        // Two overlapping second events: row 1 has greater overlap than row 0, so hits = [row 1, row 0].
        let second = make_script(&[(100, 200, "Keep"), (100, 300, "WillDelete")]);
        let mut ctrl = SecondSubController::from_script(second, None, SecondSubFormat::Ass);
        ctrl.set_mode(crate::SecondSubMode::Editable);

        // Pre-populate cache with a stale row 0 ("Stale") then remove event 1 from doc without
        // rebuilding ctrl.index so hits_scratch contains a missing row 1 followed by valid row 0.
        let mut cache = SecondSubPanelCache::new();
        cache.refresh(&main, Some(0), 0, &ctrl);
        assert_eq!(cache.rows().len(), 2);
        assert_eq!(cache.rows()[0].text, "WillDelete");

        // Delete row 1 directly on doc so index still references second_row = 1 (out of range).
        let removed_ev = ctrl
            .doc
            .script()
            .events_section()
            .and_then(|s| s.get_event(1))
            .expect("ev 1")
            .clone();
        ctrl.doc
            .commit(
                "delete row 1",
                EditCommand::DeleteEvents(vec![(1, removed_ev)]),
                CommitType::ORDER,
            )
            .expect("commit");

        // Fresh empty cache: previously panicked out-of-bounds on self.rows[1].
        let mut fresh_cache = SecondSubPanelCache::new();
        fresh_cache.refresh(&main, Some(0), 0, &ctrl);
        assert_eq!(fresh_cache.rows().len(), 1);
        assert_eq!(fresh_cache.rows()[0].second_row, 0);
        assert_eq!(fresh_cache.rows()[0].text, "Keep");

        // Reused cache: previously left stale "WillDelete" in slot 0 and exposed 2 rows.
        cache.refresh(&main, Some(0), 0, &ctrl);
        assert_eq!(cache.rows().len(), 1);
        assert_eq!(cache.rows()[0].second_row, 0);
        assert_eq!(cache.rows()[0].text, "Keep");
    }

    #[test]
    fn panel_cache_reflects_amend_text_and_flush_amend_without_stale_snapshot() {
        let main = make_script(&[(100, 300, "Main")]);
        let second = make_script(&[(100, 300, "Initial")]);
        let mut ctrl = SecondSubController::from_script(second, None, SecondSubFormat::Ass);
        ctrl.set_mode(crate::SecondSubMode::Editable);

        let mut cache = SecondSubPanelCache::new();
        cache.refresh(&main, Some(0), 0, &ctrl);
        assert_eq!(cache.rows().len(), 1);
        assert_eq!(cache.rows()[0].text, "Initial");

        // Un-flushed `amend_text` must be visible immediately via `effective_event_text`.
        ctrl.doc
            .amend_text(0, "typing", "Updated")
            .expect("amend_text");
        ctrl.sync_index();
        cache.refresh(&main, Some(0), 0, &ctrl);
        assert_eq!(cache.rows()[0].text, "Updated");

        // `flush_amend` keeps `commit_id` unchanged; cache must refresh cleanly and keep "Updated".
        ctrl.doc.flush_amend().expect("flush_amend");
        ctrl.sync_index();
        cache.refresh(&main, Some(0), 0, &ctrl);
        assert_eq!(cache.rows()[0].text, "Updated");

        // Even when `refresh` ran BEFORE `amend_text` without `sync_index`, both amend and
        // flush (including revert to original where `non_text_revision` stays constant) stay fresh.
        ctrl.doc
            .amend_text(0, "typing", "TempEdit")
            .expect("amend temp");
        cache.refresh(&main, Some(0), 0, &ctrl);
        assert_eq!(cache.rows()[0].text, "TempEdit");

        ctrl.doc
            .amend_text(0, "typing", "Updated")
            .expect("amend back");
        ctrl.doc.flush_amend().expect("flush noop revert");
        let gen_before = cache.generation();
        cache.refresh(&main, Some(0), 0, &ctrl);
        assert_ne!(cache.generation(), gen_before);
        assert_eq!(cache.rows()[0].text, "Updated");
    }

    #[test]
    fn panel_cache_stays_stable_when_main_non_text_rev_is_unchanged() {
        let mut main_doc =
            document::DocumentController::new(make_script(&[(100, 300, "Main initial")]));
        let second = make_script(&[(100, 300, "Second line")]);
        let ctrl = SecondSubController::from_script(second, None, SecondSubFormat::Ass);

        let mut cache = SecondSubPanelCache::new();
        cache.refresh(
            main_doc.script(),
            Some(0),
            main_doc.non_text_revision(),
            &ctrl,
        );
        let gen0 = cache.generation();

        // Main dialogue text typing bumps commit_id, NOT non_text_revision.
        main_doc
            .amend_text(0, "typing", "Main edited text")
            .expect("amend_text");
        cache.refresh(
            main_doc.script(),
            Some(0),
            main_doc.non_text_revision(),
            &ctrl,
        );
        assert_eq!(
            cache.generation(),
            gen0,
            "panel cache must not rebuild when main_non_text_rev is unchanged"
        );
    }

    #[test]
    fn w24_c3_panel_cache_updates_on_every_consecutive_amend_keystroke() {
        let main = make_script(&[(100, 300, "Main")]);
        let second = make_script(&[(100, 300, "Start")]);
        let mut ctrl = SecondSubController::from_script(second, None, SecondSubFormat::Ass);
        ctrl.set_mode(crate::SecondSubMode::Editable);
        ctrl.set_edit_target(EditTarget::Second);

        let mut cache = SecondSubPanelCache::new();
        cache.refresh(&main, Some(0), 0, &ctrl);
        assert_eq!(cache.rows()[0].text, "Start");

        for (step, next) in ["A", "AB", "ABC", "ABCD", "ABC", "Start", "Xtart", "XtarZ"]
            .iter()
            .enumerate()
        {
            ctrl.doc.amend_text(0, "typing", next).expect("amend_text");
            let gen_before = cache.generation();
            cache.refresh(&main, Some(0), 0, &ctrl);
            assert_ne!(
                cache.generation(),
                gen_before,
                "step {step} ({next:?}): panel cache must refresh on every keystroke"
            );
            assert_eq!(cache.rows()[0].text, *next);
        }

        // Steady-state re-refresh with zero edits must NOT rebuild.
        let gen_steady = cache.generation();
        cache.refresh(&main, Some(0), 0, &ctrl);
        assert_eq!(cache.generation(), gen_steady);
    }
}
