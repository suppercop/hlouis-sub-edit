//! Dialog action handlers extracted from `AppShell` to keep `lib.rs` focused.

use crate::AppShell;
use crate::file_menu_state::UnsavedPendingAction;
use ass_core::{EditCommand, EventKind, ScriptFile};
use hlouis_tools::{
    apply_auto_leadin, apply_blur_and_glow, apply_clip_shape, apply_fadeworks, clean_override_tags,
    clean_whitespace, find_overlapping_lines, import_svg_to_ass_events, strip_override_tags,
};
use i18n_catalog::Locale;
use karaskel::{TemplateKind, classify_template_effect};
use std::collections::BTreeSet;
use template_doctor::{fix_all_safe, lint_script};
use ui_dialogs::{ActiveDialog, DialogAction, HelpTopic};
use ui_dialogs_extra::{
    AttachmentKind, AttachmentsAction, ChooseEncodingAction, FONT_EXTENSIONS, FontsCheckAction,
    GRAPHIC_EXTENSIONS, PasteOverAction, SortDialogAction, build_attach_command,
    build_attach_many_command, build_delete_attachment_occurrence_command,
    extract_attachment_bytes_occurrence, native_file_dialog_hook,
};
use ui_style_manager::{StyleEditorAction, StyleEditorState, StyleManagerUiAction};

/// Counts karaoke template/mixin comment lines and code comment lines in `script`.
pub(crate) fn count_karaoke_templates(script: &ScriptFile) -> (usize, usize) {
    let mut templates = 0usize;
    let mut codes = 0usize;
    if let Some(ev_sec) = script.events_section() {
        for ev in ev_sec.events() {
            if ev.kind() != EventKind::Comment {
                continue;
            }
            if let Some((kind, _, _)) = classify_template_effect(ev.effect()) {
                match kind {
                    TemplateKind::Code => codes += 1,
                    TemplateKind::Template | TemplateKind::Mixin => templates += 1,
                }
            }
        }
    }
    (templates, codes)
}

/// Checks whether `doc` has any `template` or `mixin` comment rows, cached by `commit_id`.
pub(crate) fn has_karaoke_templates_cached(
    doc: &document::DocumentController,
    cache: &mut Option<(u64, bool)>,
) -> bool {
    let cid = doc.commit_id();
    if let Some((cached_cid, val)) = *cache
        && cached_cid == cid
    {
        return val;
    }
    let val = doc.script().events_section().is_some_and(|sec| {
        sec.events().any(|ev| {
            ev.kind() == EventKind::Comment
                && matches!(
                    classify_template_effect(ev.effect()),
                    Some((TemplateKind::Template | TemplateKind::Mixin, _, _))
                )
        })
    });
    *cache = Some((cid, val));
    val
}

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

    pub fn format_catalog(
        &self,
        key: &str,
        args: &[(&str, &str)],
        fallback: impl FnOnce() -> String,
    ) -> String {
        let mut msg = String::new();
        if self.catalog.format_into(key, args, &mut msg) {
            msg
        } else {
            fallback()
        }
    }

    pub(crate) fn record_dialog_error(&mut self, msg: String) {
        self.status_message.clone_from(&msg);
        if self.dialogs.open == Some(ActiveDialog::SvgImport) {
            self.dialogs.svg_import.status_msg = Some(msg.clone());
        }
        self.pending_error = Some(msg);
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
                    let err_s = err.to_string();
                    let msg = self.format_catalog(
                        "err-style-update-failed",
                        &[("error", &err_s)],
                        || format!("Style update failed: {err_s}"),
                    );
                    self.record_dialog_error(msg);
                } else {
                    self.sync_grid_after_structural_edit();
                    self.second_sub_ui.styles_need_second_sync = true;
                    self.sync_script_style_names();
                    self.pending_error = None;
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
            StyleManagerUiAction::Help => {
                self.dialogs.open_help = Some(HelpTopic::StylesManager);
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
                    let err_s = err.to_string();
                    self.style_editor.error_message = Some(err_s.clone());
                    let msg = self.format_catalog(
                        "err-style-update-failed",
                        &[("error", &err_s)],
                        || format!("Style update failed: {err_s}"),
                    );
                    self.record_dialog_error(msg);
                } else {
                    self.sync_grid_after_structural_edit();
                    self.second_sub_ui.styles_need_second_sync = true;
                    self.sync_script_style_names();
                    self.pending_error = None;
                    self.status_message = self.format_catalog(
                        "status-updated-style",
                        &[("name", &updated_name)],
                        || format!("Updated style '{updated_name}'"),
                    );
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
                match self
                    .style_manager
                    .try_update_storage_style(&catalog_name, index, style)
                {
                    Ok(()) => {
                        self.style_editor.error_message = None;
                        self.pending_error = None;
                        self.status_message = self.format_catalog(
                            "status-updated-storage-style",
                            &[("name", &name)],
                            || format!("Updated storage style '{name}'"),
                        );
                        if close {
                            self.dialogs.open = Some(ActiveDialog::StyleManager);
                        }
                    }
                    Err(err) => {
                        self.style_editor.error_message = Some(err.clone());
                        let msg = self.format_catalog(
                            "err-style-update-failed",
                            &[("error", &err)],
                            || format!("Style update failed: {err}"),
                        );
                        self.record_dialog_error(msg);
                    }
                }
            }
            StyleEditorAction::Cancel => {
                self.dialogs.open = if self.style_editor.return_to_manager {
                    Some(ActiveDialog::StyleManager)
                } else {
                    None
                };
            }
            StyleEditorAction::OpenHelp => {
                self.dialogs.open_help = Some(HelpTopic::StylesManager);
            }
        }
    }

    fn handle_attachments_action(&mut self, att: &AttachmentsAction) {
        match att {
            AttachmentsAction::None => {}
            AttachmentsAction::AttachFile {
                kind,
                filename,
                bytes,
            } => self.handle_attach_single(*kind, filename, bytes),
            AttachmentsAction::AttachFiles { kind, items } => {
                self.handle_attach_many(*kind, items);
            }
            AttachmentsAction::RequestAttachFiles { kind } => {
                self.handle_request_attach_files(*kind);
            }
            AttachmentsAction::RequestExtract {
                kind,
                filename,
                occurrence,
            } => self.handle_request_extract_attachment(*kind, filename, *occurrence),
            AttachmentsAction::Delete {
                kind,
                filename,
                occurrence,
            } => self.handle_delete_attachment(*kind, filename, *occurrence),
            AttachmentsAction::Help => {
                self.dialogs.open_help = Some(HelpTopic::Attachments);
            }
            AttachmentsAction::Close => self.dialogs.open = None,
        }
    }

    fn handle_attach_single(&mut self, kind: AttachmentKind, filename: &str, bytes: &[u8]) {
        let cmd = build_attach_command(self.doc.script(), kind, filename, bytes);
        if let Err(err) = self.doc.commit(
            format!("attach {filename}"),
            cmd,
            document::CommitType::ATTACHMENTS,
        ) {
            let err_str = err.to_string();
            let msg = self.format_catalog("err-attach-failed", &[("error", &err_str)], || {
                format!("Attach failed: {err_str}")
            });
            self.record_dialog_error(msg);
        } else {
            self.pending_error = None;
            self.status_message =
                self.format_catalog("status-attached-file", &[("name", filename)], || {
                    format!("Attached '{filename}'")
                });
        }
    }

    fn handle_attach_many(&mut self, kind: AttachmentKind, items: &[(String, Vec<u8>)]) {
        let cmd = build_attach_many_command(self.doc.script(), kind, items);
        let count = items.len();
        let desc = if count == 1 {
            format!("attach {}", items[0].0)
        } else {
            format!("attach {count} files")
        };
        if let Err(err) = self
            .doc
            .commit(desc, cmd, document::CommitType::ATTACHMENTS)
        {
            let err_str = err.to_string();
            let msg = self.format_catalog("err-attach-failed", &[("error", &err_str)], || {
                format!("Attach failed: {err_str}")
            });
            self.record_dialog_error(msg);
        } else {
            self.pending_error = None;
            if count == 1 {
                self.status_message =
                    self.format_catalog("status-attached-file", &[("name", &items[0].0)], || {
                        format!("Attached '{}'", items[0].0)
                    });
            } else {
                let cnt_s = count.to_string();
                self.status_message =
                    self.format_catalog("status-attached-files", &[("count", &cnt_s)], || {
                        format!("Attached {count} file(s)")
                    });
            }
        }
    }

    fn handle_request_attach_files(&mut self, kind: AttachmentKind) {
        if self.headless_no_rfd {
            return;
        }
        let Some(hook) = native_file_dialog_hook() else {
            return;
        };
        let (title_key, title_fb, filter_key, filter_fb, exts) = match kind {
            AttachmentKind::Font => (
                "dlg-pick-attach-font",
                "Attach Font",
                "dlg-filter-fonts",
                "Fonts",
                FONT_EXTENSIONS,
            ),
            AttachmentKind::Graphic => (
                "dlg-pick-attach-graphic",
                "Attach Graphic",
                "dlg-filter-graphics",
                "Images",
                GRAPHIC_EXTENSIONS,
            ),
        };
        let title = self.catalog.get(title_key).unwrap_or(title_fb);
        let filter_lbl = self.catalog.get(filter_key).unwrap_or(filter_fb);
        let paths = hook.pick_files(title, &[(filter_lbl, exts)]);
        let mut items = Vec::with_capacity(paths.len());
        for path in paths {
            let Some(name) = path.file_name().and_then(|s| s.to_str()).map(str::to_owned) else {
                continue;
            };
            match std::fs::read(&path) {
                Ok(bytes) => items.push((name, bytes)),
                Err(err) => {
                    let err_s = err.to_string();
                    let msg =
                        self.format_catalog("err-attach-failed", &[("error", &err_s)], || {
                            format!("Attach failed: {err_s}")
                        });
                    self.record_dialog_error(msg);
                    return;
                }
            }
        }
        if !items.is_empty() {
            self.handle_attach_many(kind, &items);
        }
    }

    fn handle_request_extract_attachment(
        &mut self,
        kind: AttachmentKind,
        filename: &str,
        occurrence: usize,
    ) {
        match extract_attachment_bytes_occurrence(self.doc.script(), kind, filename, occurrence) {
            Ok(bytes) => {
                if !self.headless_no_rfd
                    && let Some(hook) = native_file_dialog_hook()
                {
                    let title = self
                        .catalog
                        .get("dlg-pick-extract-attachment")
                        .unwrap_or("Extract Attachment");
                    if let Some(dest) = hook.save_file(title, Some(filename), &[]) {
                        if let Err(err) =
                            autosave::write_atomic_with_durability(&dest, &bytes, true)
                        {
                            let err_s = err.to_string();
                            let msg = self.format_catalog(
                                "err-extract-attachment-failed",
                                &[("error", &err_s)],
                                || format!("Extract failed: {err_s}"),
                            );
                            self.record_dialog_error(msg);
                        } else {
                            self.pending_error = None;
                            self.status_message = self.format_catalog(
                                "status-extracted-attachment",
                                &[("name", filename)],
                                || format!("Extracted '{filename}'"),
                            );
                        }
                    }
                }
            }
            Err(err_s) => {
                let msg = self.format_catalog(
                    "err-extract-attachment-failed",
                    &[("error", &err_s)],
                    || format!("Extract failed: {err_s}"),
                );
                self.record_dialog_error(msg);
            }
        }
    }

    fn handle_delete_attachment(
        &mut self,
        kind: AttachmentKind,
        filename: &str,
        occurrence: usize,
    ) {
        if let Some(cmd) = build_delete_attachment_occurrence_command(
            self.doc.script(),
            kind,
            filename,
            occurrence,
        ) {
            if let Err(err) = self.doc.commit(
                format!("delete attachment {filename}"),
                cmd,
                document::CommitType::ATTACHMENTS,
            ) {
                let err_str = err.to_string();
                let msg = self.format_catalog(
                    "err-delete-attachment-failed",
                    &[("error", &err_str)],
                    || format!("Delete attachment failed: {err_str}"),
                );
                self.record_dialog_error(msg);
            } else {
                self.pending_error = None;
                self.status_message =
                    self.format_catalog("status-deleted-attachment", &[("name", filename)], || {
                        format!("Deleted attachment '{filename}'")
                    });
            }
        } else {
            let msg =
                self.format_catalog("err-attachment-not-found", &[("name", filename)], || {
                    format!("Attachment '{filename}' not found in script.")
                });
            self.record_dialog_error(msg);
        }
    }

    pub(crate) fn handle_extra_dialog_actions(
        &mut self,
        att: &AttachmentsAction,
        fonts: &FontsCheckAction,
        enc: ChooseEncodingAction,
        paste_over: PasteOverAction,
        sort: SortDialogAction,
    ) {
        self.handle_attachments_action(att);
        match fonts {
            FontsCheckAction::None => {}
            &FontsCheckAction::JumpToLine(idx) => {
                self.doc.set_selection(Some(idx), &[idx]);
                self.grid.model.set_selection(Some(idx), &[idx]);
                self.editbox.invalidate_cache();
                self.grid.scroll_to_active();
                let line_str = (idx + 1).to_string();
                let mut msg = String::new();
                if !self.catalog.format_into(
                    "status-jumped-to-line",
                    &[("line", &line_str)],
                    &mut msg,
                ) {
                    msg = format!("Jumped to line {}", idx + 1);
                }
                self.status_message = msg;
            }
            FontsCheckAction::Start => {
                self.pending_commands
                    .push("file/fonts_collector/start".to_owned());
            }
            FontsCheckAction::CancelRunning => {
                self.fonts_check.cancel_requested = true;
                self.pending_commands
                    .push("file/fonts_collector/cancel".to_owned());
            }
            FontsCheckAction::OpenDestinationFolder(folder) => {
                self.fonts_check.last_output_dir = Some(folder.clone());
                self.pending_commands
                    .push("file/fonts_collector/open_dest".to_owned());
            }
            FontsCheckAction::BrowseDestination => {
                self.pending_commands
                    .push("file/fonts_collector/browse".to_owned());
            }
            FontsCheckAction::Help => {
                self.dialogs.open_help = Some(HelpTopic::FontsCollector);
            }
            FontsCheckAction::Close => {
                if self.fonts_check.running {
                    self.fonts_check.cancel_requested = true;
                    self.pending_commands
                        .push("file/fonts_collector/cancel".to_owned());
                }
                self.dialogs.open = None;
            }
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
        self.handle_sort_dialog_action(sort);
    }

    fn handle_sort_dialog_action(&mut self, sort: SortDialogAction) {
        match sort {
            SortDialogAction::None => {}
            SortDialogAction::Apply {
                key,
                reverse,
                selected_only,
            } => {
                if self.hosted_by_app_core {
                    self.pending_sort_request =
                        Some((key, reverse, selected_only, self.sort_targets_second));
                    self.pending_commands.push("dialog/sort/apply".to_owned());
                    return;
                }
                if self.sort_targets_second {
                    self.second_sub_ui.pending_second_sort = Some((key, reverse, selected_only));
                    self.sort_targets_second = false;
                    self.dialogs.open = None;
                    return;
                }
                if !self.flush_amend_or_error() {
                    return;
                }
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
                            let err_str = err.to_string();
                            let msg = self.format_catalog(
                                "err-sort-failed",
                                &[("error", &err_str)],
                                || format!("Sort failed: {err_str}"),
                            );
                            self.record_dialog_error(msg);
                        } else {
                            self.grid.sync_from_script(self.doc.script());
                            self.grid
                                .model
                                .set_folds(ass_core::extract_folds(self.doc.script()));
                            self.grid
                                .model
                                .set_selection(self.doc.active_line(), self.doc.selection());
                            self.editbox.invalidate_cache();
                            self.pending_error = None;
                            self.status_message = self
                                .catalog
                                .get("status-sorted-lines")
                                .unwrap_or("Sorted subtitle lines.")
                                .to_owned();
                            self.sort_targets_second = false;
                            self.dialogs.open = None;
                        }
                    }
                    Err(err) => {
                        let err_str = err.to_string();
                        let msg =
                            self.format_catalog("err-sort-failed", &[("error", &err_str)], || {
                                format!("Sort failed: {err_str}")
                            });
                        self.record_dialog_error(msg);
                    }
                }
            }
            SortDialogAction::Cancel => {
                self.sort_targets_second = false;
                self.dialogs.open = None;
            }
        }
    }

    fn handle_template_doctor_fix_all_safe(&mut self) {
        if self.hosted_by_app_core {
            self.pending_commands
                .push("dialog/template_doctor/fix_all_safe".to_owned());
            return;
        }
        if !self.flush_amend_or_error() {
            return;
        }
        let fixed = fix_all_safe(self.doc.script());
        if fixed.fixed_lines > 0 {
            if let Err(err) = self.doc.commit(
                "Template Doctor: fix all safe",
                fixed.command,
                document::CommitType::TEXT,
            ) {
                let err_str = err.to_string();
                let mut msg = String::new();
                if !self.catalog.format_into(
                    "err-doctor-fix-failed",
                    &[("error", &err_str)],
                    &mut msg,
                ) {
                    msg = format!("Template Doctor fix failed: {err_str}");
                }
                self.record_dialog_error(msg);
                return;
            }
            self.sync_grid_after_structural_edit();
            self.dialogs.template_diags = lint_script(self.doc.script());
            self.pending_error = None;
            let lines_str = fixed.fixed_lines.to_string();
            let fixes_str = fixed.applied_fixes.to_string();
            let mut msg = String::new();
            if !self.catalog.format_into(
                "status-doctor-fixed",
                &[("lines", &lines_str), ("fixes", &fixes_str)],
                &mut msg,
            ) {
                msg = format!(
                    "Template Doctor: fixed {} line(s) ({} fix(es)).",
                    fixed.fixed_lines, fixed.applied_fixes
                );
            }
            self.status_message = msg;
        } else {
            self.pending_error = None;
            self.status_message = self
                .catalog
                .get("status-doctor-none")
                .unwrap_or("Template Doctor: no safe auto-fixes available.")
                .to_owned();
        }
    }

    fn handle_hlouis_clean(&mut self, opts: hlouis_tools::CleanOptions) {
        if self.hosted_by_app_core {
            self.pending_hlouis_clean = Some(opts);
            self.pending_commands
                .push("dialog/hlouis_clean/apply".to_owned());
            self.dialogs.open = None;
            return;
        }
        if !self.flush_amend_or_error() {
            return;
        }
        let sel: BTreeSet<usize> = self.doc.selection().iter().copied().collect();
        let report = clean_whitespace(self.doc.script(), &sel, opts);
        if report.changed_count > 0 {
            if let Err(err) = self.doc.commit(
                "HLouis clean whitespace",
                report.command,
                document::CommitType::TEXT,
            ) {
                let err_str = err.to_string();
                let mut msg = String::new();
                if !self.catalog.format_into(
                    "err-clean-whitespace-failed",
                    &[("error", &err_str)],
                    &mut msg,
                ) {
                    msg = format!("Clean whitespace failed: {err_str}");
                }
                self.record_dialog_error(msg);
                return;
            }
            self.sync_grid_after_structural_edit();
        }
        self.pending_error = None;
        self.status_message = if self.catalog.locale() == Locale::Vi {
            report.message_vi
        } else {
            report.message_en
        };
        self.dialogs.open = None;
    }

    /// Forwards a dialog action to its app-core command (owner decision 2026-12-02: the document logic lives in
    /// app-core `dialogs_exec.rs`; ui-shell only dispatches). `close` closes the dialog in standalone mode;
    /// when `hosted_by_app_core` is true, `app-core` keeps the dialog open on validation error and closes on `Ok`.
    pub(crate) fn forward_dialog_command(&mut self, command: &str, close: bool) {
        self.pending_commands.push(command.to_owned());
        if close && !self.hosted_by_app_core {
            self.dialogs.open = None;
        }
    }

    // One exhaustive match over every DialogAction (no wildcard) so a new action cannot be forgotten.
    #[allow(clippy::too_many_lines)]
    pub(crate) fn handle_dialog_action(&mut self, act: &DialogAction) {
        match act {
            DialogAction::Close => {
                if self.dialogs.open == Some(ActiveDialog::MotionTracker)
                    && self.dialogs.motion_tracker.tracking_active
                {
                    self.dialogs.motion_tracker.tracking_active = false;
                    self.pending_commands
                        .push("dialog/automation/cancel_sign_tracker".to_owned());
                }
                self.cleanup_active_dialog_on_close();
                self.dialogs.open = None;
            }
            DialogAction::ApplyShiftTimes => {
                self.forward_dialog_command("dialog/shift_times/apply", true);
            }
            DialogAction::ApplyTpp => self.forward_dialog_command("dialog/tpp/apply", true),
            DialogAction::ApplyKanjiTimer => {
                if self.hosted_by_app_core {
                    self.forward_dialog_command("dialog/kanji_timer/apply", true);
                } else {
                    let edits = self.dialogs.kanji_timer.take_staged_edits();
                    let mut cmds = Vec::with_capacity(edits.len());
                    if let Some(sec) = self.doc.script().events_section() {
                        for edit in edits {
                            if let Some(ev) = sec.get_event(edit.event_index)
                                && ev.text() != edit.new_text
                            {
                                cmds.push(ass_core::EditCommand::ModifyEventText {
                                    index: edit.event_index,
                                    before: ev.text().to_owned(),
                                    after: edit.new_text,
                                });
                            }
                        }
                    }
                    if cmds.is_empty() {
                        self.dialogs.open = None;
                    } else {
                        match self.doc.commit(
                            "kanji timer",
                            ass_core::EditCommand::Batch(cmds),
                            document::CommitType::TEXT,
                        ) {
                            Ok(_) => {
                                self.sync_grid_after_structural_edit();
                                self.dialogs.open = None;
                            }
                            Err(err) => {
                                let err_s = err.to_string();
                                self.record_dialog_error(err_s);
                            }
                        }
                    }
                }
            }
            DialogAction::ApplyTransformFramerate => {
                self.forward_dialog_command("dialog/transform_framerate/apply", true);
            }
            DialogAction::FindNext => self.forward_dialog_command("dialog/find/next", false),
            DialogAction::ReplaceOne => {
                self.forward_dialog_command("dialog/find/replace_one", false);
            }
            DialogAction::ReplaceAll => {
                self.forward_dialog_command("dialog/find/replace_all", false);
            }
            DialogAction::ApplySelectLines => {
                self.forward_dialog_command("dialog/select_lines/apply_and_close", true);
            }
            DialogAction::ApplySelectLinesKeepOpen => {
                self.forward_dialog_command("dialog/select_lines/apply", false);
            }
            DialogAction::ApplyResample => {
                self.forward_dialog_command("dialog/resample/apply", true);
            }
            DialogAction::RunFrameCheck => {
                self.dialogs.frame_check.checking = true;
                self.dialogs.frame_check.error = None;
                self.pending_commands
                    .push("dialog/frame_check/run".to_owned());
            }
            DialogAction::CheckUpdatesNow => {
                self.dialogs.update_checker.checking = true;
                self.dialogs.update_checker.dialog.status = None;
                self.pending_commands
                    .push("dialog/check_updates/run".to_owned());
            }
            DialogAction::ApplyProperties => {
                self.forward_dialog_command("dialog/properties/apply", true);
            }
            DialogAction::ApplyJumpTo => self.forward_dialog_command("dialog/jump_to/apply", true),
            DialogAction::SavePreferences => {
                self.sync_runtime_from_prefs();
                self.pending_commands.push("app/prefs/applied".to_owned());
                self.pending_error = None;
                self.dialogs.open = None;
            }
            DialogAction::RecoverCrashFiles => {
                self.pending_commands
                    .push("dialog/recovery/recover".to_owned());
                self.status_message = self
                    .catalog
                    .get("status-recovery-requested")
                    .unwrap_or("Requested crash recovery.")
                    .to_owned();
                if !self.hosted_by_app_core {
                    self.dialogs.open = None;
                }
            }
            DialogAction::DiscardCrashFiles => {
                self.pending_commands
                    .push("dialog/recovery/discard".to_owned());
                if !self.hosted_by_app_core {
                    self.dialogs.recovery_files.clear();
                    self.status_message = self
                        .catalog
                        .get("status-recovery-discarded")
                        .unwrap_or("Discarded crash recovery snapshots.")
                        .to_owned();
                    self.dialogs.open = None;
                }
            }
            DialogAction::StyleManager(_)
            | DialogAction::ApplyStyleEditor
            | DialogAction::RunFontsCheck
            | DialogAction::ImportMkvTracks { .. }
            | DialogAction::ResolveMismatchResample
            | DialogAction::ResolveMismatchHeaderOnly
            | DialogAction::ResolveMismatchIgnore => {
                // Handled by dedicated modals / app-core bridges or live-applied in place.
            }
            DialogAction::AudioEqChanged => {
                if self.hosted_by_app_core {
                    self.forward_dialog_command("dialog/audio_eq/changed", false);
                }
            }
            DialogAction::ApplyHlouisSelectByStyle { .. } => {
                self.forward_dialog_command("dialog/hlouis_select_by_style/apply", true);
            }
            DialogAction::ApplyHlouisClean(opts) => self.handle_hlouis_clean(*opts),
            DialogAction::RunKaraokeTemplater => {
                self.forward_dialog_command("automation/kara_templater/apply", false);
            }
            DialogAction::TemplateDoctorFixOne(idx) => self
                .pending_commands
                .push(format!("dialog/template_doctor/fix_one/{idx}")),
            DialogAction::TemplateDoctorFixAllSafe => self.handle_template_doctor_fix_all_safe(),
            DialogAction::OpenHelp(topic) => {
                self.dialogs.open_help = Some(*topic);
            }
            DialogAction::StylingSetStyle(style_name) => {
                self.dialogs
                    .styling_assistant
                    .set_style_buf
                    .clone_from(style_name);
                self.forward_dialog_command("dialog/styling/apply", false);
            }
            DialogAction::StylingNextLine => {
                self.forward_dialog_command("dialog/styling/next", false);
            }
            DialogAction::StylingPrevLine => {
                self.forward_dialog_command("dialog/styling/prev", false);
            }
            DialogAction::StylingPlayAudio => {
                self.forward_dialog_command("dialog/styling/play_audio", false);
            }
            DialogAction::StylingPlayVideo => {
                self.forward_dialog_command("dialog/styling/play_video", false);
            }
            DialogAction::TranslationCommitNext(text) => {
                self.dialogs
                    .translation_assistant
                    .translation_buf
                    .clone_from(text);
                self.forward_dialog_command("dialog/translation/commit", false);
            }
            DialogAction::TranslationNextLine => {
                self.forward_dialog_command("dialog/translation/next", false);
            }
            DialogAction::TranslationPrevLine => {
                self.forward_dialog_command("dialog/translation/prev", false);
            }
            DialogAction::TranslationDeleteCurrentLine => {
                self.forward_dialog_command("dialog/translation/delete", false);
            }
            DialogAction::TranslationPlayAudio => {
                self.forward_dialog_command("dialog/translation/play_audio", false);
            }
            DialogAction::TranslationPlayVideo => {
                self.forward_dialog_command("dialog/translation/play_video", false);
            }
            DialogAction::UnsavedSave => {
                self.flush_editbox_before_dialog();
                self.dialogs.open = None;
                self.pending_commands
                    .push("file/unsaved/save_and_continue".to_owned());
            }
            DialogAction::UnsavedDontSave => {
                let next = self.file_menu.pending_unsaved_action.take();
                self.dialogs.open = None;
                match next {
                    Some(UnsavedPendingAction::NewSubtitles) => {
                        self.pending_commands.push("subtitle/new".to_owned());
                    }
                    Some(UnsavedPendingAction::OpenSubtitles) => {
                        self.pending_commands.push("subtitle/open".to_owned());
                    }
                    Some(UnsavedPendingAction::OpenCharset) => {
                        self.pending_commands
                            .push("subtitle/open/charset".to_owned());
                    }
                    Some(UnsavedPendingAction::OpenAutosaved) => {
                        if let Some(dir) = self.file_menu.autosave_dir.clone() {
                            self.file_menu.open_autosave.open_for_dir(dir);
                        }
                        self.dialogs.open = Some(ActiveDialog::OpenAutosave);
                    }
                    Some(UnsavedPendingAction::OpenFromVideo) => {
                        self.pending_commands.push("subtitle/open/video".to_owned());
                    }
                    Some(UnsavedPendingAction::OpenRecent(path)) => {
                        self.file_menu.pending_recent_open = Some(path);
                        self.pending_commands
                            .push("subtitle/open/recent".to_owned());
                    }
                    Some(UnsavedPendingAction::Exit) => {
                        self.pending_commands.push("app/exit/force".to_owned());
                    }
                    None => {}
                }
            }
            DialogAction::UnsavedCancel => {
                self.file_menu.pending_unsaved_action = None;
                self.dialogs.open = None;
            }
            DialogAction::AutomationAddScript => {
                self.forward_dialog_command("dialog/automation/add", false);
            }
            DialogAction::AutomationRemoveScript(script_id) => {
                self.automation_script_action_id = Some(script_id.clone());
                self.forward_dialog_command("dialog/automation/remove", false);
            }
            DialogAction::AutomationReloadScript(script_id) => {
                self.automation_script_action_id = Some(script_id.clone());
                self.forward_dialog_command("dialog/automation/reload_one", false);
            }
            DialogAction::AutomationReloadAll => {
                self.forward_dialog_command("automation/reload", false);
            }
            DialogAction::AutomationOpenAutoloadFolder => {
                self.forward_dialog_command("dialog/automation/open_folder", false);
            }
            DialogAction::ApplyFadeWorks => {
                self.handle_fadeworks_apply();
            }
            DialogAction::SampleVideoBlur => {
                self.forward_dialog_command("dialog/automation/sample_blur", false);
            }
            DialogAction::ApplyBlurGlow => {
                self.handle_blur_glow_apply();
            }
            DialogAction::RunSignTracker => {
                self.forward_dialog_command("dialog/automation/run_sign_tracker", false);
            }
            DialogAction::CancelSignTracker => {
                self.forward_dialog_command("dialog/automation/cancel_sign_tracker", false);
            }
            DialogAction::TrackerRegionFromSelection => {
                self.forward_dialog_command(
                    "dialog/automation/tracker_region_from_selection",
                    false,
                );
            }
            DialogAction::TrackerInspectFrame(idx) => {
                let cmd = format!("dialog/automation/inspect_frame/{idx}");
                self.forward_dialog_command(&cmd, false);
            }
            DialogAction::CorrectFrameQuad => {
                self.forward_dialog_command("dialog/automation/correct_frame_quad", false);
            }
            DialogAction::ApplySignTrackToSubtitles => {
                self.forward_dialog_command("dialog/automation/apply_sign_track", false);
            }
            DialogAction::CopyAeKeyframeData => {
                self.forward_dialog_command("dialog/automation/copy_ae_keyframes", false);
            }
            DialogAction::PasteMotionFromClipboard => {
                self.dialogs.motion_tracker.needs_host_clipboard = true;
                self.forward_dialog_command("dialog/automation/paste_motion", false);
            }
            DialogAction::ApplyMotionData => {
                self.forward_dialog_command("dialog/automation/apply_motion_data", false);
            }
            DialogAction::ApplyClipShape => {
                self.handle_clip_shape_apply();
            }
            DialogAction::ApplySvgImport => {
                self.handle_svg_import_apply();
            }
            DialogAction::BrowseSvgFile => {
                self.handle_browse_svg_file();
            }
            DialogAction::AutomationLuaSubmit(btn) => {
                self.pending_automation_lua_submit.clone_from(btn);
                self.dialogs.open = None;
                self.forward_dialog_command("dialog/automation_lua/submit", false);
            }
            DialogAction::AutomationLuaCancel => {
                self.pending_automation_lua_submit = None;
                self.dialogs.open = None;
                self.forward_dialog_command("dialog/automation_lua/cancel", false);
            }
            DialogAction::ConfirmAudioTrack(stream_idx) => {
                self.pending_audio_track_select = Some(*stream_idx);
                self.dialogs.open = None;
                self.pending_commands
                    .push("dialog/choose_audio/confirm".to_owned());
            }
            DialogAction::CancelAudioTrack => {
                self.dialogs.open = None;
                if !self.hosted_by_app_core {
                    self.detach_audio();
                }
                self.pending_commands
                    .push("dialog/choose_audio/cancel".to_owned());
            }
            DialogAction::ApplyCustomAspectRatio(ratio) => {
                self.video.display.aspect_mode = ui_video::AspectRatioMode::Custom(*ratio);
                self.dialogs.open = None;
                let ratio_lbl = format!("{ratio:.3}:1");
                let mut msg = String::new();
                if !self.catalog.format_into(
                    "status-ar-override",
                    &[("mode", ratio_lbl.as_str())],
                    &mut msg,
                ) {
                    msg = format!("Aspect ratio override: {ratio_lbl}");
                }
                self.status_message = msg;
            }
            DialogAction::LossySaveAsUtf8 => {
                self.forward_dialog_command("dialog/lossy_encoding/save_utf8", true);
            }
            DialogAction::LossyCancel => {
                self.forward_dialog_command("dialog/lossy_encoding/cancel", true);
            }
        }
    }

    pub(crate) fn format_count_status(
        &self,
        key: &str,
        fallback_prefix: &str,
        count: usize,
    ) -> String {
        let cnt = count.to_string();
        let mut msg = String::new();
        if !self.catalog.format_into(key, &[("count", &cnt)], &mut msg) {
            msg = format!("{fallback_prefix}: {cnt} line(s)");
        }
        msg
    }

    pub(crate) fn run_automation_builtin_command(&mut self, cmd_id: &str) {
        if self.hosted_by_app_core {
            self.pending_commands.push(cmd_id.to_owned());
            return;
        }
        if !self.flush_amend_or_error() {
            return;
        }
        match cmd_id {
            "automation/auto_leadin" => {
                match apply_auto_leadin(self.doc.script(), self.doc.selection()) {
                    Ok(Some((cmd, rep))) => {
                        if let Err(err) = self.doc.commit(
                            "Automatic karaoke lead-in",
                            cmd,
                            document::CommitType::TEXT,
                        ) {
                            self.record_dialog_error(err.to_string());
                            return;
                        }
                        self.sync_grid_after_structural_edit();
                        self.status_message = self.format_count_status(
                            "status-auto-leadin-done",
                            "Auto Lead-in",
                            rep.modified_lines,
                        );
                    }
                    Ok(None) => {
                        self.status_message =
                            self.format_count_status("status-auto-leadin-done", "Auto Lead-in", 0);
                    }
                    Err(err) => self.record_dialog_error(err),
                }
            }
            "automation/clean_tags" => {
                match clean_override_tags(self.doc.script(), self.doc.selection()) {
                    Ok(Some((cmd, count))) => {
                        if let Err(err) =
                            self.doc
                                .commit("Clean Tags", cmd, document::CommitType::TEXT)
                        {
                            self.record_dialog_error(err.to_string());
                            return;
                        }
                        self.sync_grid_after_structural_edit();
                        self.status_message =
                            self.format_count_status("status-auto-clean-done", "Clean Tags", count);
                    }
                    Ok(None) => {
                        self.status_message =
                            self.format_count_status("status-auto-clean-done", "Clean Tags", 0);
                    }
                    Err(err) => self.record_dialog_error(err),
                }
            }
            "automation/select_overlaps" => {
                let sel = find_overlapping_lines(self.doc.script(), self.doc.selection());
                if let Some(&first) = sel.first() {
                    self.doc.set_selection(Some(first), &sel);
                    self.grid.model.set_selection(Some(first), &sel);
                    self.editbox.invalidate_cache();
                    self.status_message = self.format_count_status(
                        "status-auto-overlaps-found",
                        "Select Overlaps",
                        sel.len(),
                    );
                } else {
                    self.status_message = self
                        .catalog
                        .get("status-auto-overlaps-none")
                        .unwrap_or("Select Overlaps: no overlapping lines found")
                        .to_owned();
                }
            }
            "automation/strip_tags" => {
                match strip_override_tags(self.doc.script(), self.doc.selection()) {
                    Ok(Some((cmd, count))) => {
                        if let Err(err) =
                            self.doc
                                .commit("Strip tags", cmd, document::CommitType::TEXT)
                        {
                            self.record_dialog_error(err.to_string());
                            return;
                        }
                        self.sync_grid_after_structural_edit();
                        self.status_message =
                            self.format_count_status("status-auto-strip-done", "Strip Tags", count);
                    }
                    Ok(None) => {
                        self.status_message =
                            self.format_count_status("status-auto-strip-done", "Strip Tags", 0);
                    }
                    Err(err) => self.record_dialog_error(err),
                }
            }
            _ => {}
        }
    }

    fn handle_fadeworks_apply(&mut self) {
        if self.hosted_by_app_core {
            self.forward_dialog_command("dialog/automation/fadeworks", true);
            return;
        }
        if !self.flush_amend_or_error() {
            return;
        }
        match apply_fadeworks(
            self.doc.script(),
            self.doc.selection(),
            self.dialogs.fadeworks_fps,
            &self.dialogs.fadeworks,
        ) {
            Ok(Some((cmd, count))) => {
                if let Err(err) = self
                    .doc
                    .commit("FadeWorks", cmd, document::CommitType::TEXT)
                {
                    self.record_dialog_error(err.to_string());
                    return;
                }
                self.sync_grid_after_structural_edit();
                self.dialogs.open = None;
                self.status_message =
                    self.format_count_status("status-auto-fadeworks-done", "FadeWorks", count);
            }
            Ok(None) => {
                self.dialogs.open = None;
                self.status_message =
                    self.format_count_status("status-auto-fadeworks-done", "FadeWorks", 0);
            }
            Err(err) => self.record_dialog_error(err),
        }
    }

    fn handle_blur_glow_apply(&mut self) {
        if self.hosted_by_app_core {
            self.forward_dialog_command("dialog/automation/blur_glow", true);
            return;
        }
        if !self.flush_amend_or_error() {
            return;
        }
        match apply_blur_and_glow(
            self.doc.script(),
            self.doc.selection(),
            &self.dialogs.blur_glow,
        ) {
            Ok(Some((cmd, rep))) => {
                if let Err(err) = self
                    .doc
                    .commit("Blur & Glow", cmd, document::CommitType::ORDER)
                {
                    self.record_dialog_error(err.to_string());
                    return;
                }
                self.sync_grid_after_structural_edit();
                self.dialogs.open = None;
                self.status_message = self.format_count_status(
                    "status-auto-blur-done",
                    "Blur & Glow",
                    rep.processed_lines,
                );
            }
            Ok(None) => {
                self.dialogs.open = None;
                self.status_message =
                    self.format_count_status("status-auto-blur-done", "Blur & Glow", 0);
            }
            Err(err) => self.record_dialog_error(err),
        }
    }

    fn handle_clip_shape_apply(&mut self) {
        if self.hosted_by_app_core {
            self.forward_dialog_command("dialog/automation/clip_shape", true);
            return;
        }
        if !self.flush_amend_or_error() {
            return;
        }
        match apply_clip_shape(
            self.doc.script(),
            self.doc.selection(),
            &self.dialogs.clip_shape,
        ) {
            Ok(Some((cmd, count))) => {
                if let Err(err) =
                    self.doc
                        .commit("Clip <-> Shape", cmd, document::CommitType::ORDER)
                {
                    self.record_dialog_error(err.to_string());
                    return;
                }
                self.sync_grid_after_structural_edit();
                self.dialogs.open = None;
                self.status_message =
                    self.format_count_status("status-auto-clip-done", "Clip <-> Shape", count);
            }
            Ok(None) => {
                self.dialogs.open = None;
                self.status_message =
                    self.format_count_status("status-auto-clip-done", "Clip <-> Shape", 0);
            }
            Err(err) => self.record_dialog_error(err),
        }
    }

    fn handle_svg_import_apply(&mut self) {
        if self.hosted_by_app_core {
            self.forward_dialog_command("dialog/automation/svg_import", true);
            return;
        }
        if !self.flush_amend_or_error() {
            return;
        }
        let active_ev = self
            .doc
            .active_line()
            .and_then(|idx| self.doc.script().events_section()?.get_event(idx));
        let (start_cs, end_cs, style) = active_ev.map_or_else(
            || (0, 500, "Default".to_owned()),
            |ev| (ev.start().as_cs(), ev.end().as_cs(), ev.style().to_owned()),
        );
        let cfg = self.dialogs.svg_import.to_config(start_cs, end_cs, style);
        let insert_idx = self.doc.active_line().map_or_else(
            || {
                self.doc
                    .script()
                    .events_section()
                    .map_or(0, ass_core::EventsSection::event_count)
            },
            |a| a + 1,
        );
        match import_svg_to_ass_events(&self.dialogs.svg_import.svg_xml, &cfg) {
            Ok(events) if !events.is_empty() => {
                let cmds: Vec<EditCommand> = events
                    .iter()
                    .enumerate()
                    .map(|(off, ev)| EditCommand::InsertEvent {
                        index: insert_idx + off,
                        event: ev.clone(),
                    })
                    .collect();
                let count = cmds.len();
                if let Err(err) = self.doc.commit(
                    "SVG -> ASS Drawing",
                    EditCommand::Batch(cmds),
                    document::CommitType::ORDER,
                ) {
                    self.record_dialog_error(err.to_string());
                    return;
                }
                self.dialogs.svg_import.status_msg = None;
                self.sync_grid_after_structural_edit();
                self.dialogs.open = None;
                self.status_message =
                    self.format_count_status("status-auto-svg-done", "SVG Import", count);
            }
            Ok(_) => {
                let msg = self
                    .catalog
                    .get("err-svg-empty")
                    .unwrap_or("SVG contains no drawable shapes.")
                    .to_owned();
                self.record_dialog_error(msg);
            }
            Err(err) => self.record_dialog_error(err),
        }
    }

    fn flush_amend_or_error(&mut self) -> bool {
        if let Err(err) = self.doc.flush_amend() {
            self.record_dialog_error(err.to_string());
            return false;
        }
        true
    }

    fn handle_browse_svg_file(&mut self) {
        if self.hosted_by_app_core {
            self.forward_dialog_command("dialog/automation/browse_svg", false);
            return;
        }
        if self.headless_no_rfd {
            return;
        }
        let svg_title = self
            .catalog
            .get("dlg-svg-vector-filter")
            .unwrap_or("SVG Vector");
        if let Some(hook) = native_file_dialog_hook()
            && let Some(path) = hook
                .pick_files(svg_title, &[(svg_title, &["svg"])])
                .into_iter()
                .next()
        {
            match std::fs::read_to_string(&path) {
                Ok(xml) => {
                    self.dialogs.svg_import.source_path = Some(path.to_string_lossy().into_owned());
                    self.dialogs.svg_import.svg_xml = xml;
                }
                Err(err) => {
                    let path_disp = path.display().to_string();
                    let err_s = err.to_string();
                    let mut msg = String::new();
                    if !self.catalog.format_into(
                        "err-read-svg-failed",
                        &[("path", &path_disp), ("error", &err_s)],
                        &mut msg,
                    ) {
                        msg = format!("Failed to read SVG '{path_disp}': {err_s}");
                    }
                    self.record_dialog_error(msg);
                }
            }
        }
    }
}
