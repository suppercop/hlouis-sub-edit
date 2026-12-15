//! Transactional attachment conflict prompts shared by the picker and Fonts Collector.

use super::{ActiveDialog, AppShell};
use i18n_catalog::Catalog;
use ui_dialogs_extra::{
    AttachmentConflictChoice, AttachmentKind, FontsLogLine, build_reviewed_attachment_command,
    conflicting_attachment_names,
};

pub(crate) struct PendingAttachmentBatch {
    doc_instance: u64,
    revision: u64,
    kind: AttachmentKind,
    files: Vec<(String, Vec<u8>)>,
    conflicts: Vec<String>,
    return_to: Option<ActiveDialog>,
}

#[derive(Clone, Copy)]
pub(crate) enum AttachmentAnswer {
    Apply(AttachmentConflictChoice),
    Cancel,
}

impl AppShell {
    /// Stages an attachment batch without changing the document until any collisions are resolved.
    /// Used by both the Attachments manager and the asynchronous Fonts Collector.
    pub fn submit_attachment_batch(&mut self, kind: AttachmentKind, files: Vec<(String, Vec<u8>)>) {
        if files.is_empty() {
            return;
        }
        if self.pending_attachment_batch.is_some() {
            let message = self
                .catalog
                .get("err-attach-conflict-busy")
                .unwrap_or("Finish the pending attachment batch before adding another.")
                .to_owned();
            self.record_dialog_error(message);
            self.mirror_attachment_outcome(true);
            return;
        }
        self.attachments_dialog.status_message = None;
        if self.status_template.as_ref().is_some_and(|status| {
            matches!(
                status.key.as_str(),
                "status-attach-conflict-cancelled" | "status-attach-batch-saved"
            ) && status.rendered == self.status_message
        }) {
            self.status_message.clear();
            self.status_template = None;
        }
        let conflicts = conflicting_attachment_names(self.doc.script(), kind, &files);
        if conflicts.is_empty() {
            self.commit_reviewed_attachment_batch(kind, &files, AttachmentConflictChoice::Replace);
            return;
        }
        self.pending_attachment_batch = Some(PendingAttachmentBatch {
            doc_instance: self.doc.instance_id(),
            revision: self.doc.revision(),
            kind,
            files,
            conflicts,
            return_to: None,
        });
        self.maybe_open_attachment_prompt();
    }

    pub(crate) fn maybe_open_attachment_prompt(&mut self) {
        if self.dialogs.open == Some(ActiveDialog::AttachmentConflicts)
            || self.external_modal_open
            || self.dialogs.open_help.is_some()
            || self.file_menu.modal.is_some()
            || !matches!(
                self.dialogs.open,
                None | Some(ActiveDialog::Attachments | ActiveDialog::FontsCheck)
            )
        {
            return;
        }
        if let Some(batch) = self.pending_attachment_batch.as_mut() {
            batch.return_to = self.dialogs.open;
            self.dialogs.open = Some(ActiveDialog::AttachmentConflicts);
        }
    }

    pub(crate) fn finish_attachment_prompt(&mut self, answer: AttachmentAnswer) {
        let Some(batch) = self.pending_attachment_batch.take() else {
            self.dialogs.open = None;
            return;
        };
        self.dialogs.open = batch.return_to;
        let AttachmentAnswer::Apply(choice) = answer else {
            self.set_status_localized(
                "status-attach-conflict-cancelled",
                &[],
                "Attachment batch cancelled.",
            );
            self.mirror_attachment_outcome(false);
            return;
        };
        if self.doc.instance_id() != batch.doc_instance || self.doc.revision() != batch.revision {
            let message = self.catalog.get("err-attach-conflict-stale").unwrap_or("The subtitle changed while the attachment prompt was open. Nothing was attached.").to_owned();
            self.record_dialog_error(message);
            self.mirror_attachment_outcome(true);
            return;
        }
        self.commit_reviewed_attachment_batch(batch.kind, &batch.files, choice);
    }

    fn commit_reviewed_attachment_batch(
        &mut self,
        kind: AttachmentKind,
        files: &[(String, Vec<u8>)],
        choice: AttachmentConflictChoice,
    ) {
        let Some(command) =
            build_reviewed_attachment_command(self.doc.script(), kind, files, choice)
        else {
            let message = self
                .catalog
                .get("err-attach-no-filenames")
                .unwrap_or("No attachment had a usable filename.")
                .to_owned();
            self.record_dialog_error(message);
            self.mirror_attachment_outcome(true);
            return;
        };
        if let Err(error) =
            self.doc
                .commit("attach files", command, document::CommitType::ATTACHMENTS)
        {
            let error = error.to_string();
            let message = self.format_catalog("err-attach-failed", &[("error", &error)], || {
                format!("Attach failed: {error}")
            });
            self.record_dialog_error(message);
            self.mirror_attachment_outcome(true);
        } else {
            self.pending_error = None;
            self.set_status_localized(
                "status-attach-batch-saved",
                &[],
                "Attachments added to the document.",
            );
            self.mirror_attachment_outcome(false);
        }
    }

    fn mirror_attachment_outcome(&mut self, is_error: bool) {
        self.attachments_dialog.status_message = Some(self.status_message.clone());
        if self.dialogs.open == Some(ActiveDialog::FontsCheck) {
            self.fonts_check.log_lines.push(FontsLogLine {
                text: self.status_message.clone(),
                is_error,
            });
            self.fonts_check.bump_generation();
        }
    }
}

pub(crate) fn show_attachment_prompt(
    ui: &mut egui::Ui,
    pending: Option<&PendingAttachmentBatch>,
    catalog: &Catalog,
) -> Option<AttachmentAnswer> {
    let pending = pending?;
    let text = |key: &'static str| catalog.get(key).unwrap_or(key);
    ui.label(text("dlg-attach-conflict-body"));
    ui.add_space(5.0);
    egui::ScrollArea::vertical()
        .max_height(95.0)
        .show(ui, |ui| {
            for name in &pending.conflicts {
                ui.label(name);
            }
        });
    ui.add_space(5.0);
    let [replace, keep_both, cancel] = ui_theme::dialog_footer_buttons(
        ui,
        [
            (text("dlg-attach-conflict-replace"), true, false),
            (text("dlg-attach-conflict-keep-both"), true, true),
            (text("dlg-attach-conflict-cancel"), true, false),
        ],
    );
    if replace {
        Some(AttachmentAnswer::Apply(AttachmentConflictChoice::Replace))
    } else if keep_both {
        Some(AttachmentAnswer::Apply(AttachmentConflictChoice::KeepBoth))
    } else if cancel {
        Some(AttachmentAnswer::Cancel)
    } else {
        None
    }
}
