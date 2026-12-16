//! Shared, non-mutating draft capture for periodic autosave and crash recovery.

use ass_core::{EditCommand, ScriptFile};
use document::{CommitType, DocumentController};
use keyframes::Timecodes;
use ui_audio::KaraokeTimingController;
use ui_editbox::PendingRecoveryFields;

use crate::{EditorApp, second_sub_bridge};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DraftStamp {
    doc_id: u64,
    time: Option<(u64, u64)>,
    karaoke: Option<(u64, u64)>,
}

pub(crate) struct RecoveryDraft {
    pub(crate) stamp: DraftStamp,
    // Include only the controller belonging to this subtitle document.
    time: Option<TimingDraft>,
    karaoke: Option<KaraokeTimingController>,
}

struct TimingDraft {
    fields: PendingRecoveryFields,
    active: Option<usize>,
    selection: Vec<usize>,
    timecodes: Option<Timecodes>,
}

impl RecoveryDraft {
    pub(crate) fn apply(self, snap: ScriptFile) -> ScriptFile {
        let mut doc = DocumentController::new(snap);
        if let Some(time) = self.time {
            doc.set_selection(time.active, &time.selection);
            time.fields.commit(&mut doc, time.timecodes.as_ref());
        }
        if let Some(mut kara) = self.karaoke
            && let Some(original) = doc.effective_event_text(kara.line_index())
            && let Some(cmd) = kara.commit(original)
        {
            let kind = if matches!(cmd, EditCommand::ModifyEventText { .. }) {
                CommitType::TEXT
            } else {
                CommitType::TEXT.union(CommitType::TIMES)
            };
            let _ = doc.commit("recovery karaoke", cmd, kind);
        }
        doc.into_script()
    }
}

impl EditorApp {
    fn draft_timecodes(&self) -> Option<&Timecodes> {
        self.shell.loaded_timecodes.as_ref().or_else(|| {
            self.shell
                .playback
                .as_ref()
                .map(playback::PlaybackController::timecodes)
        })
    }

    fn recovery_stamp_for(&self, doc: &DocumentController, is_second: bool) -> Option<DraftStamp> {
        let time = if is_second == second_sub_bridge::edit_target_is_second(self) {
            self.shell
                .editbox
                .pending_recovery_field_key(self.draft_timecodes())
                .map(|key| (key, doc.selection_revision()))
        } else {
            None
        };
        let karaoke = if is_second {
            None
        } else {
            self.shell
                .karaoke
                .as_ref()
                .and_then(KaraokeTimingController::draft_revision)
        };
        (time.is_some() || karaoke.is_some()).then_some(DraftStamp {
            doc_id: doc.instance_id(),
            time,
            karaoke,
        })
    }

    fn recovery_document(&self, is_second: bool) -> Option<&DocumentController> {
        if is_second {
            self.second_sub
                .as_ref()
                .filter(|sec| sec.mode == second_sub::SecondSubMode::Editable)
                .map(|sec| &sec.doc)
        } else {
            Some(&self.shell.doc)
        }
    }

    pub(crate) fn recovery_draft_changed(&self, is_second: bool) -> bool {
        let Some(doc) = self.recovery_document(is_second) else {
            return false;
        };
        let protected = self.protected_autosave_draft[usize::from(is_second)].filter(|stamp| {
            stamp.doc_id == doc.instance_id()
                && self.autosave_worker_dir.as_ref() == Some(&self.autosave_cfg.autosave_dir)
        });
        // Losing a saved draft (e.g. discard) also needs a fresh copy without that draft.
        self.recovery_stamp_for(doc, is_second) != protected
    }

    pub(crate) fn capture_recovery_draft(&self, is_second: bool) -> Option<RecoveryDraft> {
        let doc = self.recovery_document(is_second)?;
        let stamp = self.recovery_stamp_for(doc, is_second)?;
        let time = stamp
            .time
            .and_then(|_| self.shell.editbox.capture_pending_recovery_fields())
            .map(|fields| TimingDraft {
                fields,
                active: doc.active_line(),
                selection: doc.selection().to_vec(),
                timecodes: self.draft_timecodes().cloned(),
            });
        let karaoke = if stamp.karaoke.is_some() {
            self.shell.karaoke.clone()
        } else {
            None
        };
        Some(RecoveryDraft {
            stamp,
            time,
            karaoke,
        })
    }
}

#[cfg(test)]
#[path = "w23_media01_second_scope_tests.rs"]
mod media01_second_scope_tests;
