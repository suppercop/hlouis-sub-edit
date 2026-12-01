//! Zero-allocation cached panel snapshot for the second-subtitle panel above the edit box.

use crate::{EditTarget, MatchHit, SecondSubController, SecondSubMode};
use ass_core::ScriptFile;
use edit_ops::{CpsOptions, event_metrics};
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
    main_commit_id: u64,
    second_commit_id: u64,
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
        }
    }

    /// Invalidates the cache (e.g. when closing the second subtitle).
    pub fn clear(&mut self) {
        self.key = None;
        self.active_len = 0;
    }

    /// Refreshes the cached match rows if any input key changed.
    ///
    /// On steady-state frames (same active line, commit IDs, mode, target), this is an O(1)
    /// comparison with **0 heap allocations**.
    pub fn refresh(
        &mut self,
        main_script: &ScriptFile,
        main_row: Option<usize>,
        main_commit_id: u64,
        second: &SecondSubController,
    ) {
        let key = PanelCacheKey {
            main_row,
            main_commit_id,
            second_commit_id: second.doc.commit_id(),
            index_rev: second.index.revision(),
            mode: second.mode,
            edit_target: second.edit_target,
        };
        if self.key == Some(key) {
            return;
        }
        self.key = Some(key);
        self.active_len = 0;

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

        for (slot, hit) in self.hits_scratch.iter().enumerate() {
            let Some(sec_ev) = second_sec.and_then(|s| s.get_event(hit.second_row)) else {
                continue;
            };
            if slot >= self.rows.len() {
                self.rows.push(CachedMatchRow::default());
            }
            let entry = &mut self.rows[slot];
            entry.second_row = hit.second_row;
            entry.overlap_cs = hit.overlap_cs;

            entry.time_range.clear();
            format_ass_time_cs(hit.start_cs, &mut entry.time_range);
            entry.time_range.push_str(" -> ");
            format_ass_time_cs(hit.end_cs, &mut entry.time_range);

            let metrics = event_metrics(sec_ev, cps_opts);
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let cps_rounded = metrics.cps.round().max(0.0) as u32;
            entry.cps = cps_rounded;
            entry.cps_label.clear();
            let _ = write!(entry.cps_label, "{cps_rounded} CPS");

            entry.text.clear();
            entry.text.push_str(sec_ev.text());
            self.active_len = slot + 1;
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
