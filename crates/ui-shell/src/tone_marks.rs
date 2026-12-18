//! Vietnamese tone-mark commands (`Edit > Normalize tone marks`) and the active-style lookup.

use crate::AppShell;
use ass_core::EditCommand;
use document::CommitType;
use spellcheck::{ToneStyle, normalize_tone_marks};

/// `[Script Info]` key overriding `settings.spellcheck.tone_style` for one script.
pub const SCRIPT_INFO_TONE_STYLE_KEY: &str = "Spellcheck Tone Style";

impl AppShell {
    /// Resolves the tone-mark style: the script's `Spellcheck Tone Style` key wins over
    /// `settings.spellcheck.tone_style`; unknown values fall back to traditional.
    #[must_use]
    pub fn active_tone_style(&self) -> ToneStyle {
        self.tone_style_for(self.doc.script())
    }

    fn tone_style_for(&self, script: &ass_core::ScriptFile) -> ToneStyle {
        if let Some(info) = script.script_info()
            && let Some(val) = info.get(SCRIPT_INFO_TONE_STYLE_KEY)
            && let Some(style) = ToneStyle::from_code(val)
        {
            return style;
        }
        ToneStyle::from_code(&self.settings.spellcheck.tone_style).unwrap_or_default()
    }

    /// Rewrites oa / oe / uy tone marks to the active style (`Both` normalizes to traditional)
    /// as ONE undo step, for the whole script or only the selected lines. Returns the number of
    /// changed lines.
    pub fn normalize_tone_marks_command(&mut self, selection_only: bool) -> usize {
        match self.normalize_tone_marks_on(selection_only, None) {
            Ok(count) => count,
            Err(err) => {
                self.record_dialog_error(err.to_string());
                0
            }
        }
    }

    /// Apply a single undoable batch to the host's current edit target.
    pub fn normalize_tone_marks_on(
        &mut self,
        selection_only: bool,
        mut second: Option<&mut second_sub::SecondSubController>,
    ) -> Result<usize, second_sub::SecondSubError> {
        if second.is_none() && self.is_filtered_empty() {
            self.notify_filter_no_visible_rows();
            return Ok(0);
        }
        let doc = second
            .as_deref_mut()
            .map_or(&mut self.doc, |sec| &mut sec.doc);
        doc.flush_amend()?;
        let doc = second.as_deref().map_or(&self.doc, |sec| &sec.doc);
        let target = self.tone_style_for(doc.script()).normalize_target();
        let mut cmds = Vec::new();
        let mut collect = |index, ev: &ass_core::AssEvent| {
            if let Some(after) = normalize_tone_marks(ev.text(), target) {
                cmds.push(EditCommand::ModifyEventText {
                    index,
                    before: ev.text().to_owned(),
                    after,
                });
            }
        };
        if selection_only {
            // Direct indexed lookup avoids an O(events * selection) membership scan.
            if let Some(events) = doc.script().events_section() {
                for &index in doc.selection() {
                    if let Some(ev) = events.get_event(index) {
                        collect(index, ev);
                    }
                }
            }
        } else {
            for (index, ev) in doc.script().events().enumerate() {
                collect(index, ev);
            }
        }
        let count = cmds.len();
        if count == 0 {
            self.set_status_localized(
                "status-tone-marks-none",
                &[],
                "Tone marks: nothing to change",
            );
        } else {
            // Always a Batch so the step never coalesces with later typing.
            let cmd = EditCommand::Batch(cmds);
            let desc = if selection_only {
                "normalize tone marks (selection)"
            } else {
                "normalize tone marks"
            };
            if let Some(sec) = second {
                sec.commit_edit(cmd, CommitType::TEXT, desc)?;
                self.editbox.invalidate_if_external_commit(&sec.doc);
                self.editbox.invalidate_cache();
            } else {
                self.doc.commit(desc, cmd, CommitType::TEXT)?;
                self.sync_grid_after_structural_edit();
            }
            let style_code = target.as_code();
            let style_key = match target {
                ToneStyle::Modern => "tone-style-modern",
                _ => "tone-style-traditional",
            };
            let style = self.catalog.get(style_key).unwrap_or(style_code).to_owned();
            self.set_status_localized(
                "status-tone-marks-normalized",
                &[("count", &count.to_string()), ("style", &style)],
                &format!("Normalized tone marks in {count} line(s) ({style})"),
            );
        }
        Ok(count)
    }
}
