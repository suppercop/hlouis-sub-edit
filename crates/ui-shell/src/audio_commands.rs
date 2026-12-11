//! Shared audio toolbar mutations. The editor host owns commit/undo and notifications.
use crate::AppShell;
use ui_audio::{AudioPanelAction, KaraokeTimingController};

impl AppShell {
    /// Updates both timing mirrors once. Returns whether there was a timing change.
    pub fn apply_audio_lead(&mut self, action: AudioPanelAction) -> bool {
        let cur = self.audio.active_selection;
        let timing = &mut self.dialogue_timing;
        match action {
            AudioPanelAction::AddLeadIn => {
                timing.set_uncommitted_selection(cur.start_ms, cur.end_ms);
                timing.config.lead_in_ms = self.settings.audio.lead_in_ms;
                timing.add_lead_in();
                self.audio.start_snapped_keyframe_ms = None;
            }
            AudioPanelAction::AddLeadOut => {
                timing.set_uncommitted_selection(cur.start_ms, cur.end_ms);
                timing.config.lead_out_ms = self.settings.audio.lead_out_ms;
                timing.add_lead_out();
                self.audio.end_snapped_keyframe_ms = None;
            }
            _ => return false,
        }
        self.audio.active_selection = timing.selection_ms();
        self.audio.active_selection != cur
    }

    /// Returns false if the user must first accept or cancel a karaoke draft.
    pub fn toggle_karaoke_mode(&mut self) -> bool {
        if self.audio.karaoke_mode
            && self
                .karaoke
                .as_ref()
                .is_some_and(KaraokeTimingController::is_dirty)
        {
            return false;
        }
        self.audio.karaoke_mode = !self.audio.karaoke_mode;
        self.settings
            .set_unknown_bool("audio_karaoke_mode", self.audio.karaoke_mode);
        self.karaoke_sync_key = None;
        self.karaoke = if self.audio.karaoke_mode {
            self.doc.active_line().and_then(|idx| {
                let ev = self.doc.script().events_section()?.get_event(idx)?;
                let text = self
                    .doc
                    .effective_event_text(idx)
                    .unwrap_or_else(|| ev.text());
                Some(KaraokeTimingController::from_event_with_text(idx, ev, text))
            })
        } else {
            None
        };
        true
    }

    pub(super) fn handle_standalone_audio_toolbar(&mut self, cmd: &str) {
        match cmd {
            "audio/lead_in/add" => {
                self.apply_audio_lead(AudioPanelAction::AddLeadIn);
            }
            "audio/lead_out/add" => {
                self.apply_audio_lead(AudioPanelAction::AddLeadOut);
            }
            "audio/karaoke/toggle" => {
                let switched = self.toggle_karaoke_mode();
                if !switched {
                    self.catalog
                        .get("status-audio-karaoke-dirty")
                        .unwrap_or("Accept or discard karaoke changes before leaving karaoke mode.")
                        .clone_into(&mut self.status_message);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ass_core::ScriptFile;

    #[test]
    fn w19_g4_t03_standalone_toolbar_updates_both_timing_mirrors() {
        let mut shell = AppShell::new(ScriptFile::new_default());
        shell.dialogue_timing.set_audio_duration_ms(30_000);
        shell.audio.active_selection.start_ms = 1_000;
        shell.audio.active_selection.end_ms = 3_000;
        shell.settings.audio.lead_in_ms = 100;
        shell.settings.audio.lead_out_ms = 200;
        shell.handle_standalone_audio_toolbar("audio/lead_in/add");
        shell.handle_standalone_audio_toolbar("audio/lead_out/add");
        assert_eq!(shell.audio.active_selection.start_ms, 900);
        assert_eq!(shell.audio.active_selection.end_ms, 3_200);
        assert_eq!(
            shell.audio.active_selection,
            shell.dialogue_timing.selection_ms()
        );
        shell.handle_standalone_audio_toolbar("audio/karaoke/toggle");
        assert!(shell.audio.karaoke_mode);
    }
}
