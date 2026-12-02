//! Dialog action handlers extracted from `AppShell` to keep `lib.rs` focused.

use crate::AppShell;
use ass_core::{AssEvent, AssStyle, EditCommand, EventKind, ScriptFile};
use ass_tools::{ResampleOptions, SearchField, SearchScope};
use dialogs_model::{JumpToMode, ShiftModeKind, StyleManagerAction};
use hlouis_tools::clean_whitespace;
use i18n_catalog::Locale;
use kara_templater::{EngineConfig, KaraError, KaraTemplater};
use karaskel::{TemplateKind, TextExtents, TextMetric, classify_template_effect};
use std::collections::BTreeSet;
use template_doctor::{DiagnosticTarget, fix_all_safe, lint_script};
use ui_dialogs::{ActiveDialog, DialogAction};
use ui_dialogs_extra::{
    AttachmentsAction, ChooseEncodingAction, FontsCheckAction, PasteOverAction, SortDialogAction,
    build_attach_command, build_delete_attachment_command,
};
use ui_style_manager::{StyleEditorAction, StyleEditorState, StyleManagerUiAction};

/// Fallback text-extent estimator used by [`KaraTemplater`] inside `ui-shell` when no native
/// DirectWrite metrics provider is attached (matches `app-core::FallbackTextExtents`).
struct FallbackTextExtents;

impl TextExtents for FallbackTextExtents {
    fn extents(&self, style: &AssStyle, text: &str) -> TextMetric {
        let h = style.fontsize().max(1.0);
        let w = (text.chars().count() as f64) * h * 0.55;
        TextMetric {
            width: w,
            height: h,
            descent: h * 0.2,
            ext_lead: 0.0,
        }
    }
}

/// Formats `[r, g, b, a]` as ASS `&HAABBGGRR`.
fn rgba_to_ass_colour(c: [u8; 4]) -> String {
    format!("&H{:02X}{:02X}{:02X}{:02X}", c[3], c[2], c[1], c[0])
}

/// Counts how many individual event mutations are contained in an [`EditCommand`].
fn edit_command_change_count(cmd: &EditCommand) -> usize {
    match cmd {
        EditCommand::Batch(items) => items.iter().map(edit_command_change_count).sum(),
        EditCommand::ModifyEventTimes(changes) => changes.len(),
        EditCommand::DeleteEvents(items) => items.len(),
        EditCommand::PermuteEvents(order) => usize::from(!order.is_empty()),
        _ => 1,
    }
}

/// Computes an atomic undoable [`EditCommand::Batch`] transforming `before`'s events into `after`'s.
fn diff_events_command(before: &ScriptFile, after: &ScriptFile) -> Option<EditCommand> {
    let before_evs: Vec<&AssEvent> = before
        .events_section()
        .map_or_else(Vec::new, |s| s.events().collect());
    let after_evs: Vec<&AssEvent> = after
        .events_section()
        .map_or_else(Vec::new, |s| s.events().collect());
    let common = before_evs.len().min(after_evs.len());
    let mut cmds = Vec::new();
    for i in 0..common {
        if before_evs[i] != after_evs[i] {
            cmds.push(EditCommand::ModifyEvent {
                index: i,
                before: Box::new(before_evs[i].clone()),
                after: Box::new(after_evs[i].clone()),
            });
        }
    }
    if before_evs.len() > after_evs.len() {
        let removed: Vec<(usize, AssEvent)> = (common..before_evs.len())
            .map(|i| (i, before_evs[i].clone()))
            .collect();
        cmds.push(EditCommand::DeleteEvents(removed));
    } else if after_evs.len() > before_evs.len() {
        for (i, ev) in after_evs.iter().enumerate().skip(common) {
            cmds.push(EditCommand::InsertEvent {
                index: i,
                event: (*ev).clone(),
            });
        }
    }
    if cmds.is_empty() {
        None
    } else {
        Some(EditCommand::Batch(cmds))
    }
}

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

/// Extracts all matching event indices from a `find_and_replace` `EditCommand`.
fn extract_match_indices(cmd: &EditCommand, out: &mut Vec<usize>) {
    match cmd {
        EditCommand::Batch(items) => {
            for item in items {
                extract_match_indices(item, out);
            }
        }
        EditCommand::ModifyEventText { index, .. } | EditCommand::ModifyEvent { index, .. } => {
            out.push(*index);
        }
        _ => {}
    }
}

/// Parses a `"WxH"` resolution string (e.g. `"1920x1080"` or `"1920 x 1080"`).
fn parse_resolution_pair(raw: &str) -> Option<(u32, u32)> {
    let (w_str, h_str) = raw.split_once('x').or_else(|| raw.split_once('×'))?;
    let w: u32 = w_str.trim().parse().ok()?;
    let h: u32 = h_str.trim().parse().ok()?;
    (w > 0 && h > 0).then_some((w, h))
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

    pub(crate) fn record_dialog_error(&mut self, msg: String) {
        self.status_message.clone_from(&msg);
        self.pending_error = Some(msg);
    }

    /// Selects the first subtitle event whose `[start, end)` covers `time_ms` (if any).
    fn select_line_at_time_ms(&mut self, time_ms: i64) {
        let target_cs = u32::try_from((time_ms.max(0) + 5) / 10).unwrap_or(u32::MAX);
        let found = self.doc.script().events_section().and_then(|sec| {
            sec.events()
                .enumerate()
                .find(|(_, ev)| ev.start().as_cs() <= target_cs && target_cs < ev.end().as_cs())
                .map(|(i, _)| i)
        });
        if let Some(idx) = found {
            self.doc.set_selection(Some(idx), &[idx]);
            self.grid.model.set_selection(Some(idx), &[idx]);
            self.editbox.active_line = None;
            self.grid.scroll_to_active();
        }
    }

    /// Finds all event indices matching the current Find & Replace dialog options.
    fn find_matching_indices(&self, sel: &BTreeSet<usize>) -> Result<Vec<usize>, String> {
        let mut opts = self
            .dialogs
            .models
            .find_replace
            .to_find_replace_options(sel)
            .map_err(|e| e.to_string())?;
        // Use a sentinel replacement distinct from `query` so `find_and_replace` always reports
        // every matching line even when the user's replacement equals the query.
        let sentinel = if opts.query == "\u{E000}" {
            "\u{E001}"
        } else {
            "\u{E000}"
        };
        opts.replacement = sentinel;
        let (cmd, _) =
            ass_tools::find_and_replace(self.doc.script(), opts).map_err(|e| e.to_string())?;
        let mut indices = Vec::new();
        extract_match_indices(&cmd, &mut indices);
        Ok(indices)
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
                    self.record_dialog_error(format!("Style update failed: {err}"));
                } else {
                    self.grid.sync_from_script(self.doc.script());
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
                    self.record_dialog_error(format!("Style update failed: {err}"));
                } else {
                    self.grid.sync_from_script(self.doc.script());
                    self.sync_script_style_names();
                    self.pending_error = None;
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

    fn handle_attachments_action(&mut self, att: AttachmentsAction) {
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
                    document::CommitType::ATTACHMENTS,
                ) {
                    self.record_dialog_error(format!("Attach failed: {err}"));
                } else {
                    self.pending_error = None;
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
                        document::CommitType::ATTACHMENTS,
                    ) {
                        self.record_dialog_error(format!("Delete attachment failed: {err}"));
                    } else {
                        self.pending_error = None;
                        self.status_message = format!("Deleted attachment '{filename}'");
                    }
                } else {
                    self.record_dialog_error(format!(
                        "Attachment '{filename}' not found in script."
                    ));
                }
            }
            AttachmentsAction::Close => self.dialogs.open = None,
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
        self.handle_attachments_action(att);
        match fonts {
            FontsCheckAction::None => {}
            &FontsCheckAction::JumpToLine(idx) => {
                self.doc.set_selection(Some(idx), &[idx]);
                self.grid.model.set_selection(Some(idx), &[idx]);
                self.editbox.active_line = None;
                self.grid.scroll_to_active();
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
                            self.record_dialog_error(format!("Sort failed: {err}"));
                        } else {
                            self.grid.sync_from_script(self.doc.script());
                            self.editbox.active_line = None;
                            self.pending_error = None;
                            "Sorted subtitle lines.".clone_into(&mut self.status_message);
                            self.dialogs.open = None;
                        }
                    }
                    Err(err) => self.record_dialog_error(format!("Sort failed: {err}")),
                }
            }
            SortDialogAction::Cancel => self.dialogs.open = None,
        }
    }

    fn handle_shift_times(&mut self) {
        let sel: BTreeSet<usize> = self.doc.selection().iter().copied().collect();
        let active_row = self.doc.active_line().unwrap_or(0);
        let mut frame_times_cs: Vec<u32> = Vec::new();
        if matches!(self.dialogs.models.shift_times.mode, ShiftModeKind::Frames)
            && let Some(tc) = self.loaded_timecodes.as_ref()
        {
            let count = self.loaded_video_frames.max(self.video_details.frame_count);
            if count > 0 {
                frame_times_cs.reserve(count as usize);
                for f in 0..count {
                    let ms = tc.frame_to_time_ms(f, keyframes::TimeType::Start).max(0);
                    let cs = u32::try_from((ms + 5) / 10).unwrap_or(u32::MAX);
                    frame_times_cs.push(cs);
                }
            }
        }
        let opts = match self.dialogs.models.shift_times.to_shift_options(
            &frame_times_cs,
            &sel,
            active_row,
        ) {
            Ok(o) => o,
            Err(err) => {
                self.record_dialog_error(format!("Shift Times failed: {err}"));
                return;
            }
        };
        match ass_tools::shift_times(self.doc.script(), opts) {
            Ok(cmd) => {
                let changed = edit_command_change_count(&cmd);
                if changed == 0 {
                    self.pending_error = None;
                    "Shift Times: no lines modified.".clone_into(&mut self.status_message);
                    self.dialogs.open = None;
                    return;
                }
                if let Err(err) = self
                    .doc
                    .commit("Shift Times", cmd, document::CommitType::TIMES)
                {
                    self.record_dialog_error(format!("Shift Times failed: {err}"));
                } else {
                    self.grid.sync_from_script(self.doc.script());
                    self.editbox.active_line = None;
                    self.dialogs
                        .models
                        .shift_times
                        .record_history(self.script_name.clone());
                    self.pending_error = None;
                    self.status_message = format!("Shifted {changed} line(s).");
                    self.dialogs.open = None;
                }
            }
            Err(err) => self.record_dialog_error(format!("Shift Times failed: {err}")),
        }
    }

    fn handle_tpp(&mut self) {
        let mut keyframes_cs: Vec<u32> = Vec::new();
        if !self.loaded_keyframes.is_empty()
            && let Some(tc) = self.loaded_timecodes.as_ref()
        {
            keyframes_cs.reserve(self.loaded_keyframes.len());
            for &kf in &self.loaded_keyframes {
                let ms = tc.frame_to_time_ms(kf, keyframes::TimeType::Start).max(0);
                let cs = u32::try_from((ms + 5) / 10).unwrap_or(u32::MAX);
                keyframes_cs.push(cs);
            }
        }
        let opts = match self.dialogs.models.tpp.to_tpp_options(&keyframes_cs) {
            Ok(o) => o,
            Err(err) => {
                self.record_dialog_error(format!("Timing Post-Processor failed: {err}"));
                return;
            }
        };
        let cmd = ass_tools::timing_post_process(self.doc.script(), opts);
        let changed = edit_command_change_count(&cmd);
        if changed == 0 {
            self.pending_error = None;
            "Timing Post-Processor: no lines modified.".clone_into(&mut self.status_message);
            self.dialogs.open = None;
            return;
        }
        if let Err(err) = self
            .doc
            .commit("Timing Post-Processor", cmd, document::CommitType::TIMES)
        {
            self.record_dialog_error(format!("Timing Post-Processor failed: {err}"));
        } else {
            self.grid.sync_from_script(self.doc.script());
            self.editbox.active_line = None;
            self.pending_error = None;
            self.status_message = format!("Timing Post-Processor: updated {changed} line(s).");
            self.dialogs.open = None;
        }
    }

    fn handle_find_next(&mut self) {
        let sel: BTreeSet<usize> = self.doc.selection().iter().copied().collect();
        let matches = match self.find_matching_indices(&sel) {
            Ok(m) => m,
            Err(err) => {
                self.record_dialog_error(format!("Find failed: {err}"));
                return;
            }
        };
        if matches.is_empty() {
            self.pending_error = None;
            self.status_message = format!(
                "No matches found for '{}'.",
                self.dialogs.models.find_replace.query
            );
            return;
        }
        let active = self.doc.active_line();
        let next = match active {
            Some(cur) => matches
                .iter()
                .copied()
                .find(|&idx| idx > cur)
                .unwrap_or(matches[0]),
            None => matches[0],
        };
        self.doc.set_selection(Some(next), &[next]);
        self.grid.model.set_selection(Some(next), &[next]);
        self.editbox.active_line = None;
        self.grid.scroll_to_active();
        self.pending_error = None;
        self.status_message = format!(
            "Found match on line {} ({} matching line(s)).",
            next + 1,
            matches.len()
        );
    }

    fn handle_replace_one(&mut self) {
        let sel: BTreeSet<usize> = self.doc.selection().iter().copied().collect();
        let matches = match self.find_matching_indices(&sel) {
            Ok(m) => m,
            Err(err) => {
                self.record_dialog_error(format!("Replace failed: {err}"));
                return;
            }
        };
        if matches.is_empty() {
            self.pending_error = None;
            self.status_message = format!(
                "No matches found for '{}'.",
                self.dialogs.models.find_replace.query
            );
            return;
        }
        let target = match self.doc.active_line() {
            Some(cur) if matches.binary_search(&cur).is_ok() => cur,
            Some(cur) => matches
                .iter()
                .copied()
                .find(|&idx| idx > cur)
                .unwrap_or(matches[0]),
            None => matches[0],
        };
        let mut single = BTreeSet::new();
        single.insert(target);
        let opts = match self
            .dialogs
            .models
            .find_replace
            .to_find_replace_options(&single)
        {
            Ok(mut o) => {
                o.scope = SearchScope::Selected(&single);
                o
            }
            Err(err) => {
                self.record_dialog_error(format!("Replace failed: {err}"));
                return;
            }
        };
        let commit_type = if opts.field == SearchField::Text {
            document::CommitType::TEXT
        } else {
            document::CommitType::EVERYTHING
        };
        match ass_tools::find_and_replace(self.doc.script(), opts) {
            Ok((cmd, count)) => {
                if count == 0 {
                    self.pending_error = None;
                    self.status_message =
                        format!("Line {} unchanged (replacement equals match).", target + 1);
                    return;
                }
                if let Err(err) = self.doc.commit("Replace", cmd, commit_type) {
                    self.record_dialog_error(format!("Replace failed: {err}"));
                    return;
                }
                self.grid.sync_from_script(self.doc.script());
                self.editbox.active_line = None;
                let next_focus = matches
                    .iter()
                    .copied()
                    .find(|&idx| idx > target)
                    .unwrap_or(target);
                self.doc.set_selection(Some(next_focus), &[next_focus]);
                self.grid
                    .model
                    .set_selection(Some(next_focus), &[next_focus]);
                self.grid.scroll_to_active();
                self.pending_error = None;
                self.status_message =
                    format!("Replaced {count} occurrence(s) on line {}.", target + 1);
            }
            Err(err) => self.record_dialog_error(format!("Replace failed: {err}")),
        }
    }

    fn handle_replace_all(&mut self) {
        let sel: BTreeSet<usize> = self.doc.selection().iter().copied().collect();
        let opts = match self
            .dialogs
            .models
            .find_replace
            .to_find_replace_options(&sel)
        {
            Ok(o) => o,
            Err(err) => {
                self.record_dialog_error(format!("Replace All failed: {err}"));
                return;
            }
        };
        let commit_type = if opts.field == SearchField::Text {
            document::CommitType::TEXT
        } else {
            document::CommitType::EVERYTHING
        };
        match ass_tools::find_and_replace(self.doc.script(), opts) {
            Ok((cmd, count)) => {
                if count == 0 {
                    self.pending_error = None;
                    self.status_message = format!(
                        "No matches found for '{}'.",
                        self.dialogs.models.find_replace.query
                    );
                    return;
                }
                if let Err(err) = self.doc.commit("Replace All", cmd, commit_type) {
                    self.record_dialog_error(format!("Replace All failed: {err}"));
                } else {
                    self.grid.sync_from_script(self.doc.script());
                    self.editbox.active_line = None;
                    self.pending_error = None;
                    self.status_message = format!("Replaced {count} occurrence(s).");
                }
            }
            Err(err) => self.record_dialog_error(format!("Replace All failed: {err}")),
        }
    }

    fn handle_select_lines(&mut self) {
        let opts = match self.dialogs.models.select_lines.to_select_lines_options() {
            Ok(o) => o,
            Err(err) => {
                self.record_dialog_error(format!("Select Lines failed: {err}"));
                return;
            }
        };
        let cur_sel: BTreeSet<usize> = self.doc.selection().iter().copied().collect();
        match ass_tools::select_lines(self.doc.script(), &cur_sel, opts) {
            Ok(new_sel) => {
                let vec: Vec<usize> = new_sel.into_iter().collect();
                let first = vec.first().copied();
                self.doc.set_selection(first, &vec);
                self.grid.model.set_selection(first, &vec);
                self.editbox.active_line = None;
                if first.is_some() {
                    self.grid.scroll_to_active();
                }
                self.pending_error = None;
                self.status_message = if vec.is_empty() {
                    "Select Lines: no lines matched.".to_owned()
                } else {
                    format!("Selected {} line(s).", vec.len())
                };
                self.dialogs.open = None;
            }
            Err(err) => self.record_dialog_error(format!("Select Lines failed: {err}")),
        }
    }

    fn handle_resample(&mut self) {
        let opts = match self.dialogs.models.resample.to_resample_options() {
            Ok(o) => o,
            Err(err) => {
                self.record_dialog_error(format!("Resample Resolution failed: {err}"));
                return;
            }
        };
        self.apply_resample_options(&opts);
    }

    fn apply_resample_options(&mut self, opts: &ResampleOptions) {
        match ass_tools::resample_resolution(self.doc.script(), opts) {
            Ok(cmd) => {
                if edit_command_change_count(&cmd) == 0 {
                    self.pending_error = None;
                    "Resample Resolution: script already at target resolution."
                        .clone_into(&mut self.status_message);
                    self.dialogs.open = None;
                    return;
                }
                if let Err(err) =
                    self.doc
                        .commit("Resample Resolution", cmd, document::CommitType::EVERYTHING)
                {
                    self.record_dialog_error(format!("Resample Resolution failed: {err}"));
                } else {
                    self.grid.sync_from_script(self.doc.script());
                    self.sync_script_style_names();
                    self.editbox.active_line = None;
                    self.pending_error = None;
                    self.status_message =
                        format!("Resampled script to {}x{}.", opts.dest_x, opts.dest_y);
                    self.dialogs.open = None;
                }
            }
            Err(err) => self.record_dialog_error(format!("Resample Resolution failed: {err}")),
        }
    }

    fn handle_properties(&mut self) {
        let props = match self.dialogs.models.properties.to_script_properties() {
            Ok(p) => p,
            Err(err) => {
                self.record_dialog_error(format!("Script Properties failed: {err}"));
                return;
            }
        };
        let edit = match props.build_edit(self.doc.script()) {
            Ok(e) => e,
            Err(err) => {
                self.record_dialog_error(format!("Script Properties failed: {err}"));
                return;
            }
        };
        if let Some(cmd) = edit.to_command() {
            if let Err(err) =
                self.doc
                    .commit("Script Properties", cmd, document::CommitType::SCRIPT_INFO)
            {
                self.record_dialog_error(format!("Script Properties failed: {err}"));
                return;
            }
            self.pending_error = None;
            "Updated script properties.".clone_into(&mut self.status_message);
        } else {
            self.pending_error = None;
            "Script properties unchanged.".clone_into(&mut self.status_message);
        }
        self.dialogs.open = None;
    }

    fn handle_jump_to(&mut self) {
        if let Err(err) = self.dialogs.models.jump_to.validate() {
            self.record_dialog_error(format!("Jump To failed: {err}"));
            return;
        }
        match self.dialogs.models.jump_to.mode {
            JumpToMode::Frame => {
                let target_frame = self.dialogs.models.jump_to.frame;
                if let Some(pb) = self.playback.as_mut() {
                    pb.seek_frame(target_frame);
                    let ms = pb.current_time_ms();
                    self.audio.video_marker_ms = Some(ms);
                    self.select_line_at_time_ms(ms);
                    self.pending_error = None;
                    self.status_message = format!("Jumped to frame {target_frame}.");
                    self.dialogs.open = None;
                } else if let Some(tc) = self.loaded_timecodes.as_ref() {
                    let ms = tc.frame_to_time_ms(target_frame, keyframes::TimeType::Start);
                    self.audio.video_marker_ms = Some(ms);
                    self.select_line_at_time_ms(ms);
                    self.pending_error = None;
                    self.status_message = format!("Jumped to frame {target_frame} ({ms} ms).");
                    self.dialogs.open = None;
                } else {
                    self.record_dialog_error(
                        "Jump To failed: no video or timecodes loaded to jump by frame.".to_owned(),
                    );
                }
            }
            JumpToMode::Time => {
                let target_ms = self.dialogs.models.jump_to.time_ms.max(0);
                if let Some(pb) = self.playback.as_mut() {
                    pb.seek_time_ms(target_ms);
                }
                self.audio.video_marker_ms = Some(target_ms);
                self.select_line_at_time_ms(target_ms);
                self.pending_error = None;
                self.status_message = format!("Jumped to {target_ms} ms.");
                self.dialogs.open = None;
            }
        }
    }

    fn handle_karaoke_templater(&mut self) {
        let config = EngineConfig {
            abort_on_lint_errors: self.dialogs.kara_run_doctor_first,
            ..EngineConfig::default()
        };
        let engine = KaraTemplater::new(config);
        let mut working = self.doc.script().clone();
        let metrics = FallbackTextExtents;
        match engine.apply(&mut working, &metrics) {
            Ok(report) => {
                if !self.dialogs.kara_keep_templates
                    && let Some(ev_sec) = working.events_section_mut()
                {
                    ev_sec.retain_entries(|entry| match entry {
                        ass_core::EventEntry::Event(ev) => {
                            !(ev.kind() == EventKind::Comment
                                && classify_template_effect(ev.effect()).is_some())
                        }
                        _ => true,
                    });
                }
                if let Some(cmd) = diff_events_command(self.doc.script(), &working) {
                    if let Err(err) =
                        self.doc
                            .commit("Apply Karaoke Template", cmd, document::CommitType::ORDER)
                    {
                        let msg = format!("Karaoke Templater commit failed: {err}");
                        self.dialogs.kara_last_log.clone_from(&msg);
                        self.record_dialog_error(msg);
                        return;
                    }
                    self.grid.sync_from_script(self.doc.script());
                    self.editbox.active_line = None;
                }
                let (tpl_cnt, code_cnt) = count_karaoke_templates(self.doc.script());
                self.dialogs.kara_template_count = tpl_cnt;
                self.dialogs.kara_code_count = code_cnt;
                let diag_count = report.lint_diagnostics.len();
                self.dialogs.template_diags = report.lint_diagnostics;
                let summary = if report.generated_fx_lines == 0 {
                    format!(
                        "Karaoke Templater: 0 fx lines generated (processed {} karaoke line(s), stripped {} old fx line(s), {} lint diagnostic(s)).",
                        report.processed_karaoke_lines, report.stripped_fx_lines, diag_count
                    )
                } else {
                    format!(
                        "Karaoke Templater: generated {} fx line(s) from {} karaoke line(s) (stripped {} old fx line(s), {} lint diagnostic(s)).",
                        report.generated_fx_lines,
                        report.processed_karaoke_lines,
                        report.stripped_fx_lines,
                        diag_count
                    )
                };
                self.dialogs.kara_last_log.clone_from(&summary);
                self.status_message = summary;
                self.pending_error = None;
            }
            Err(err) => {
                let msg = match err {
                    KaraError::LintErrors(count, diags) => {
                        self.dialogs.template_diags = diags;
                        format!(
                            "Karaoke Templater aborted: Template Doctor found {count} error(s)."
                        )
                    }
                    other => format!("Karaoke Templater failed: {other}"),
                };
                self.dialogs.kara_last_log.clone_from(&msg);
                self.record_dialog_error(msg);
            }
        }
    }

    fn handle_template_doctor_fix_one(&mut self, diag_idx: usize) {
        let Some(diag) = self.dialogs.template_diags.get(diag_idx).cloned() else {
            self.record_dialog_error("Template Doctor: diagnostic index out of range.".to_owned());
            return;
        };
        let Some(fix) = diag.fix else {
            self.record_dialog_error(format!(
                "Template Doctor: diagnostic [{}] has no automatic fix.",
                diag.code
            ));
            return;
        };
        let Some(ev) = self
            .doc
            .script()
            .events_section()
            .and_then(|s| s.get_event(diag.line_index))
            .cloned()
        else {
            self.record_dialog_error(format!(
                "Template Doctor: line {} no longer exists.",
                diag.line_index + 1
            ));
            return;
        };
        let field_str = match fix.target {
            DiagnosticTarget::Effect => ev.effect(),
            DiagnosticTarget::Text => ev.text(),
        };
        if fix.start > fix.end
            || fix.end > field_str.len()
            || !field_str.is_char_boundary(fix.start)
            || !field_str.is_char_boundary(fix.end)
        {
            self.record_dialog_error(format!(
                "Template Doctor: fix span {}..{} is out of bounds for line {}.",
                fix.start,
                fix.end,
                diag.line_index + 1
            ));
            return;
        }
        let mut updated =
            String::with_capacity(field_str.len() - (fix.end - fix.start) + fix.replacement.len());
        updated.push_str(&field_str[..fix.start]);
        updated.push_str(&fix.replacement);
        updated.push_str(&field_str[fix.end..]);

        let (cmd, commit_type) = match fix.target {
            DiagnosticTarget::Text => (
                EditCommand::ModifyEventText {
                    index: diag.line_index,
                    before: ev.text().to_owned(),
                    after: updated,
                },
                document::CommitType::TEXT,
            ),
            DiagnosticTarget::Effect => {
                let mut after = ev.clone();
                after.set_effect(updated);
                (
                    EditCommand::ModifyEvent {
                        index: diag.line_index,
                        before: Box::new(ev),
                        after: Box::new(after),
                    },
                    document::CommitType::EVERYTHING,
                )
            }
        };
        if let Err(err) = self.doc.commit(
            format!("Template Doctor: fix [{}]", diag.code),
            cmd,
            commit_type,
        ) {
            self.record_dialog_error(format!("Template Doctor fix failed: {err}"));
        } else {
            self.grid.sync_from_script(self.doc.script());
            self.editbox.active_line = None;
            self.dialogs.template_diags = lint_script(self.doc.script());
            self.pending_error = None;
            self.status_message = format!(
                "Template Doctor: applied fix [{}] on line {}.",
                diag.code,
                diag.line_index + 1
            );
        }
    }

    fn handle_hlouis_select_by_style(&mut self, styles: &[String], include_comments: bool) {
        let mut matched: Vec<usize> = Vec::new();
        if let Some(ev_sec) = self.doc.script().events_section() {
            for (idx, ev) in ev_sec.events().enumerate() {
                if !include_comments && ev.kind() == EventKind::Comment {
                    continue;
                }
                if styles.iter().any(|s| s == ev.style()) {
                    matched.push(idx);
                }
            }
        }
        let first = matched.first().copied();
        self.doc.set_selection(first, &matched);
        self.grid.model.set_selection(first, &matched);
        self.editbox.active_line = None;
        if first.is_some() {
            self.grid.scroll_to_active();
        }
        self.pending_error = None;
        self.status_message = if matched.is_empty() {
            "Select by Style: no lines matched.".to_owned()
        } else {
            format!("Selected {} line(s) by style.", matched.len())
        };
        self.dialogs.open = None;
    }

    fn handle_apply_fallback_style_editor(&mut self) {
        let trimmed = self.dialogs.style_editor.name.trim().to_owned();
        if trimmed.is_empty() {
            self.record_dialog_error("Style Editor failed: style name cannot be empty.".to_owned());
            return;
        }
        let existing = self.doc.script().styles_section().and_then(|sec| {
            sec.styles()
                .enumerate()
                .find(|(_, s)| s.name() == trimmed)
                .map(|(i, s)| (i, s.clone()))
        });
        let st = &self.dialogs.style_editor;
        let mut next = existing.as_ref().map_or_else(
            || {
                let mut s = AssStyle::default();
                s.set_name(trimmed.as_str());
                s
            },
            |(_, s)| s.clone(),
        );
        next.set_fontname(st.font_name.clone());
        next.set_fontsize(f64::from(st.font_size));
        next.set_bold(-i32::from(st.bold));
        next.set_italic(-i32::from(st.italic));
        next.set_underline(-i32::from(st.underline));
        next.set_strike_out(-i32::from(st.strikeout));
        next.set_primary_colour(rgba_to_ass_colour(st.primary_color));
        next.set_secondary_colour(rgba_to_ass_colour(st.secondary_color));
        next.set_outline_colour(rgba_to_ass_colour(st.outline_color));
        next.set_back_colour(rgba_to_ass_colour(st.shadow_color));
        next.set_scale_x(f64::from(st.scale_x));
        next.set_scale_y(f64::from(st.scale_y));
        next.set_spacing(f64::from(st.spacing));
        next.set_angle(f64::from(st.rotation));
        next.set_border_style(if st.opaque_box { 3 } else { 1 });
        next.set_outline(f64::from(st.outline));
        next.set_shadow(f64::from(st.shadow));
        next.set_alignment(i32::from(st.alignment));
        next.set_margin_l(st.margin_l);
        next.set_margin_r(st.margin_r);
        next.set_margin_v(st.margin_v);
        next.set_encoding(i32::from(st.encoding));

        let cmd = if let Some((idx, before)) = existing {
            EditCommand::ModifyStyle {
                index: idx,
                before: Box::new(before),
                after: Box::new(next),
            }
        } else {
            let idx = self
                .doc
                .script()
                .styles_section()
                .map_or(0, ass_core::StylesSection::style_count);
            EditCommand::InsertStyle {
                index: idx,
                style: Box::new(next),
            }
        };
        if let Err(err) = self.doc.commit(
            format!("edit style {trimmed}"),
            cmd,
            document::CommitType::STYLES,
        ) {
            self.record_dialog_error(format!("Style update failed: {err}"));
        } else {
            self.grid.sync_from_script(self.doc.script());
            self.sync_script_style_names();
            self.pending_error = None;
            self.status_message = format!("Updated style '{trimmed}'");
            self.dialogs.open = None;
        }
    }

    fn handle_mismatch_resample(&mut self) {
        let (dest_x, dest_y) = parse_resolution_pair(&self.dialogs.mismatch_video_res)
            .or_else(|| {
                (self.video_details.width > 0 && self.video_details.height > 0)
                    .then_some((self.video_details.width, self.video_details.height))
            })
            .unwrap_or((1920, 1080));
        let ycbcr = (!self.dialogs.mismatch_video_ycbcr.trim().is_empty())
            .then(|| self.dialogs.mismatch_video_ycbcr.clone());
        let mut opts = ResampleOptions::new(dest_x, dest_y);
        opts.ycbcr_matrix = ycbcr;
        self.apply_resample_options(&opts);
    }

    fn handle_mismatch_header_only(&mut self) {
        let mut cmds = Vec::new();
        let info = self.doc.script().script_info();
        if let Some((w, h)) = parse_resolution_pair(&self.dialogs.mismatch_video_res) {
            let prev_x = info.and_then(|s| s.get("PlayResX")).map(str::to_owned);
            let prev_y = info.and_then(|s| s.get("PlayResY")).map(str::to_owned);
            cmds.push(EditCommand::SetScriptInfo {
                key: "PlayResX".to_owned(),
                before: prev_x,
                after: Some(w.to_string()),
            });
            cmds.push(EditCommand::SetScriptInfo {
                key: "PlayResY".to_owned(),
                before: prev_y,
                after: Some(h.to_string()),
            });
        }
        let mat = self.dialogs.mismatch_video_ycbcr.trim();
        if !mat.is_empty() {
            let prev_m = info.and_then(|s| s.get("YCbCr Matrix")).map(str::to_owned);
            cmds.push(EditCommand::SetScriptInfo {
                key: "YCbCr Matrix".to_owned(),
                before: prev_m,
                after: Some(mat.to_owned()),
            });
        }
        if !cmds.is_empty() {
            if let Err(err) = self.doc.commit(
                "Update mismatch headers",
                EditCommand::Batch(cmds),
                document::CommitType::SCRIPT_INFO,
            ) {
                self.record_dialog_error(format!("Header update failed: {err}"));
                return;
            }
            self.pending_error = None;
            "Updated script resolution / YCbCr header.".clone_into(&mut self.status_message);
        }
        self.dialogs.open = None;
    }

    fn handle_template_doctor_fix_all_safe(&mut self) {
        let fixed = fix_all_safe(self.doc.script());
        if fixed.fixed_lines > 0 {
            if let Err(err) = self.doc.commit(
                "Template Doctor: fix all safe",
                fixed.command,
                document::CommitType::TEXT,
            ) {
                self.record_dialog_error(format!("Template Doctor fix failed: {err}"));
                return;
            }
            self.grid.sync_from_script(self.doc.script());
            self.editbox.active_line = None;
            self.dialogs.template_diags = lint_script(self.doc.script());
            self.pending_error = None;
            self.status_message = format!(
                "Template Doctor: fixed {} line(s) ({} fix(es)).",
                fixed.fixed_lines, fixed.applied_fixes
            );
        } else {
            self.pending_error = None;
            "Template Doctor: no safe auto-fixes available.".clone_into(&mut self.status_message);
        }
    }

    fn handle_hlouis_clean(&mut self, opts: hlouis_tools::CleanOptions) {
        let sel: BTreeSet<usize> = self.doc.selection().iter().copied().collect();
        let report = clean_whitespace(self.doc.script(), &sel, opts);
        if report.changed_count > 0 {
            if let Err(err) = self.doc.commit(
                "HLouis clean whitespace",
                report.command,
                document::CommitType::TEXT,
            ) {
                self.record_dialog_error(format!("Clean whitespace failed: {err}"));
                return;
            }
            self.grid.sync_from_script(self.doc.script());
            self.editbox.active_line = None;
        }
        self.pending_error = None;
        self.status_message = if self.catalog.locale() == Locale::Vi {
            report.message_vi
        } else {
            report.message_en
        };
        self.dialogs.open = None;
    }

    pub(crate) fn handle_dialog_action(&mut self, act: &DialogAction) {
        match act {
            DialogAction::Close => self.dialogs.open = None,
            DialogAction::ApplyShiftTimes => self.handle_shift_times(),
            DialogAction::ApplyTpp => self.handle_tpp(),
            DialogAction::FindNext => self.handle_find_next(),
            DialogAction::ReplaceOne => self.handle_replace_one(),
            DialogAction::ReplaceAll => self.handle_replace_all(),
            DialogAction::ApplySelectLines => self.handle_select_lines(),
            DialogAction::ApplyResample => self.handle_resample(),
            DialogAction::StyleManager(sm_act) => match sm_act {
                StyleManagerAction::Edit => {
                    if let Some(name) = self
                        .dialogs
                        .models
                        .style_manager
                        .selected_script_style
                        .clone()
                    {
                        self.style_editor.load_from_script(
                            self.doc.script(),
                            Some(name.as_str()),
                            true,
                        );
                        self.dialogs.open = Some(ActiveDialog::StyleEditor);
                    }
                }
                StyleManagerAction::ImportFromScript => {
                    self.pending_commands
                        .push("tool/styles_manager/import".to_owned());
                    "Requested style import from script.".clone_into(&mut self.status_message);
                }
                other => {
                    self.sync_script_style_names();
                    self.status_message = format!("Styles Manager: {other:?}");
                }
            },
            DialogAction::ApplyStyleEditor => self.handle_apply_fallback_style_editor(),
            DialogAction::ApplyProperties => self.handle_properties(),
            DialogAction::RunFontsCheck => {
                self.fonts_check.report = None;
                "Checking fonts...".clone_into(&mut self.status_message);
            }
            DialogAction::ApplyJumpTo => self.handle_jump_to(),
            DialogAction::SavePreferences => {
                self.theme
                    .sync_from_prefs(&self.settings.appearance, self.system_is_dark, 12 * 60);
                self.grid
                    .apply_interface_prefs(&self.settings.interface, self.doc.script());
                self.pending_error = None;
                self.dialogs.open = None;
            }
            DialogAction::ImportMkvTracks { tracks, .. } => {
                self.status_message = format!("Requested import of {} MKV track(s).", tracks.len());
                self.pending_commands.push("mkv/import".to_owned());
                self.dialogs.open = None;
            }
            DialogAction::RecoverCrashFiles => {
                self.pending_commands.push("recovery/recover".to_owned());
                "Requested crash recovery.".clone_into(&mut self.status_message);
                self.dialogs.open = None;
            }
            DialogAction::DiscardCrashFiles => {
                self.dialogs.recovery_files.clear();
                self.pending_commands.push("recovery/discard".to_owned());
                "Discarded crash recovery snapshots.".clone_into(&mut self.status_message);
                self.dialogs.open = None;
            }
            DialogAction::ResolveMismatchResample => self.handle_mismatch_resample(),
            DialogAction::ResolveMismatchHeaderOnly => self.handle_mismatch_header_only(),
            DialogAction::ResolveMismatchIgnore => {
                self.pending_error = None;
                "Kept current script resolution and matrix.".clone_into(&mut self.status_message);
                self.dialogs.open = None;
            }
            DialogAction::ApplyHlouisSelectByStyle {
                styles,
                include_comments,
            } => self.handle_hlouis_select_by_style(styles, *include_comments),
            DialogAction::ApplyHlouisClean(opts) => self.handle_hlouis_clean(*opts),
            DialogAction::RunKaraokeTemplater => self.handle_karaoke_templater(),
            DialogAction::TemplateDoctorFixOne(idx) => self.handle_template_doctor_fix_one(*idx),
            DialogAction::TemplateDoctorFixAllSafe => self.handle_template_doctor_fix_all_safe(),
            DialogAction::AudioEqChanged => {
                // Live EQ updates apply immediately while keeping the window open.
            }
        }
    }
}
