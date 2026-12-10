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
        if let Some(info) = self.doc.script().script_info()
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
        let _ = self.doc.flush_amend();
        let target = self.active_tone_style().normalize_target();
        let selected: Vec<usize> = if selection_only {
            self.doc.selection().to_vec()
        } else {
            Vec::new()
        };
        let mut cmds = Vec::new();
        for (index, ev) in self.doc.script().events().enumerate() {
            if selection_only && !selected.contains(&index) {
                continue;
            }
            if let Some(after) = normalize_tone_marks(ev.text(), target) {
                cmds.push(EditCommand::ModifyEventText {
                    index,
                    before: ev.text().to_owned(),
                    after,
                });
            }
        }
        let count = cmds.len();
        if count > 0 {
            // Always a Batch so the step never coalesces with later typing.
            let cmd = EditCommand::Batch(cmds);
            let desc = if selection_only {
                "normalize tone marks (selection)"
            } else {
                "normalize tone marks"
            };
            if self.doc.commit(desc, cmd, CommitType::TEXT).is_ok() {
                self.sync_grid_after_structural_edit();
            }
        }
        self.status_message.clear();
        if count == 0 {
            self.status_message.push_str(
                self.catalog
                    .get("status-tone-marks-none")
                    .unwrap_or("Tone marks: nothing to change"),
            );
        } else {
            let cnt_str = count.to_string();
            let style = target.as_code();
            if !self.catalog.format_into(
                "status-tone-marks-normalized",
                &[("count", &cnt_str), ("style", style)],
                &mut self.status_message,
            ) {
                self.status_message = format!("Normalized tone marks in {count} line(s) ({style})");
            }
        }
        count
    }
}
