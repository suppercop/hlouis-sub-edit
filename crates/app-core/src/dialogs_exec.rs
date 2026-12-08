//! Dialog action execution for [`crate::EditorApp`] (Shift Times, Timing Post-Processor,
//! Find & Replace, Select Lines, Resample Resolution, Script Properties, Jump To,
//! Crash Recovery, Resolution/YCbCr Mismatch, `HLouis` Select by Style, and Template Doctor
//! single-fix).

use crate::media::PickKind;
use crate::{AppError, EditorApp};
use ass_core::{AssEvent, AssStyle, AssTime, EditCommand, EventKind};
use ass_tools::{
    AspectRatioMode, ResampleOptions, SearchScope, find_next_matching_event, shift_times,
};
use dialogs_model::{JumpToMode, ShiftAffectKind, ShiftModeKind};
use document::CommitType;
use edit_ops::{delete_selected, stable_sort};
use hlouis_tools::{
    apply_auto_leadin, apply_blur_and_glow, apply_clip_shape, apply_fadeworks, clean_override_tags,
    find_overlapping_lines, import_svg_to_ass_events, strip_override_tags,
};
use script_props::{ScriptProperties, WrapStyle};
use std::collections::BTreeSet;
use style_editor::{AssColor, BorderStyle, StyleDraft, apply_style_edit};
use template_doctor::{DiagnosticTarget, fix_all_safe, lint_script};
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
        Some(ActiveDialog::Resample) => {
            app.shell.sync_resample_extra_from_doc();
            let vw = app.video.width();
            let vh = app.video.height();
            if app.shell.playback.is_some() && vw > 0 && vh > 0 {
                let re = &mut app.shell.dialogs.resample_extra;
                re.video_loaded = true;
                re.video_width = vw;
                re.video_height = vh;
            }
        }
        Some(ActiveDialog::StylingAssistant) => {
            app.shell.sync_styling_assistant_from_doc(true);
        }
        Some(ActiveDialog::TranslationAssistant) => {
            app.shell.sync_translation_assistant_from_doc(true);
        }
        Some(ActiveDialog::Find | ActiveDialog::FindReplace) => {
            app.shell.dialogs.find_status_msg = None;
        }
        Some(ActiveDialog::TransformFramerate) => {
            let tc = app.active_video_timecodes();
            let vfps = if app.shell.playback.is_some() {
                if let Some((num, den)) = tc.cfr_rational() {
                    Some((num as f64) / (den.max(1) as f64))
                } else {
                    let d = (tc.frame_to_time_ms(1, keyframes::TimeType::Exact)
                        - tc.frame_to_time_ms(0, keyframes::TimeType::Exact))
                    .max(1) as f64;
                    Some(1_000.0 / d)
                }
            } else {
                None
            };
            let has_vfr = app.shell.playback.is_some() && tc.cfr_rational().is_none();
            let tf = &mut app.shell.dialogs.transform_fps;
            tf.video_fps = vfps;
            tf.has_video_vfr = has_vfr;
            if let Some(fps) = vfps
                && fps.is_finite()
                && fps > 0.0
            {
                tf.input_fps = fps;
            }
        }
        Some(ActiveDialog::FrameCheck) => {
            app.shell.dialogs.frame_check.video_loaded = app.shell.playback.is_some();
        }
        Some(ActiveDialog::FadeWorks) => {
            app.shell.dialogs.fadeworks_fps = effective_app_video_fps(app);
        }
        Some(ActiveDialog::BlurGlow) => {
            app.shell.dialogs.video_loaded =
                app.shell.playback.is_some() && app.video.width() > 0 && app.video.height() > 0;
        }
        Some(ActiveDialog::MotionTracker) => {
            crate::sign_tracker_host::sync_motion_tracker_on_open(app);
        }
        _ => {}
    }
}

/// Executes dialog confirmation commands forwarded from `ui-shell` via `pending_commands`.
/// Returns `Ok(true)` if `cmd_id` was handled, `Ok(false)` otherwise.
#[allow(clippy::too_many_lines)]
pub(crate) fn try_run_dialog_command(app: &mut EditorApp, cmd_id: &str) -> Result<bool, AppError> {
    try_run_dialog_command_with_ctx(app, cmd_id, None)
}

#[allow(clippy::too_many_lines)]
pub(crate) fn try_run_dialog_command_with_ctx(
    app: &mut EditorApp,
    cmd_id: &str,
    ctx: Option<&egui::Context>,
) -> Result<bool, AppError> {
    let _ = app.shell.doc.flush_amend();
    match cmd_id {
        "dialog/shift_times/apply" => {
            apply_shift_times_dialog(app)?;
            app.shell.dialogs.open = None;
            Ok(true)
        }
        "dialog/tpp/apply" => {
            apply_tpp_dialog(app)?;
            app.shell.dialogs.open = None;
            Ok(true)
        }
        "dialog/kanji_timer/apply" => {
            apply_kanji_timer_dialog(app)?;
            app.shell.dialogs.open = None;
            Ok(true)
        }
        "dialog/hlouis_clean/apply" => {
            let opts = app
                .shell
                .pending_hlouis_clean
                .take()
                .unwrap_or(app.shell.dialogs.hlouis_clean_opts);
            let sel_set: BTreeSet<usize> = app.shell.doc.selection().iter().copied().collect();
            let rep = hlouis_tools::clean_whitespace(app.shell.doc.script(), &sel_set, opts);
            if rep.changed_count > 0 {
                app.commit_and_sync("HLouis clean whitespace", rep.command, CommitType::TEXT)?;
            }
            app.shell.status_message = if app.shell.catalog.locale() == i18n_catalog::Locale::Vi {
                rep.message_vi
            } else {
                rep.message_en
            };
            app.shell.dialogs.open = None;
            Ok(true)
        }
        "dialog/template_doctor/fix_all_safe" => {
            let fixed = fix_all_safe(app.shell.doc.script());
            if fixed.fixed_lines > 0 {
                app.commit_and_sync(
                    "Template Doctor fix all safe",
                    fixed.command,
                    CommitType::TEXT,
                )?;
            }
            app.shell.dialogs.template_diags = lint_script(app.shell.doc.script());
            Ok(true)
        }
        "dialog/transform_framerate/apply" => {
            crate::tools_host::apply_transform_framerate_dialog(app)?;
            app.shell.dialogs.open = None;
            Ok(true)
        }
        "dialog/frame_check/run" => {
            crate::tools_host::start_background_frame_check(app, ctx.cloned());
            Ok(true)
        }
        "dialog/check_updates/run" => {
            crate::tools_host::start_background_update_check(app, ctx.cloned());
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
        "dialog/select_lines/apply" | "dialog/select_lines/apply_and_close" => {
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
            if cmd_id == "dialog/select_lines/apply_and_close" {
                app.shell.dialogs.open = None;
            }
            Ok(true)
        }
        "dialog/resample/apply" => {
            let mut opts = app
                .shell
                .dialogs
                .models
                .resample
                .to_resample_options()
                .map_err(|e| AppError::Edit(e.to_string()))?;
            let (source_ycbcr_matrix, dx, dy) = {
                let re = &app.shell.dialogs.resample_extra;
                if re.source_override_active && re.source_x > 0 && re.source_y > 0 {
                    opts.source_override = Some((re.source_x, re.source_y));
                }
                if re.manual_ar {
                    opts.ar_mode = AspectRatioMode::Manual;
                }
                (re.source_ycbcr_matrix.clone(), opts.dest_x, opts.dest_y)
            };
            app.apply_resample_with_source_matrix(&opts, Some(&source_ycbcr_matrix))?;
            app.shell.status_message = format!("Resampled script to {dx}x{dy}");
            app.shell.dialogs.open = None;
            Ok(true)
        }
        "dialog/properties/apply" => {
            let undo_before = app.shell.doc.undo_len();
            crate::file_menu::apply_extended_properties(app)?;
            if app.shell.doc.undo_len() > undo_before {
                "Updated script properties.".clone_into(&mut app.shell.status_message);
            } else {
                "Script properties unchanged.".clone_into(&mut app.shell.status_message);
            }
            app.shell.dialogs.open = None;
            Ok(true)
        }
        "dialog/jump_to/apply" => {
            apply_jump_to_dialog(app)?;
            app.shell.dialogs.open = None;
            Ok(true)
        }
        "dialog/recovery/recover" => {
            if app.recovery_candidates.is_empty() {
                return Err(AppError::Autosave(
                    "no recovery candidates available".to_owned(),
                ));
            }
            let idx = app
                .shell
                .dialogs
                .recovery_selected_idx
                .min(app.recovery_candidates.len() - 1);
            app.recover_candidate(idx)?;
            Ok(true)
        }
        "dialog/recovery/discard" => {
            let mut remaining = Vec::new();
            let mut failed = Vec::new();
            for cand in app.recovery_candidates.drain(..) {
                match std::fs::remove_file(&cand.path) {
                    Ok(()) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(err) => {
                        failed.push(format!("{}: {err}", cand.path.display()));
                        remaining.push(cand);
                    }
                }
            }
            app.recovery_candidates = remaining;
            app.sync_recovery_dialog_list();
            if failed.is_empty() {
                app.shell.dialogs.recovery_status = None;
                app.shell.dialogs.recovery_selected_idx = 0;
                app.shell.dialogs.open = None;
                "Discarded crash recovery snapshots.".clone_into(&mut app.shell.status_message);
            } else {
                let msg = format!("Failed to discard recovery file(s): {}", failed.join("; "));
                app.shell.dialogs.recovery_status = Some(msg.clone());
                app.shell.dialogs.open = Some(ui_dialogs::ActiveDialog::CrashRecovery);
                app.notify_error(msg);
            }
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
            app.shell.dialogs.open = None;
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
            app.shell.dialogs.open = None;
            Ok(true)
        }
        "dialog/hlouis_select_by_style/apply" => {
            apply_hlouis_select_by_style(app);
            app.shell.dialogs.open = None;
            Ok(true)
        }
        "dialog/sort/apply" => {
            apply_sort_dialog(app)?;
            app.shell.dialogs.open = None;
            Ok(true)
        }
        "dialog/style_editor/apply" => {
            apply_style_editor_dialog(app)?;
            Ok(true)
        }
        "dialog/styling/apply" => {
            apply_styling_assistant_style(app)?;
            Ok(true)
        }
        "dialog/styling/next" => {
            step_styling_assistant(app, 1);
            Ok(true)
        }
        "dialog/styling/prev" => {
            step_styling_assistant(app, -1);
            Ok(true)
        }
        "dialog/translation/commit" => {
            apply_translation_assistant_commit(app)?;
            Ok(true)
        }
        "dialog/translation/next" => {
            step_translation_assistant(app, 1);
            Ok(true)
        }
        "dialog/translation/prev" => {
            step_translation_assistant(app, -1);
            Ok(true)
        }
        "dialog/translation/delete" => {
            apply_translation_assistant_delete(app)?;
            Ok(true)
        }
        "automation/manager"
        | "automation/reload"
        | "automation/run_macro"
        | "automation/cancel_running"
        | "dialog/automation/add"
        | "dialog/automation/remove"
        | "dialog/automation/reload_one"
        | "dialog/automation/open_folder"
        | "dialog/automation_lua/submit"
        | "dialog/automation_lua/cancel" => crate::automation_bridge::try_run_command(app, cmd_id),
        "dialog/automation/fadeworks" => {
            apply_fadeworks_dialog(app)?;
            app.shell.dialogs.open = None;
            Ok(true)
        }
        "dialog/automation/sample_blur" => {
            crate::sign_tracker_host::estimate_blur_for_app(app)?;
            Ok(true)
        }
        "dialog/automation/blur_glow" => {
            apply_blur_glow_dialog(app)?;
            app.shell.dialogs.open = None;
            Ok(true)
        }
        "dialog/automation/run_sign_tracker" => {
            crate::sign_tracker_host::start_sign_tracker_job(app)?;
            Ok(true)
        }
        "dialog/automation/cancel_sign_tracker" => {
            crate::sign_tracker_host::cancel_sign_tracker_job(app);
            Ok(true)
        }
        "dialog/automation/tracker_region_from_selection" => {
            crate::sign_tracker_host::set_region_from_selection(app);
            Ok(true)
        }
        "dialog/automation/correct_frame_quad" => {
            crate::sign_tracker_host::correct_inspected_frame_quad(app)?;
            Ok(true)
        }
        "dialog/automation/apply_sign_track" => {
            crate::sign_tracker_host::apply_sign_track_subtitles(app)?;
            Ok(true)
        }
        "dialog/automation/copy_ae_keyframes" => {
            crate::sign_tracker_host::copy_ae_keyframes(app)?;
            Ok(true)
        }
        "dialog/automation/paste_motion" => {
            crate::sign_tracker_host::paste_motion_from_clipboard(app);
            Ok(true)
        }
        "dialog/automation/apply_motion_data" => {
            crate::sign_tracker_host::apply_motion_data_cmd(app)?;
            Ok(true)
        }
        "dialog/automation/clip_shape" => {
            apply_clip_shape_dialog(app)?;
            app.shell.dialogs.open = None;
            Ok(true)
        }
        "dialog/automation/svg_import" => {
            if let Err(err) = apply_svg_import_dialog(app) {
                let msg = err.to_string();
                app.shell.dialogs.svg_import.status_msg = Some(msg.clone());
                app.shell.status_message.clone_from(&msg);
                return Err(AppError::Edit(msg));
            }
            app.shell.dialogs.svg_import.status_msg = None;
            app.shell.dialogs.open = None;
            Ok(true)
        }
        "dialog/automation/browse_svg" => {
            browse_svg_dialog(app);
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
            if let Some(rest) = cmd_id.strip_prefix("dialog/automation/inspect_frame/") {
                let idx = rest
                    .parse::<usize>()
                    .map_err(|_| AppError::Edit(format!("invalid tracked frame index: {rest}")))?;
                crate::sign_tracker_host::inspect_tracked_frame(app, idx);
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
    let (tc_opt, frame_times_cs): (Option<keyframes::Timecodes>, std::sync::Arc<Vec<u32>>) =
        if is_frames {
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
            let fts = app.cached_video_frame_times_cs(&tc, fc);
            (Some(tc), fts)
        } else {
            (None, std::sync::Arc::new(Vec::new()))
        };

    let cmd = if is_frames && app.shell.dialogs.models.shift_times.frames == 0 {
        build_snap_to_nearest_frame_cmd(
            app.shell.doc.script(),
            &frame_times_cs,
            app.shell.dialogs.models.shift_times.target,
            app.shell.dialogs.models.shift_times.affect,
            &sel_set,
            active,
        )
    } else {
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
        match shift_times(app.shell.doc.script(), opts) {
            Ok(c) => c,
            Err(e) => {
                app.shell.dialogs.open = Some(ActiveDialog::ShiftTimes);
                return Err(AppError::Edit(e.to_string()));
            }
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
    let detail = match app.shell.dialogs.models.shift_times.affect {
        ShiftAffectKind::All => format!("{shifted_count} lines"),
        ShiftAffectKind::Selected => format!("sel {shifted_count} lines"),
        ShiftAffectKind::SelectionOnward => format!("from #{} ({shifted_count})", active + 1),
    };
    app.shell
        .dialogs
        .models
        .shift_times
        .record_history_with_detail(filename, detail);
    app.shell.status_message = format!("Shifted {shifted_count} line(s).");
    Ok(())
}

fn nearest_frame_cs(frame_times_cs: &[u32], cs: u32) -> u32 {
    if frame_times_cs.is_empty() {
        return cs;
    }
    let pos = frame_times_cs.partition_point(|&t| t < cs);
    if pos == 0 {
        frame_times_cs[0]
    } else if pos >= frame_times_cs.len() {
        frame_times_cs[frame_times_cs.len() - 1]
    } else {
        let lo = frame_times_cs[pos - 1];
        let hi = frame_times_cs[pos];
        if cs.saturating_sub(lo) <= hi.saturating_sub(cs) {
            lo
        } else {
            hi
        }
    }
}

fn build_snap_to_nearest_frame_cmd(
    script: &ass_core::ScriptFile,
    frame_times_cs: &[u32],
    target: dialogs_model::ShiftTargetKind,
    affect: ShiftAffectKind,
    selected: &BTreeSet<usize>,
    active_row: usize,
) -> EditCommand {
    let mut changes = Vec::new();
    for (idx, ev) in script.events().enumerate() {
        let include = match affect {
            ShiftAffectKind::All => true,
            ShiftAffectKind::Selected => selected.contains(&idx),
            ShiftAffectKind::SelectionOnward => idx >= active_row,
        };
        if !include {
            continue;
        }
        let s0 = ev.start().as_cs();
        let e0 = ev.end().as_cs();
        let mut s1 = if matches!(
            target,
            dialogs_model::ShiftTargetKind::Start | dialogs_model::ShiftTargetKind::Both
        ) {
            nearest_frame_cs(frame_times_cs, s0)
        } else {
            s0
        };
        let mut e1 = if matches!(
            target,
            dialogs_model::ShiftTargetKind::End | dialogs_model::ShiftTargetKind::Both
        ) {
            nearest_frame_cs(frame_times_cs, e0)
        } else {
            e0
        };
        if e1 < s1 {
            if matches!(target, dialogs_model::ShiftTargetKind::Start) {
                s1 = e1;
            } else {
                e1 = s1;
            }
        }
        if s1 != s0 || e1 != e0 {
            changes.push(ass_core::EventTimeChange {
                index: idx,
                before_start: ev.start(),
                before_end: ev.end(),
                after_start: AssTime::from_cs(s1),
                after_end: AssTime::from_cs(e1),
            });
        }
    }
    if changes.is_empty() {
        EditCommand::Batch(Vec::new())
    } else {
        EditCommand::ModifyEventTimes(changes)
    }
}

fn apply_kanji_timer_dialog(app: &mut EditorApp) -> Result<(), AppError> {
    let edits = app.shell.dialogs.kanji_timer.take_staged_edits();
    let mut cmds = Vec::with_capacity(edits.len());
    if let Some(sec) = app.shell.doc.script().events_section() {
        for edit in edits {
            if let Some(ev) = sec.get_event(edit.event_index)
                && ev.text() != edit.new_text
            {
                cmds.push(EditCommand::ModifyEventText {
                    index: edit.event_index,
                    before: ev.text().to_owned(),
                    after: edit.new_text,
                });
            }
        }
    }
    if !cmds.is_empty() {
        let count = cmds.len();
        app.commit_and_sync("kanji timer", EditCommand::Batch(cmds), CommitType::TEXT)?;
        app.shell.status_message = format!("Kanji Timer updated {count} line(s).");
    }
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
    let mut opts = model
        .to_tpp_options(&keyframes_cs)
        .map_err(|e| AppError::Edit(e.to_string()))?;
    if app.shell.dialogs.tpp_styles_none {
        opts.styles_filter = Some(&[]);
    }
    let rev_before = app.shell.doc.revision();
    let selected_only = app.shell.dialogs.tpp_selected_only;
    app.apply_tpp_selected(opts, selected_only)?;
    if app.shell.doc.revision() == rev_before {
        "Timing Post-Processor: no lines changed.".clone_into(&mut app.shell.status_message);
    } else {
        "Timing Post-Processor applied.".clone_into(&mut app.shell.status_message);
    }
    Ok(())
}

fn apply_sort_dialog(app: &mut EditorApp) -> Result<(), AppError> {
    let (key, reverse, selected_only, target_second) =
        app.shell.pending_sort_request.take().unwrap_or((
            app.shell.sort_dialog.key,
            app.shell.sort_dialog.reverse,
            app.shell.sort_dialog.selected_only,
            app.shell.sort_targets_second,
        ));
    app.shell.sort_targets_second = false;
    if target_second {
        let Some(ref mut sec) = app.second_sub else {
            return Err(AppError::Document("no second subtitle is open".to_owned()));
        };
        if sec.mode != second_sub::SecondSubMode::Editable {
            return Err(AppError::Document(
                "second subtitle is read-only (enable Editable mode first)".to_owned(),
            ));
        }
        sec.doc
            .flush_amend()
            .map_err(|e| AppError::Document(e.to_string()))?;
        let sel: Vec<usize> = sec.doc.selection().to_vec();
        let scope = selected_only.then_some(sel.as_slice());
        let cmd = stable_sort(sec.doc.script(), key, reverse, scope)
            .map_err(|e| AppError::Edit(e.to_string()))?;
        if !matches!(&cmd, EditCommand::Batch(v) if v.is_empty()) {
            let active_sid = sec.doc.active_line().and_then(|idx| {
                sec.doc
                    .script()
                    .events_section()?
                    .get_event(idx)
                    .map(AssEvent::stable_id)
            });
            let mut sel_sids = Vec::with_capacity(sel.len());
            if let Some(ev_sec) = sec.doc.script().events_section() {
                for &idx in &sel {
                    if let Some(ev) = ev_sec.get_event(idx) {
                        sel_sids.push(ev.stable_id());
                    }
                }
            }
            let wrapped = ass_core::wrap_permute_command_preserving_folds(sec.doc.script(), cmd);
            sec.commit_edit(wrapped, CommitType::ORDER, "sort second subtitle lines")
                .map_err(|e| AppError::Edit(e.to_string()))?;
            let mut new_active = None;
            let mut new_sel = Vec::with_capacity(sel_sids.len());
            if let Some(ev_sec) = sec.doc.script().events_section() {
                for (i, ev) in ev_sec.events().enumerate() {
                    let sid = ev.stable_id();
                    if active_sid == Some(sid) {
                        new_active = Some(i);
                    }
                    if sel_sids.contains(&sid) {
                        new_sel.push(i);
                    }
                }
            }
            if new_active.is_some() || !new_sel.is_empty() {
                sec.doc.set_selection_presorted(new_active, new_sel);
            }
            if crate::second_sub_bridge::video_target_is_second(app) {
                app.transport.invalidate();
            }
        }
        crate::second_sub_bridge::update_second_sub_dirty_menu_flags(app);
    } else {
        app.shell
            .doc
            .flush_amend()
            .map_err(|e| AppError::Document(e.to_string()))?;
        let sel: Vec<usize> = app.shell.doc.selection().to_vec();
        let scope = selected_only.then_some(sel.as_slice());
        let cmd = stable_sort(app.shell.doc.script(), key, reverse, scope)
            .map_err(|e| AppError::Edit(e.to_string()))?;
        app.apply_sort_preserving_folds_and_selection("sort lines", cmd, &sel)?;
    }
    app.shell.status_message = app
        .shell
        .catalog
        .get("status-sorted-lines")
        .unwrap_or("Sorted subtitle lines.")
        .to_owned();
    Ok(())
}

fn filtered_search_scope(app: &EditorApp, base_scope: SearchScope<'_>) -> Option<BTreeSet<usize>> {
    app.shell
        .grid
        .model
        .visible_slice()
        .map(|vis| match base_scope {
            SearchScope::All => vis.iter().copied().collect(),
            SearchScope::Selected(sel) => vis.iter().copied().filter(|r| sel.contains(r)).collect(),
        })
}

fn find_next_match_with_filter(
    app: &EditorApp,
    after_index: Option<usize>,
) -> Result<Option<usize>, AppError> {
    let sel_set: BTreeSet<usize> = app.shell.doc.selection().iter().copied().collect();
    let mut opts = app
        .shell
        .dialogs
        .models
        .find_replace
        .to_find_replace_options(&sel_set)
        .map_err(|e| AppError::Edit(e.to_string()))?;
    let filtered_scope = filtered_search_scope(app, opts.scope);
    if let Some(ref set) = filtered_scope {
        opts.scope = SearchScope::Selected(set);
    }
    find_next_matching_event(
        app.shell.doc.script(),
        opts,
        after_index,
        app.shell.dialogs.find_skip_comments,
    )
    .map_err(|e| AppError::Edit(e.to_string()))
}

fn apply_find_next_dialog(app: &mut EditorApp) -> Result<(), AppError> {
    let active = app.shell.doc.active_line();
    let Some(target) = find_next_match_with_filter(app, active)? else {
        let msg = app
            .shell
            .catalog
            .get("dlg-find-no-matches")
            .unwrap_or("No matches found.")
            .to_owned();
        app.shell.dialogs.find_status_msg = Some(msg.clone());
        app.shell.status_message = msg;
        return Ok(());
    };
    app.select_line(target);
    app.shell.grid.scroll_to_active();
    let line_str = (target + 1).to_string();
    let mut msg = String::new();
    if !app
        .shell
        .catalog
        .format_into("dlg-find-found-line", &[("line", &line_str)], &mut msg)
    {
        msg = format!("Found match on line {line_str}");
    }
    app.shell.dialogs.find_status_msg = Some(msg.clone());
    app.shell.status_message = msg;
    Ok(())
}

fn apply_replace_one_dialog(app: &mut EditorApp) -> Result<(), AppError> {
    let active = app.shell.doc.active_line();
    let sel_set: BTreeSet<usize> = app.shell.doc.selection().iter().copied().collect();
    let active_target = if let Some(cur) = active {
        let model = &app.shell.dialogs.models.find_replace;
        let in_selection = !model.selected_only || sel_set.contains(&cur);
        let in_visible = app
            .shell
            .grid
            .model
            .visible_slice()
            .is_none_or(|vis| vis.contains(&cur));
        if in_selection && in_visible {
            let single = BTreeSet::from([cur]);
            let mut probe_opts = model
                .to_find_replace_options(&single)
                .map_err(|e| AppError::Edit(e.to_string()))?;
            probe_opts.scope = SearchScope::Selected(&single);
            find_next_matching_event(
                app.shell.doc.script(),
                probe_opts,
                None,
                app.shell.dialogs.find_skip_comments,
            )
            .map_err(|e| AppError::Edit(e.to_string()))?
        } else {
            None
        }
    } else {
        None
    };

    let target = match active_target {
        Some(idx) => Some(idx),
        None => find_next_match_with_filter(app, active)?,
    };
    let Some(target) = target else {
        let msg = app
            .shell
            .catalog
            .get("dlg-find-no-matches")
            .unwrap_or("No matches found.")
            .to_owned();
        app.shell.dialogs.find_status_msg = Some(msg.clone());
        app.shell.status_message = msg;
        return Ok(());
    };
    let single = BTreeSet::from([target]);
    let model = app.shell.dialogs.models.find_replace.clone();
    let mut opts = model
        .to_find_replace_options(&single)
        .map_err(|e| AppError::Edit(e.to_string()))?;
    opts.scope = SearchScope::Selected(&single);
    let count = app.apply_find_replace(opts)?;
    if count > 0 {
        let next_idx = find_next_match_with_filter(app, Some(target))?
            .filter(|&idx| idx > target)
            .unwrap_or(target);
        app.select_line(next_idx);
        app.shell.grid.scroll_to_active();
        let cnt_str = count.to_string();
        let mut msg = String::new();
        if !app.shell.catalog.format_into(
            "dlg-find-replaced-count",
            &[("count", &cnt_str)],
            &mut msg,
        ) {
            msg = format!("Replaced {count} occurrence(s)");
        }
        app.shell.dialogs.find_status_msg = Some(msg.clone());
        app.shell.status_message = msg;
    } else {
        let msg = app
            .shell
            .catalog
            .get("dlg-find-no-matches")
            .unwrap_or("No matches found.")
            .to_owned();
        app.shell.dialogs.find_status_msg = Some(msg.clone());
        app.shell.status_message = msg;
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
    let msg = if count > 0 {
        let cnt_str = count.to_string();
        let mut s = String::new();
        if !app
            .shell
            .catalog
            .format_into("dlg-find-replaced-count", &[("count", &cnt_str)], &mut s)
        {
            s = format!("Replaced {count} occurrence(s)");
        }
        s
    } else {
        app.shell
            .catalog
            .get("dlg-find-no-matches")
            .unwrap_or("No matches found.")
            .to_owned()
    };
    app.shell.dialogs.find_status_msg = Some(msg.clone());
    app.shell.status_message = msg;
    Ok(())
}

fn select_row_synced(app: &mut EditorApp, row: usize) {
    app.select_line(row);
    app.shell.editbox.invalidate_cache();
    app.sync_transport_active_line_marker(Some(row));
    app.sync_audio_selection_from_active_line();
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
        app.stop_audio_only();
        app.shell.status_message = format!("Jumped to frame {target_frame}");
    } else {
        app.stop_audio_only();
        "Jump To: no video loaded.".clone_into(&mut app.shell.status_message);
    }
    let matching_row = app.shell.doc.script().events().position(|ev| {
        ev.start().as_ms() <= target_ms.cast_unsigned()
            && target_ms.cast_unsigned() < ev.end().as_ms()
    });
    if let Some(row) = matching_row {
        select_row_synced(app, row);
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

fn seek_video_to_line_if_enabled(app: &mut EditorApp, line_idx: usize, should_seek: bool) {
    if !should_seek {
        return;
    }
    if let Some(ev) = app
        .shell
        .doc
        .script()
        .events_section()
        .and_then(|s| s.get_event(line_idx))
    {
        let start_ms = i64::from(ev.start().as_cs()) * 10;
        app.shell.audio.video_marker_ms = Some(start_ms);
        if let Some(pb) = app.shell.playback.as_mut() {
            pb.seek_line_start(start_ms);
            let f = pb
                .current_frame()
                .min(app.video.frame_count().saturating_sub(1));
            app.video.seek_and_present_frame(f);
            app.transport.requested_frame = Some(f);
        }
    }
}

fn step_styling_assistant(app: &mut EditorApp, delta: isize) {
    let count = app
        .shell
        .doc
        .script()
        .events_section()
        .map_or(0, ass_core::EventsSection::event_count);
    if count > 0 {
        let cur = app.shell.doc.active_line().unwrap_or(0);
        let next = if delta >= 0 {
            cur.saturating_add(1).min(count - 1)
        } else {
            cur.saturating_sub(1)
        };
        select_row_synced(app, next);
        let do_seek = app.shell.dialogs.styling_assistant.seek_to_line;
        seek_video_to_line_if_enabled(app, next, do_seek);
    }
    app.shell.sync_styling_assistant_from_doc(true);
}

fn apply_styling_assistant_style(app: &mut EditorApp) -> Result<(), AppError> {
    let count = app
        .shell
        .doc
        .script()
        .events_section()
        .map_or(0, ass_core::EventsSection::event_count);
    if count == 0 {
        return Ok(());
    }
    let active = app.shell.doc.active_line().unwrap_or(0).min(count - 1);
    let chosen_style = app
        .shell
        .dialogs
        .styling_assistant
        .set_style_buf
        .trim()
        .to_owned();
    if !chosen_style.is_empty()
        && let Some(ev) = app
            .shell
            .doc
            .script()
            .events_section()
            .and_then(|s| s.get_event(active))
        && ev.style() != chosen_style
    {
        let before = ev.clone();
        let mut after = ev.clone();
        after.set_style(chosen_style);
        let cmd = EditCommand::ModifyEvent {
            index: active,
            before: Box::new(before),
            after: Box::new(after),
        };
        app.commit_and_sync(
            "styling assistant",
            cmd,
            CommitType::STYLES.union(CommitType::TEXT),
        )?;
    }
    let next = active.saturating_add(1).min(count - 1);
    select_row_synced(app, next);
    let do_seek = app.shell.dialogs.styling_assistant.seek_to_line;
    seek_video_to_line_if_enabled(app, next, do_seek);
    app.shell.sync_styling_assistant_from_doc(true);
    Ok(())
}

fn next_dialogue_row(script: &ass_core::ScriptFile, cur: usize, delta: isize) -> usize {
    let Some(sec) = script.events_section() else {
        return 0;
    };
    let count = sec.event_count();
    if count == 0 {
        return 0;
    }
    let cur = cur.min(count - 1);
    if delta >= 0 {
        if let Some(idx) = ((cur + 1)..count).find(|&i| {
            sec.get_event(i)
                .is_some_and(|e| e.kind() == EventKind::Dialogue)
        }) {
            return idx;
        }
        cur.saturating_add(1).min(count - 1)
    } else {
        if let Some(idx) = (0..cur).rev().find(|&i| {
            sec.get_event(i)
                .is_some_and(|e| e.kind() == EventKind::Dialogue)
        }) {
            return idx;
        }
        cur.saturating_sub(1)
    }
}

fn step_translation_assistant(app: &mut EditorApp, delta: isize) {
    let cur = app.shell.doc.active_line().unwrap_or(0);
    let next = next_dialogue_row(app.shell.doc.script(), cur, delta);
    select_row_synced(app, next);
    let preview = app.shell.dialogs.translation_assistant.enable_preview;
    seek_video_to_line_if_enabled(app, next, preview);
    app.shell.sync_translation_assistant_from_doc(true);
}

fn apply_translation_assistant_commit(app: &mut EditorApp) -> Result<(), AppError> {
    let count = app
        .shell
        .doc
        .script()
        .events_section()
        .map_or(0, ass_core::EventsSection::event_count);
    if count == 0 {
        return Ok(());
    }
    let active = app.shell.doc.active_line().unwrap_or(0).min(count - 1);
    let translation = app
        .shell
        .dialogs
        .translation_assistant
        .translation_buf
        .clone();
    if let Some(ev) = app
        .shell
        .doc
        .script()
        .events_section()
        .and_then(|s| s.get_event(active))
    {
        let raw = ev.text();
        let (lead, _) = ui_dialogs::split_leading_override_tags(raw);
        let mut new_text = String::with_capacity(lead.len() + translation.len());
        new_text.push_str(lead);
        new_text.push_str(&translation);
        if new_text != raw {
            let before = ev.clone();
            let mut after = AssEvent::clone(ev);
            after.set_text(new_text);
            let cmd = EditCommand::ModifyEvent {
                index: active,
                before: Box::new(before),
                after: Box::new(after),
            };
            app.commit_and_sync("translation assistant", cmd, CommitType::TEXT)?;
        }
    }
    let next = next_dialogue_row(app.shell.doc.script(), active, 1);
    select_row_synced(app, next);
    let preview = app.shell.dialogs.translation_assistant.enable_preview;
    seek_video_to_line_if_enabled(app, next, preview);
    app.shell.sync_translation_assistant_from_doc(true);
    Ok(())
}

fn apply_translation_assistant_delete(app: &mut EditorApp) -> Result<(), AppError> {
    let count = app
        .shell
        .doc
        .script()
        .events_section()
        .map_or(0, ass_core::EventsSection::event_count);
    if count == 0 {
        return Ok(());
    }
    let active = app.shell.doc.active_line().unwrap_or(0).min(count - 1);
    let cmd = delete_selected(app.shell.doc.script(), &[active])
        .map_err(|e| AppError::Edit(e.to_string()))?;
    app.commit_and_sync(
        "delete line (translation assistant)",
        cmd,
        CommitType::ORDER,
    )?;
    let rem = app
        .shell
        .doc
        .script()
        .events_section()
        .map_or(0, ass_core::EventsSection::event_count);
    if rem > 0 {
        let next = active.min(rem - 1);
        select_row_synced(app, next);
        let preview = app.shell.dialogs.translation_assistant.enable_preview;
        seek_video_to_line_if_enabled(app, next, preview);
    } else {
        app.shell.doc.set_selection(None, &[]);
        app.shell.grid.model.set_selection(None, &[]);
    }
    app.shell.sync_translation_assistant_from_doc(true);
    Ok(())
}

fn effective_app_video_fps(app: &EditorApp) -> f64 {
    if app.shell.playback.is_none() {
        return 24_000.0 / 1_001.0;
    }
    let tc = app.active_video_timecodes();
    if let Some((num, den)) = tc.cfr_rational() {
        (num as f64) / (den.max(1) as f64)
    } else {
        let d = (tc.frame_to_time_ms(1, keyframes::TimeType::Exact)
            - tc.frame_to_time_ms(0, keyframes::TimeType::Exact))
        .max(1) as f64;
        1_000.0 / d
    }
}

fn format_auto_count(app: &EditorApp, key: &str, prefix: &str, count: usize) -> String {
    let cnt = count.to_string();
    let mut msg = String::new();
    if !app
        .shell
        .catalog
        .format_into(key, &[("count", &cnt)], &mut msg)
    {
        msg = format!("{prefix}: {cnt} line(s)");
    }
    msg
}

pub(crate) fn execute_auto_leadin(app: &mut EditorApp) -> Result<(), AppError> {
    let count = match apply_auto_leadin(app.shell.doc.script(), app.shell.doc.selection())
        .map_err(AppError::Edit)?
    {
        Some((cmd, rep)) => {
            app.commit_and_sync("Automatic karaoke lead-in", cmd, CommitType::TEXT)?;
            rep.modified_lines
        }
        None => 0,
    };
    let msg = format_auto_count(app, "status-auto-leadin-done", "Auto Lead-in", count);
    app.notify_status(msg);
    Ok(())
}

pub(crate) fn execute_clean_tags(app: &mut EditorApp) -> Result<(), AppError> {
    let count = match clean_override_tags(app.shell.doc.script(), app.shell.doc.selection())
        .map_err(AppError::Edit)?
    {
        Some((cmd, n)) => {
            app.commit_and_sync("Clean Tags", cmd, CommitType::TEXT)?;
            n
        }
        None => 0,
    };
    let msg = format_auto_count(app, "status-auto-clean-done", "Clean Tags", count);
    app.notify_status(msg);
    Ok(())
}

pub(crate) fn execute_select_overlaps(app: &mut EditorApp) {
    let sel = find_overlapping_lines(app.shell.doc.script(), app.shell.doc.selection());
    if let Some(&first) = sel.first() {
        app.shell.doc.set_selection(Some(first), &sel);
        app.shell.grid.model.set_selection(Some(first), &sel);
        app.shell.editbox.invalidate_cache();
        let msg = format_auto_count(
            app,
            "status-auto-overlaps-found",
            "Select Overlaps",
            sel.len(),
        );
        app.notify_status(msg);
    } else {
        let msg = app
            .shell
            .catalog
            .get("status-auto-overlaps-none")
            .unwrap_or("Select Overlaps: no overlapping lines found")
            .to_owned();
        app.notify_status(msg);
    }
}

pub(crate) fn execute_strip_tags(app: &mut EditorApp) -> Result<(), AppError> {
    let count = match strip_override_tags(app.shell.doc.script(), app.shell.doc.selection())
        .map_err(AppError::Edit)?
    {
        Some((cmd, n)) => {
            app.commit_and_sync("Strip tags", cmd, CommitType::TEXT)?;
            n
        }
        None => 0,
    };
    let msg = format_auto_count(app, "status-auto-strip-done", "Strip Tags", count);
    app.notify_status(msg);
    Ok(())
}

fn apply_fadeworks_dialog(app: &mut EditorApp) -> Result<(), AppError> {
    let cfg = app.shell.dialogs.fadeworks;
    let fps = effective_app_video_fps(app);
    let count = match apply_fadeworks(app.shell.doc.script(), app.shell.doc.selection(), fps, &cfg)
        .map_err(AppError::Edit)?
    {
        Some((cmd, n)) => {
            app.commit_and_sync("FadeWorks", cmd, CommitType::TEXT)?;
            n
        }
        None => 0,
    };
    let msg = format_auto_count(app, "status-auto-fadeworks-done", "FadeWorks", count);
    app.notify_status(msg);
    Ok(())
}

fn apply_blur_glow_dialog(app: &mut EditorApp) -> Result<(), AppError> {
    let cfg = app.shell.dialogs.blur_glow;
    let count = match apply_blur_and_glow(app.shell.doc.script(), app.shell.doc.selection(), &cfg)
        .map_err(AppError::Edit)?
    {
        Some((cmd, rep)) => {
            app.commit_and_sync("Blur & Glow", cmd, CommitType::ORDER)?;
            rep.processed_lines
        }
        None => 0,
    };
    let msg = format_auto_count(app, "status-auto-blur-done", "Blur & Glow", count);
    app.notify_status(msg);
    Ok(())
}

fn apply_clip_shape_dialog(app: &mut EditorApp) -> Result<(), AppError> {
    let cfg = app.shell.dialogs.clip_shape;
    let count = match apply_clip_shape(app.shell.doc.script(), app.shell.doc.selection(), &cfg)
        .map_err(AppError::Edit)?
    {
        Some((cmd, n)) => {
            app.commit_and_sync("Clip <-> Shape", cmd, CommitType::ORDER)?;
            n
        }
        None => 0,
    };
    let msg = format_auto_count(app, "status-auto-clip-done", "Clip <-> Shape", count);
    app.notify_status(msg);
    Ok(())
}

fn apply_svg_import_dialog(app: &mut EditorApp) -> Result<(), AppError> {
    let active_ev = app
        .shell
        .doc
        .active_line()
        .and_then(|idx| app.shell.doc.script().events_section()?.get_event(idx));
    let (start_cs, end_cs, style) = active_ev.map_or_else(
        || (0, 500, "Default".to_owned()),
        |ev| (ev.start().as_cs(), ev.end().as_cs(), ev.style().to_owned()),
    );
    let cfg = app
        .shell
        .dialogs
        .svg_import
        .to_config(start_cs, end_cs, style);
    let xml = app.shell.dialogs.svg_import.svg_xml.clone();
    let events = import_svg_to_ass_events(&xml, &cfg).map_err(AppError::Edit)?;
    if events.is_empty() {
        return Err(AppError::Edit(
            "SVG contains no drawable shapes.".to_owned(),
        ));
    }
    let insert_idx = app.shell.doc.active_line().map_or_else(
        || {
            app.shell
                .doc
                .script()
                .events_section()
                .map_or(0, ass_core::EventsSection::event_count)
        },
        |a| a + 1,
    );
    let cmds: Vec<EditCommand> = events
        .iter()
        .enumerate()
        .map(|(off, ev)| EditCommand::InsertEvent {
            index: insert_idx + off,
            event: ev.clone(),
        })
        .collect();
    let count = cmds.len();
    app.commit_and_sync(
        "SVG -> ASS Drawing",
        EditCommand::Batch(cmds),
        CommitType::ORDER,
    )?;
    let msg = format_auto_count(app, "status-auto-svg-done", "SVG Import", count);
    app.notify_status(msg);
    Ok(())
}

fn browse_svg_dialog(app: &mut EditorApp) {
    let title = app
        .shell
        .catalog
        .get("dlg-auto-svg-browse")
        .unwrap_or("Browse .svg...")
        .to_owned();
    if let Some(path) = app.file_dialogs.as_mut().and_then(|d| {
        d.pick_file_with_filters(PickKind::Subtitles, &title, &[("SVG Vector", &["svg"])])
    }) && let Ok(xml) = std::fs::read_to_string(&path)
    {
        app.shell.dialogs.svg_import.source_path = Some(path.to_string_lossy().into_owned());
        app.shell.dialogs.svg_import.svg_xml = xml;
    }
}
