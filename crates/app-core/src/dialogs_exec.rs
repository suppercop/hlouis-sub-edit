//! Dialog action execution for [`crate::EditorApp`] (Shift Times, Timing Post-Processor,
//! Find & Replace, Select Lines, Resample Resolution, Script Properties, Jump To,
//! Crash Recovery, Resolution/YCbCr Mismatch, `HLouis` Select by Style, and Template Doctor
//! single-fix).

use crate::{AppError, EditorApp};
use ass_core::{AssStyle, EditCommand, EventKind};
use ass_tools::{AspectRatioMode, ResampleOptions, SearchScope, find_and_replace, shift_times};
use dialogs_model::{JumpToMode, ShiftAffectKind, ShiftModeKind};
use document::CommitType;
use script_props::{ScriptProperties, WrapStyle};
use std::collections::BTreeSet;
use style_editor::{AssColor, BorderStyle, StyleDraft, apply_style_edit};
use template_doctor::{DiagnosticTarget, lint_script};
use ui_dialogs::ActiveDialog;

/// Populates the Script Properties dialog model from the current script header.
pub(crate) fn sync_properties_from_script(app: &mut EditorApp) {
    let props = ScriptProperties::from_script(app.shell.doc.script());
    let d = &mut app.shell.dialogs.models.properties;
    d.title = props.title.unwrap_or_default();
    if props.play_res_x > 0 {
        d.play_res_x = props.play_res_x;
    }
    if props.play_res_y > 0 {
        d.play_res_y = props.play_res_y;
    }
    d.wrap_style = match props.wrap_style.unwrap_or(WrapStyle::SmartTopWider) {
        WrapStyle::SmartTopWider => 0,
        WrapStyle::EndOfLine => 1,
        WrapStyle::NoWrap => 2,
        WrapStyle::SmartBottomWider => 3,
    };
    d.scaled_border_and_shadow = props.scaled_border_and_shadow.unwrap_or(true);
    d.ycbcr_matrix = props
        .ycbcr_matrix
        .map_or_else(|| "None".to_owned(), |m| m.as_str().to_owned());
}

/// Synchronizes dialog-model state from the live script/video whenever a dialog opens.
/// Steady-state frames where `shell.dialogs.open` has not changed do a single `Option` compare
/// with zero allocations.
pub(crate) fn sync_dialog_on_open(app: &mut EditorApp) {
    let open = app.shell.dialogs.open;
    if open == app.last_open_dialog {
        return;
    }
    app.last_open_dialog = open;
    match open {
        Some(ActiveDialog::KaraokeTemplater) => {
            let mut template_count = 0usize;
            let mut code_count = 0usize;
            for ev in app.shell.doc.script().events() {
                if ev.kind() != EventKind::Comment {
                    continue;
                }
                let eff = ev.effect().trim();
                let first = eff.split_ascii_whitespace().next().unwrap_or("");
                if first.eq_ignore_ascii_case("template") || first.eq_ignore_ascii_case("mixin") {
                    template_count += 1;
                } else if first.eq_ignore_ascii_case("code") {
                    code_count += 1;
                }
            }
            app.shell.dialogs.kara_template_count = template_count;
            app.shell.dialogs.kara_code_count = code_count;
        }
        Some(ActiveDialog::JumpTo) => {
            app.shell.dialogs.models.jump_to.total_frames = app.video.frame_count();
        }
        _ => {}
    }
}

/// Executes dialog confirmation commands forwarded from `ui-shell` via `pending_commands`.
/// Returns `Ok(true)` if `cmd_id` was handled, `Ok(false)` otherwise.
#[allow(clippy::too_many_lines)]
pub(crate) fn try_run_dialog_command(app: &mut EditorApp, cmd_id: &str) -> Result<bool, AppError> {
    match cmd_id {
        "dialog/shift_times/apply" => {
            apply_shift_times_dialog(app)?;
            Ok(true)
        }
        "dialog/tpp/apply" => {
            apply_tpp_dialog(app)?;
            Ok(true)
        }
        "dialog/find/next" => {
            apply_find_next_dialog(app)?;
            Ok(true)
        }
        "dialog/find/replace_one" => {
            apply_replace_one_dialog(app)?;
            Ok(true)
        }
        "dialog/find/replace_all" => {
            apply_replace_all_dialog(app)?;
            Ok(true)
        }
        "dialog/select_lines/apply" => {
            let model = app.shell.dialogs.models.select_lines.clone();
            let opts = model
                .to_select_lines_options()
                .map_err(|e| AppError::Edit(e.to_string()))?;
            let count = app.apply_select_lines(opts)?;
            if count > 0 {
                app.shell.grid.scroll_to_active();
            }
            app.shell.status_message = if count > 0 {
                format!("Selected {count} line(s)")
            } else {
                "Select Lines: no matching lines".to_owned()
            };
            Ok(true)
        }
        "dialog/resample/apply" => {
            let opts = app
                .shell
                .dialogs
                .models
                .resample
                .to_resample_options()
                .map_err(|e| AppError::Edit(e.to_string()))?;
            let (dx, dy) = (opts.dest_x, opts.dest_y);
            app.apply_resample(&opts)?;
            app.shell.status_message = format!("Resampled script to {dx}x{dy}");
            Ok(true)
        }
        "dialog/properties/apply" => {
            let props = app
                .shell
                .dialogs
                .models
                .properties
                .to_script_properties()
                .map_err(|e| AppError::Edit(e.to_string()))?;
            let edit = props
                .build_edit(app.shell.doc.script())
                .map_err(|e| AppError::Edit(e.to_string()))?;
            if let Some(cmd) = edit.to_command() {
                app.commit_and_sync("script properties", cmd, CommitType::SCRIPT_INFO)?;
                "Updated script properties.".clone_into(&mut app.shell.status_message);
            } else {
                "Script properties unchanged.".clone_into(&mut app.shell.status_message);
            }
            Ok(true)
        }
        "dialog/jump_to/apply" => {
            apply_jump_to_dialog(app)?;
            Ok(true)
        }
        "dialog/recovery/recover" => {
            if app.recovery_candidates.is_empty() {
                return Err(AppError::Autosave(
                    "no recovery candidates available".to_owned(),
                ));
            }
            app.recover_candidate(0)?;
            Ok(true)
        }
        "dialog/recovery/discard" => {
            app.recovery_candidates.clear();
            app.shell.dialogs.recovery_files.clear();
            "Discarded crash recovery snapshots.".clone_into(&mut app.shell.status_message);
            Ok(true)
        }
        "dialog/mismatch/resample" => {
            let opts = ResampleOptions {
                dest_x: app.video.width().max(1),
                dest_y: app.video.height().max(1),
                source_override: None,
                ar_mode: AspectRatioMode::AddBorders,
                margin_left: 0,
                margin_right: 0,
                margin_top: 0,
                margin_bottom: 0,
                ycbcr_matrix: Some(app.shell.video_details.ycbcr_matrix.as_str().to_owned()),
            };
            app.apply_resample(&opts)?;
            app.shell.status_message =
                format!("Resampled script to {}x{}", opts.dest_x, opts.dest_y);
            Ok(true)
        }
        "dialog/mismatch/header_only" => {
            let mut props = ScriptProperties::from_script(app.shell.doc.script());
            props.play_res_x = app.video.width().max(1);
            props.play_res_y = app.video.height().max(1);
            props.ycbcr_matrix = Some(app.shell.video_details.ycbcr_matrix);
            let edit = props
                .build_edit(app.shell.doc.script())
                .map_err(|e| AppError::Edit(e.to_string()))?;
            if let Some(cmd) = edit.to_command() {
                app.commit_and_sync(
                    "update script header to match video",
                    cmd,
                    CommitType::SCRIPT_INFO,
                )?;
            }
            "Updated script header to match video.".clone_into(&mut app.shell.status_message);
            Ok(true)
        }
        "dialog/hlouis_select_by_style/apply" => {
            apply_hlouis_select_by_style(app);
            Ok(true)
        }
        "dialog/style_editor/apply" => {
            apply_style_editor_dialog(app)?;
            Ok(true)
        }
        _ => {
            if let Some(rest) = cmd_id.strip_prefix("dialog/template_doctor/fix_one/") {
                let idx = rest.parse::<usize>().map_err(|_| {
                    AppError::Edit(format!("invalid Template Doctor diagnostic index: {rest}"))
                })?;
                apply_template_doctor_fix_one(app, idx)?;
                return Ok(true);
            }
            Ok(false)
        }
    }
}

fn apply_shift_times_dialog(app: &mut EditorApp) -> Result<(), AppError> {
    let need_sel = matches!(
        app.shell.dialogs.models.shift_times.affect,
        ShiftAffectKind::Selected
    );
    let sel_set: BTreeSet<usize> = if need_sel {
        app.shell.doc.selection().iter().copied().collect()
    } else {
        BTreeSet::new()
    };
    let active = app.shell.doc.active_line().unwrap_or(0);
    let is_frames = matches!(
        app.shell.dialogs.models.shift_times.mode,
        ShiftModeKind::Frames
    );
    let (tc_opt, frame_times_cs): (Option<keyframes::Timecodes>, Vec<u32>) = if is_frames {
        if app.shell.playback.is_none() {
            app.shell.dialogs.open = Some(ActiveDialog::ShiftTimes);
            return Err(AppError::Edit(
                "frame-mode shift requires a loaded video".to_owned(),
            ));
        }
        let tc = app.active_video_timecodes();
        let fc = app.stage1_timeline.as_ref().map_or_else(
            || app.video.frame_count(),
            |(m, _)| u32::try_from(m.pts_ns.len()).unwrap_or(u32::MAX),
        );
        let fts = (0..fc)
            .map(|f| tc.frame_to_time_cs(f, keyframes::TimeType::Exact))
            .collect();
        (Some(tc), fts)
    } else {
        (None, Vec::new())
    };

    let opts = match app.shell.dialogs.models.shift_times.to_shift_options(
        &frame_times_cs,
        &sel_set,
        active,
    ) {
        Ok(o) => o,
        Err(e) => {
            app.shell.dialogs.open = Some(ActiveDialog::ShiftTimes);
            return Err(AppError::Edit(e.to_string()));
        }
    };
    let cmd = match shift_times(app.shell.doc.script(), opts) {
        Ok(c) => c,
        Err(e) => {
            app.shell.dialogs.open = Some(ActiveDialog::ShiftTimes);
            return Err(AppError::Edit(e.to_string()));
        }
    };

    let shifted_count = count_cmd_events(&cmd);
    if shifted_count == 0 {
        "Shift Times: no lines changed.".clone_into(&mut app.shell.status_message);
        return Ok(());
    }

    let tracked = if let Some(ref tc) = tc_opt {
        app.collect_time_edits_for_cmd(&cmd, |boundary, new_t, _| {
            let tt = match boundary {
                crate::reconcile::BoundaryKind::Start => keyframes::TimeType::Start,
                crate::reconcile::BoundaryKind::End => keyframes::TimeType::End,
            };
            crate::reconcile::TimingProvenance::FrameLocked {
                frame: tc.time_cs_to_frame(new_t.as_cs(), tt),
            }
        })
    } else {
        app.collect_time_edits_for_cmd(&cmd, |_, _, _| {
            crate::reconcile::TimingProvenance::AudioOrTyped
        })
    };
    let desc = if is_frames {
        "shift times (frames)"
    } else {
        "shift times"
    };
    app.commit_and_sync_tracked(desc, cmd, CommitType::TIMES, &tracked)?;
    let filename = app.shell.script_name.clone();
    app.shell
        .dialogs
        .models
        .shift_times
        .record_history(filename);
    app.shell.status_message = format!("Shifted {shifted_count} line(s).");
    Ok(())
}

#[inline]
fn count_cmd_events(cmd: &EditCommand) -> usize {
    match cmd {
        EditCommand::ModifyEventTimes(v) => v.len(),
        EditCommand::DeleteEvents(v) => v.len(),
        EditCommand::Batch(items) => items.iter().map(count_cmd_events).sum(),
        _ => 1,
    }
}

fn apply_tpp_dialog(app: &mut EditorApp) -> Result<(), AppError> {
    let tc = app.active_video_timecodes();
    let keyframes_cs: Vec<u32> = app
        .active_video_keyframes()
        .into_iter()
        .map(|f| tc.frame_to_time_cs(f, keyframes::TimeType::Exact))
        .collect();
    let model = app.shell.dialogs.models.tpp.clone();
    let opts = model
        .to_tpp_options(&keyframes_cs)
        .map_err(|e| AppError::Edit(e.to_string()))?;
    let rev_before = app.shell.doc.revision();
    app.apply_tpp(opts)?;
    if app.shell.doc.revision() == rev_before {
        "Timing Post-Processor: no lines changed.".clone_into(&mut app.shell.status_message);
    } else {
        "Timing Post-Processor applied.".clone_into(&mut app.shell.status_message);
    }
    Ok(())
}

fn collect_matching_indices(app: &EditorApp) -> Result<Vec<usize>, AppError> {
    let sel_set: BTreeSet<usize> = app.shell.doc.selection().iter().copied().collect();
    let mut opts = app
        .shell
        .dialogs
        .models
        .find_replace
        .to_find_replace_options(&sel_set)
        .map_err(|e| AppError::Edit(e.to_string()))?;
    // Probe with a sentinel replacement guaranteed not to equal `query` so every matched row
    // produces a ModifyEvent entry even when `query == replacement`.
    let probe = if opts.query == "\u{1}" {
        "\u{2}"
    } else {
        "\u{1}"
    };
    opts.replacement = probe;

    let filtered_scope: Option<BTreeSet<usize>> =
        app.shell
            .grid
            .model
            .visible_slice()
            .map(|vis| match opts.scope {
                SearchScope::All => vis.iter().copied().collect(),
                SearchScope::Selected(sel) => {
                    vis.iter().copied().filter(|r| sel.contains(r)).collect()
                }
            });
    if let Some(ref set) = filtered_scope {
        opts.scope = SearchScope::Selected(set);
    }

    let (cmd, count) = find_and_replace(app.shell.doc.script(), opts)
        .map_err(|e| AppError::Edit(e.to_string()))?;
    if count == 0 {
        return Ok(Vec::new());
    }
    let mut indices = Vec::new();
    collect_cmd_indices(&cmd, &mut indices);
    indices.sort_unstable();
    indices.dedup();
    Ok(indices)
}

fn collect_cmd_indices(cmd: &EditCommand, out: &mut Vec<usize>) {
    match cmd {
        EditCommand::ModifyEvent { index, .. } | EditCommand::ModifyEventText { index, .. } => {
            out.push(*index);
        }
        EditCommand::ModifyEventTimes(changes) => {
            out.extend(changes.iter().map(|c| c.index));
        }
        EditCommand::ModifyEventTime(change) => {
            out.push(change.index);
        }
        EditCommand::Batch(items) => {
            for item in items {
                collect_cmd_indices(item, out);
            }
        }
        _ => {}
    }
}

fn apply_find_next_dialog(app: &mut EditorApp) -> Result<(), AppError> {
    let matches = collect_matching_indices(app)?;
    if matches.is_empty() {
        "Find: no matches found.".clone_into(&mut app.shell.status_message);
        return Ok(());
    }
    let active = app.shell.doc.active_line();
    let target = active
        .and_then(|cur| matches.iter().copied().find(|&idx| idx > cur))
        .unwrap_or(matches[0]);
    app.select_line(target);
    app.shell.grid.scroll_to_active();
    app.shell.status_message = format!("Found match on line {}", target + 1);
    Ok(())
}

fn apply_replace_one_dialog(app: &mut EditorApp) -> Result<(), AppError> {
    let matches = collect_matching_indices(app)?;
    if matches.is_empty() {
        "Replace: no matches found.".clone_into(&mut app.shell.status_message);
        return Ok(());
    }
    let active = app.shell.doc.active_line();
    let target = if let Some(cur) = active
        && matches.binary_search(&cur).is_ok()
    {
        cur
    } else {
        active
            .and_then(|cur| matches.iter().copied().find(|&idx| idx > cur))
            .unwrap_or(matches[0])
    };
    let single = BTreeSet::from([target]);
    let model = app.shell.dialogs.models.find_replace.clone();
    let mut opts = model
        .to_find_replace_options(&single)
        .map_err(|e| AppError::Edit(e.to_string()))?;
    opts.scope = SearchScope::Selected(&single);
    let count = app.apply_find_replace(opts)?;
    if count > 0 {
        // Advance selection to the next match after `target` if one exists.
        if let Some(next_idx) = matches.iter().copied().find(|&idx| idx > target) {
            app.select_line(next_idx);
        } else {
            app.select_line(target);
        }
        app.shell.grid.scroll_to_active();
        app.shell.status_message = format!("Replaced {count} occurrence(s) on line {}", target + 1);
    } else {
        "Replace: no matches replaced.".clone_into(&mut app.shell.status_message);
    }
    Ok(())
}

fn apply_replace_all_dialog(app: &mut EditorApp) -> Result<(), AppError> {
    let model = app.shell.dialogs.models.find_replace.clone();
    let sel_set: BTreeSet<usize> = if model.selected_only {
        app.shell.doc.selection().iter().copied().collect()
    } else {
        BTreeSet::new()
    };
    let opts = model
        .to_find_replace_options(&sel_set)
        .map_err(|e| AppError::Edit(e.to_string()))?;
    let count = app.apply_find_replace(opts)?;
    app.shell.status_message = if count > 0 {
        format!("Replaced {count} occurrence(s)")
    } else {
        "Replace All: no matches found.".to_owned()
    };
    Ok(())
}

fn apply_jump_to_dialog(app: &mut EditorApp) -> Result<(), AppError> {
    let d = app.shell.dialogs.models.jump_to;
    d.validate().map_err(|e| AppError::Edit(e.to_string()))?;
    let tc = app.active_video_timecodes();
    let (target_frame, target_ms) = match d.mode {
        JumpToMode::Frame => {
            let ms = i64::from(tc.frame_to_time_cs(d.frame, keyframes::TimeType::Exact)) * 10;
            (d.frame, ms)
        }
        JumpToMode::Time => {
            let ms = d.time_ms.max(0);
            let cs = u32::try_from((ms + 5) / 10).unwrap_or(u32::MAX);
            (tc.time_cs_to_frame(cs, keyframes::TimeType::Exact), ms)
        }
    };
    app.shell.audio.video_marker_ms = Some(target_ms);
    if let Some(pb) = app.shell.playback.as_mut() {
        pb.seek_frame(target_frame);
        app.shell.status_message = format!("Jumped to frame {target_frame}");
    } else {
        "Jump To: no video loaded.".clone_into(&mut app.shell.status_message);
    }
    let matching_row = app.shell.doc.script().events().position(|ev| {
        ev.start().as_ms() <= target_ms.cast_unsigned()
            && target_ms.cast_unsigned() < ev.end().as_ms()
    });
    if let Some(row) = matching_row {
        app.transport.last_active_line = Some(row);
        app.shell.doc.set_selection(Some(row), &[row]);
        app.shell.grid.model.set_selection(Some(row), &[row]);
        app.shell.grid.scroll_to_active();
    }
    Ok(())
}

fn apply_hlouis_select_by_style(app: &mut EditorApp) {
    let selected_styles = &app.shell.dialogs.hlouis_selected_styles;
    let include_comments = app.shell.dialogs.hlouis_include_comments;
    let mut rows = Vec::new();
    for (idx, ev) in app.shell.doc.script().events().enumerate() {
        if !include_comments && ev.kind() == EventKind::Comment {
            continue;
        }
        if selected_styles.iter().any(|s| s == ev.style()) {
            rows.push(idx);
        }
    }
    if rows.is_empty() {
        "Select by Style: no matching lines.".clone_into(&mut app.shell.status_message);
    } else {
        let active = rows.first().copied();
        app.shell.doc.set_selection(active, &rows);
        app.shell.grid.model.set_selection(active, &rows);
        app.shell.grid.scroll_to_active();
        app.shell.status_message = format!("Selected {} line(s) by style", rows.len());
    }
}

fn apply_template_doctor_fix_one(app: &mut EditorApp, diag_idx: usize) -> Result<(), AppError> {
    let diag = app
        .shell
        .dialogs
        .template_diags
        .get(diag_idx)
        .cloned()
        .ok_or_else(|| {
            AppError::Edit(format!(
                "Template Doctor diagnostic index {diag_idx} out of range"
            ))
        })?;
    let fix = diag
        .fix
        .ok_or_else(|| AppError::Edit("selected diagnostic has no auto-fix".to_owned()))?;
    let ev = app
        .shell
        .doc
        .script()
        .events_section()
        .and_then(|s| s.get_event(diag.line_index))
        .ok_or_else(|| {
            AppError::Edit(format!(
                "Template Doctor line {} no longer exists",
                diag.line_index + 1
            ))
        })?;
    let before = ev.clone();
    let mut after = ev.clone();
    match fix.target {
        DiagnosticTarget::Effect => {
            let cur = after.effect();
            if fix.start > fix.end
                || fix.end > cur.len()
                || !cur.is_char_boundary(fix.start)
                || !cur.is_char_boundary(fix.end)
            {
                return Err(AppError::Edit(
                    "Template Doctor fix span is out of bounds for Effect".to_owned(),
                ));
            }
            let mut next =
                String::with_capacity(cur.len() - (fix.end - fix.start) + fix.replacement.len());
            next.push_str(&cur[..fix.start]);
            next.push_str(&fix.replacement);
            next.push_str(&cur[fix.end..]);
            after.set_effect_str(&next);
        }
        DiagnosticTarget::Text => {
            let cur = after.text();
            if fix.start > fix.end
                || fix.end > cur.len()
                || !cur.is_char_boundary(fix.start)
                || !cur.is_char_boundary(fix.end)
            {
                return Err(AppError::Edit(
                    "Template Doctor fix span is out of bounds for Text".to_owned(),
                ));
            }
            let mut next =
                String::with_capacity(cur.len() - (fix.end - fix.start) + fix.replacement.len());
            next.push_str(&cur[..fix.start]);
            next.push_str(&fix.replacement);
            next.push_str(&cur[fix.end..]);
            after.set_text_str(&next);
        }
    }
    let cmd = EditCommand::ModifyEvent {
        index: diag.line_index,
        before: Box::new(before),
        after: Box::new(after),
    };
    app.commit_and_sync("Template Doctor: apply fix", cmd, CommitType::TEXT)?;
    app.shell.dialogs.template_diags = lint_script(app.shell.doc.script());
    app.shell.status_message = format!(
        "Applied Template Doctor fix on line {}",
        diag.line_index + 1
    );
    Ok(())
}

fn style_draft_from_dialog(d: &ui_dialogs::StyleEditorDraft) -> StyleDraft {
    let color = |rgba: [u8; 4]| AssColor {
        r: rgba[0],
        g: rgba[1],
        b: rgba[2],
        alpha: rgba[3],
    };
    StyleDraft {
        name: d.name.clone(),
        fontname: d.font_name.clone(),
        fontsize: f64::from(d.font_size),
        primary_color: color(d.primary_color),
        secondary_color: color(d.secondary_color),
        outline_color: color(d.outline_color),
        back_color: color(d.shadow_color),
        bold: d.bold,
        italic: d.italic,
        underline: d.underline,
        strike_out: d.strikeout,
        scale_x: f64::from(d.scale_x),
        scale_y: f64::from(d.scale_y),
        spacing: f64::from(d.spacing),
        angle: f64::from(d.rotation),
        border_style: if d.opaque_box {
            BorderStyle::OpaqueBox
        } else {
            BorderStyle::OutlineAndShadow
        },
        outline: f64::from(d.outline),
        shadow: f64::from(d.shadow),
        alignment: d.alignment,
        margin_l: d.margin_l,
        margin_r: d.margin_r,
        margin_v: d.margin_v,
        encoding: i32::from(d.encoding),
        preview_text: d.sample_text.clone(),
    }
}

fn apply_style_editor_dialog(app: &mut EditorApp) -> Result<(), AppError> {
    let mut draft = style_draft_from_dialog(&app.shell.dialogs.style_editor);
    let script = app.shell.doc.script();
    let orig_candidate = match &app.shell.style_editor.target {
        ui_style_manager::StyleEditTarget::Script { original_name } => original_name.as_str(),
        ui_style_manager::StyleEditTarget::Storage { .. } => "",
    };
    let has_orig = !orig_candidate.is_empty()
        && script
            .styles()
            .any(|s| s.name().eq_ignore_ascii_case(orig_candidate));
    let has_draft_name = script
        .styles()
        .any(|s| s.name().eq_ignore_ascii_case(&draft.name));

    let (cmd, commit_type, label) = if has_orig || has_draft_name {
        let target_name = if has_orig {
            orig_candidate.to_owned()
        } else {
            draft.name.clone()
        };
        let propagate = !has_orig || app.shell.style_editor.propagate_rename;
        let cmd = apply_style_edit(script, &target_name, &mut draft, propagate)
            .map_err(|e| AppError::Edit(e.to_string()))?;
        let propagated_events = matches!(&cmd, EditCommand::Batch(v) if v.len() > 1);
        let ctype = if propagated_events {
            CommitType::STYLES.union(CommitType::TEXT)
        } else {
            CommitType::STYLES
        };
        (cmd, ctype, format!("Updated style '{}'", draft.name))
    } else {
        draft
            .validate_and_clamp()
            .map_err(|e| AppError::Edit(e.to_string()))?;
        let mut style = AssStyle::default();
        draft.write_into(&mut style);
        let insert_idx = script.styles().count();
        let cmd = EditCommand::InsertStyle {
            index: insert_idx,
            style: Box::new(style),
        };
        (
            cmd,
            CommitType::STYLES,
            format!("Added style '{}'", draft.name),
        )
    };
    app.commit_and_sync("apply style editor", cmd, commit_type)?;
    app.shell.status_message = label;
    Ok(())
}
