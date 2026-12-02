//! Dialog action handlers extracted from `AppShell` to keep `lib.rs` focused.

use crate::AppShell;
use hlouis_tools::clean_whitespace;
use i18n_catalog::Locale;
use std::collections::BTreeSet;
use template_doctor::{fix_all_safe, lint_script};
use ui_dialogs::{ActiveDialog, DialogAction};
use ui_dialogs_extra::{
    AttachmentsAction, ChooseEncodingAction, FontsCheckAction, PasteOverAction, SortDialogAction,
    build_attach_command, build_delete_attachment_command,
};
use ui_style_manager::{StyleEditorAction, StyleEditorState, StyleManagerUiAction};

impl AppShell {
    pub(crate) fn sync_script_style_names(&mut self) {
        let names: Vec<String> = self
            .doc
            .script()
            .styles()
            .map(|st| st.name().to_owned())
            .collect();
        if !names.is_empty() {
            self.dialogs.script_styles = names;
        }
    }

    pub(crate) fn handle_style_manager_action(&mut self, act: StyleManagerUiAction) {
        match act {
            StyleManagerUiAction::None => {}
            StyleManagerUiAction::CommitScriptEdit {
                description,
                command,
            } => {
                if let Err(err) =
                    self.doc
                        .commit(description, command, document::CommitType::STYLES)
                {
                    self.status_message = format!("Style update failed: {err}");
                } else {
                    self.grid.sync_from_script(self.doc.script());
                    self.sync_script_style_names();
                }
            }
            StyleManagerUiAction::OpenScriptStyleEditor(name) => {
                self.style_editor
                    .load_from_script(self.doc.script(), Some(name.as_str()), true);
                self.dialogs.open = Some(ActiveDialog::StyleEditor);
            }
            StyleManagerUiAction::OpenStorageStyleEditor {
                catalog_name,
                index,
                style,
            } => {
                self.style_editor =
                    StyleEditorState::for_storage_style(catalog_name, index, &style);
                self.dialogs.open = Some(ActiveDialog::StyleEditor);
            }
            StyleManagerUiAction::Close => {
                self.dialogs.open = None;
            }
            StyleManagerUiAction::CopyStyleToOther { style, to_second } => {
                self.second_sub_ui.pending_copy_style = Some((style, to_second));
            }
        }
    }

    pub(crate) fn handle_style_editor_action(&mut self, act: StyleEditorAction) {
        match act {
            StyleEditorAction::None => {}
            StyleEditorAction::CommitScriptEdit {
                description,
                command,
                updated_name,
                close,
            } => {
                if let Err(err) =
                    self.doc
                        .commit(description, command, document::CommitType::STYLES)
                {
                    self.style_editor.error_message = Some(err.to_string());
                } else {
                    self.grid.sync_from_script(self.doc.script());
                    self.sync_script_style_names();
                    self.status_message = format!("Updated style '{updated_name}'");
                    if close {
                        self.dialogs.open = if self.style_editor.return_to_manager {
                            Some(ActiveDialog::StyleManager)
                        } else {
                            None
                        };
                    }
                }
            }
            StyleEditorAction::CommitStorageEdit {
                catalog_name,
                index,
                style,
                close,
            } => {
                let name = style.name().to_owned();
                self.style_manager
                    .update_storage_style(&catalog_name, index, style);
                self.status_message = format!("Updated storage style '{name}'");
                if close {
                    self.dialogs.open = Some(ActiveDialog::StyleManager);
                }
            }
            StyleEditorAction::Cancel => {
                self.dialogs.open = if self.style_editor.return_to_manager {
                    Some(ActiveDialog::StyleManager)
                } else {
                    None
                };
            }
        }
    }

    pub(crate) fn handle_extra_dialog_actions(
        &mut self,
        att: AttachmentsAction,
        fonts: &FontsCheckAction,
        enc: ChooseEncodingAction,
        paste_over: PasteOverAction,
        sort: SortDialogAction,
    ) {
        match att {
            AttachmentsAction::None => {}
            AttachmentsAction::AttachFile {
                kind,
                filename,
                bytes,
            } => {
                let cmd = build_attach_command(self.doc.script(), kind, &filename, &bytes);
                if let Err(err) = self.doc.commit(
                    format!("attach {filename}"),
                    cmd,
                    document::CommitType::EVERYTHING,
                ) {
                    self.status_message = format!("Attach failed: {err}");
                } else {
                    self.status_message = format!("Attached '{filename}'");
                }
            }
            AttachmentsAction::Delete { kind, filename } => {
                if let Some(cmd) =
                    build_delete_attachment_command(self.doc.script(), kind, &filename)
                {
                    if let Err(err) = self.doc.commit(
                        format!("delete attachment {filename}"),
                        cmd,
                        document::CommitType::EVERYTHING,
                    ) {
                        self.status_message = format!("Delete attachment failed: {err}");
                    } else {
                        self.status_message = format!("Deleted attachment '{filename}'");
                    }
                }
            }
            AttachmentsAction::Close => self.dialogs.open = None,
        }
        match fonts {
            FontsCheckAction::None => {}
            &FontsCheckAction::JumpToLine(idx) => {
                self.doc.set_selection(Some(idx), &[idx]);
                self.editbox.active_line = None;
                self.status_message = format!("Jumped to line {}", idx + 1);
            }
            FontsCheckAction::Close => self.dialogs.open = None,
        }
        match enc {
            ChooseEncodingAction::None => {}
            ChooseEncodingAction::Confirm {
                path, decoded_text, ..
            } => {
                self.pending_encoding_open = Some((path, decoded_text));
                self.dialogs.open = None;
            }
            ChooseEncodingAction::Cancel => self.dialogs.open = None,
        }
        match paste_over {
            PasteOverAction::None => {}
            PasteOverAction::Apply(mask) => {
                self.pending_paste_over = Some(mask);
                self.dialogs.open = None;
            }
            PasteOverAction::Cancel => self.dialogs.open = None,
        }
        match sort {
            SortDialogAction::None => {}
            SortDialogAction::Apply {
                key,
                reverse,
                selected_only,
            } => {
                let sel: Vec<usize> = self.doc.selection().to_vec();
                let scope = if selected_only {
                    Some(sel.as_slice())
                } else {
                    None
                };
                match edit_ops::stable_sort(self.doc.script(), key, reverse, scope) {
                    Ok(cmd) => {
                        if let Err(err) =
                            self.doc
                                .commit("sort lines", cmd, document::CommitType::ORDER)
                        {
                            self.status_message = format!("Sort failed: {err}");
                        } else {
                            self.grid.sync_from_script(self.doc.script());
                            "Sorted subtitle lines.".clone_into(&mut self.status_message);
                            self.dialogs.open = None;
                        }
                    }
                    Err(err) => self.status_message = format!("Sort failed: {err}"),
                }
            }
            SortDialogAction::Cancel => self.dialogs.open = None,
        }
    }

    pub(crate) fn handle_dialog_action(&mut self, act: &DialogAction) {
        match act {
            DialogAction::SavePreferences => {
                self.theme
                    .sync_from_prefs(&self.settings.appearance, self.system_is_dark, 12 * 60);
                self.grid
                    .apply_interface_prefs(&self.settings.interface, self.doc.script());
                self.dialogs.open = None;
            }
            DialogAction::ApplyStyleEditor => {
                self.status_message = format!("Updated style '{}'", self.dialogs.style_editor.name);
                self.dialogs.open = None;
            }
            DialogAction::RunKaraokeTemplater => {
                self.pending_commands
                    .push("automation/kara_templater/apply".to_owned());
            }
            DialogAction::ApplyHlouisClean(opts) => {
                let sel: BTreeSet<usize> = self.doc.selection().iter().copied().collect();
                let report = clean_whitespace(self.doc.script(), &sel, *opts);
                if report.changed_count > 0 {
                    let _ = self.doc.commit(
                        "HLouis clean whitespace",
                        report.command,
                        document::CommitType::TEXT,
                    );
                    self.grid.sync_from_script(self.doc.script());
                }
                self.status_message = if self.catalog.locale() == Locale::Vi {
                    report.message_vi
                } else {
                    report.message_en
                };
                self.dialogs.open = None;
            }
            DialogAction::TemplateDoctorFixAllSafe => {
                let fixed = fix_all_safe(self.doc.script());
                if fixed.fixed_lines > 0 {
                    let _ = self.doc.commit(
                        "Template Doctor: fix all safe",
                        fixed.command,
                        document::CommitType::TEXT,
                    );
                    self.grid.sync_from_script(self.doc.script());
                    self.dialogs.template_diags = lint_script(self.doc.script());
                }
            }
            DialogAction::AudioEqChanged => {
                // Live EQ updates apply immediately while keeping the window open.
            }
            other => self.handle_extended_dialog_action(other),
        }
    }

    /// Dispatches dialog actions that execute via `app-core` commands.
    fn handle_extended_dialog_action(&mut self, act: &DialogAction) {
        match act {
            DialogAction::ApplyShiftTimes => {
                self.pending_commands
                    .push("dialog/shift_times/apply".to_owned());
                self.dialogs.open = None;
            }
            DialogAction::ApplyTpp => {
                self.pending_commands.push("dialog/tpp/apply".to_owned());
                self.dialogs.open = None;
            }
            DialogAction::FindNext => {
                self.pending_commands.push("dialog/find/next".to_owned());
            }
            DialogAction::ReplaceOne => {
                self.pending_commands
                    .push("dialog/find/replace_one".to_owned());
            }
            DialogAction::ReplaceAll => {
                self.pending_commands
                    .push("dialog/find/replace_all".to_owned());
            }
            DialogAction::ApplySelectLines => {
                self.pending_commands
                    .push("dialog/select_lines/apply".to_owned());
                self.dialogs.open = None;
            }
            DialogAction::ApplyResample => {
                self.pending_commands
                    .push("dialog/resample/apply".to_owned());
                self.dialogs.open = None;
            }
            DialogAction::ApplyProperties => {
                self.pending_commands
                    .push("dialog/properties/apply".to_owned());
                self.dialogs.open = None;
            }
            DialogAction::ApplyJumpTo => {
                self.pending_commands
                    .push("dialog/jump_to/apply".to_owned());
                self.dialogs.open = None;
            }
            DialogAction::ImportMkvTracks { .. } => {
                self.pending_commands.push("mkv/import".to_owned());
                self.dialogs.open = None;
            }
            DialogAction::RecoverCrashFiles => {
                self.pending_commands
                    .push("dialog/recovery/recover".to_owned());
                self.dialogs.open = None;
            }
            DialogAction::DiscardCrashFiles => {
                self.pending_commands
                    .push("dialog/recovery/discard".to_owned());
                self.dialogs.open = None;
            }
            DialogAction::ResolveMismatchResample => {
                self.pending_commands
                    .push("dialog/mismatch/resample".to_owned());
                self.dialogs.open = None;
            }
            DialogAction::ResolveMismatchHeaderOnly => {
                self.pending_commands
                    .push("dialog/mismatch/header_only".to_owned());
                self.dialogs.open = None;
            }
            DialogAction::ApplyHlouisSelectByStyle { .. } => {
                self.pending_commands
                    .push("dialog/hlouis_select_by_style/apply".to_owned());
                self.dialogs.open = None;
            }
            DialogAction::TemplateDoctorFixOne(idx) => {
                self.pending_commands
                    .push(format!("dialog/template_doctor/fix_one/{idx}"));
            }
            _ => {
                self.dialogs.open = None;
            }
        }
    }
}
