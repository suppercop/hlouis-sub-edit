//! Grid line-filter (`All` / `Dialogue` / `Karaoke`) UI helpers, per-file persistence,
//! `[Script Info]` style-class override commits, and zero-allocation cached status-bar formatting.

use crate::AppShell;
use ass_core::EditCommand;
use ass_core::line_class_meta::{
    LINE_CLASS_INFO_KEY, format_style_class_overrides, read_style_class_overrides,
};
use document::CommitType;
use i18n_catalog::Locale;
use std::path::Path;
use ui_grid::{LineFilter, StyleClassOverride};

const MAX_REMEMBERED_FILTER_FILES: usize = 64;

/// Cached status-bar badge string for active line filtering (0 heap allocs per frame).
#[derive(Debug, Default)]
pub(crate) struct CachedFilterStatus {
    key: Option<(LineFilter, usize, usize, Locale)>,
    text: String,
}

/// Formats `n` with ASCII comma thousands separators (e.g. `4567` -> `"4,567"`).
pub(crate) fn format_thousands(n: usize) -> String {
    let raw = n.to_string();
    let bytes = raw.as_bytes();
    let len = bytes.len();
    if len <= 3 {
        return raw;
    }
    let mut out = String::with_capacity(len + (len - 1) / 3);
    let rem = len % 3;
    let mut idx = 0usize;
    if rem != 0 {
        out.push_str(&raw[..rem]);
        idx = rem;
    }
    while idx < len {
        if !out.is_empty() {
            out.push(',');
        }
        out.push_str(&raw[idx..idx + 3]);
        idx += 3;
    }
    out
}

impl AppShell {
    /// Switches the subtitle grid line filter (`All` / `Dialogue` / `Karaoke`), keeps the active
    /// line (or nearest visible row) in view, syncs selection to the document, and remembers the
    /// filter choice for the current file path.
    pub fn set_line_filter(&mut self, filter: LineFilter) {
        self.grid.set_line_filter(filter, self.doc.script());
        self.grid.scroll_to_active();
        let sel = self.grid.model.selected_indices();
        let act = self
            .grid
            .model
            .active_row()
            .or_else(|| sel.first().copied());
        self.doc.set_selection(act, &sel);

        if let Some(path) = self.doc.path() {
            let key = path.to_string_lossy().into_owned();
            if filter == LineFilter::All {
                self.settings
                    .ui_state
                    .recent_line_filter_for_sub
                    .remove(&key);
            } else {
                let map = &mut self.settings.ui_state.recent_line_filter_for_sub;
                if map.len() >= MAX_REMEMBERED_FILTER_FILES
                    && !map.contains_key(&key)
                    && let Some(first_key) = map.keys().next().cloned()
                {
                    map.remove(&first_key);
                }
                map.insert(key, filter.as_str().to_owned());
            }
        }
    }

    /// Cycles the line filter `All -> Dialogue -> Karaoke -> All`.
    pub fn cycle_line_filter(&mut self) {
        let next = self.grid.model.line_filter().next_cycle();
        self.set_line_filter(next);
    }

    /// Restores any remembered line filter for `path` from `settings`.
    pub fn restore_line_filter_for_path(&mut self, path: &Path) {
        let key = path.to_string_lossy();
        let mode = self
            .settings
            .ui_state
            .recent_line_filter_for_sub
            .get(key.as_ref())
            .and_then(|tok| LineFilter::from_token(tok))
            .unwrap_or(LineFilter::All);
        self.grid.set_line_filter(mode, self.doc.script());
        self.grid.scroll_to_active();
        let sel = self.grid.model.selected_indices();
        let act = self
            .grid
            .model
            .active_row()
            .or_else(|| sel.first().copied());
        self.doc.set_selection(act, &sel);
    }

    /// Sets a manual per-style line-class override (`Auto` / `Dialogue` / `Karaoke`) for the style
    /// of `row`, persisting it into `[Script Info]` via undoable `EditCommand::SetScriptInfo` so
    /// it survives save/load and stays untouched in Aegisub 3.5.1.
    pub fn set_style_class_override_for_row(&mut self, row: usize, mode: StyleClassOverride) {
        let Some(style_name) = self
            .doc
            .script()
            .events_section()
            .and_then(|sec| sec.get_event(row))
            .map(|ev| ev.style().to_owned())
        else {
            return;
        };

        let mut map = read_style_class_overrides(self.doc.script());
        let before_str = format_style_class_overrides(&map);
        let before = (!before_str.is_empty()).then_some(before_str);
        if mode == StyleClassOverride::Auto {
            map.remove(&style_name);
        } else {
            map.insert(style_name.clone(), mode);
        }
        let after_str = format_style_class_overrides(&map);
        let after = (!after_str.is_empty()).then_some(after_str);

        if before != after {
            let _ = self.doc.commit(
                "set style line class",
                EditCommand::SetScriptInfo {
                    key: LINE_CLASS_INFO_KEY.to_owned(),
                    before,
                    after,
                },
                CommitType::SCRIPT_INFO,
            );
        }

        self.grid.model.set_style_class_override(&style_name, mode);
        self.grid.scroll_to_active();
        let sel = self.grid.model.selected_indices();
        let act = self
            .grid
            .model
            .active_row()
            .or_else(|| sel.first().copied());
        self.doc.set_selection(act, &sel);
    }

    /// Returns the cached localized status-bar filter text (e.g.
    /// `"Filtering: Karaoke (312/4,567 lines)"`), or `None` when unfiltered (`LineFilter::All`).
    pub fn filter_status_text(&mut self) -> Option<&str> {
        let filter = self.grid.model.line_filter();
        if filter == LineFilter::All {
            return None;
        }
        let shown = self.grid.model.visible_row_count();
        let total = self.grid.model.row_count();
        let locale = self.catalog.locale();
        let key = (filter, shown, total, locale);
        if self.cached_filter_status.key != Some(key) {
            let shown_s = format_thousands(shown);
            let total_s = format_thousands(total);
            let msg_key = match filter {
                LineFilter::Dialogue => "status-filtering-dialogue",
                LineFilter::Karaoke => "status-filtering-karaoke",
                LineFilter::All => return None,
            };
            self.cached_filter_status.text.clear();
            let ok = self.catalog.format_into(
                msg_key,
                &[("shown", shown_s.as_str()), ("total", total_s.as_str())],
                &mut self.cached_filter_status.text,
            );
            if !ok {
                let kind = match filter {
                    LineFilter::Dialogue => "Dialogue",
                    LineFilter::Karaoke => "Karaoke",
                    LineFilter::All => "",
                };
                self.cached_filter_status.text =
                    format!("Filtering: {kind} ({shown_s}/{total_s} lines)");
            }
            self.cached_filter_status.key = Some(key);
        }
        Some(self.cached_filter_status.text.as_str())
    }
}
