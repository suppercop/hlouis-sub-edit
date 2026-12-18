//! Dialog action execution for [`crate::EditorApp`] (Shift Times, Timing Post-Processor,
//! Find & Replace, Select Lines, Resample Resolution, Script Properties, Jump To,
//! Crash Recovery, Resolution/YCbCr Mismatch, `HLouis` Select by Style, and Template Doctor
//! single-fix).

use crate::media::PickKind;
use crate::{AppError, EditorApp};
use ass_core::{AssEvent, AssStyle, EditCommand, EventKind};
use ass_tools::{
    AspectRatioMode, FrameTimeBounds, ResampleOptions, SearchScope, find_next_matching_event,
    shift_times, shift_times_with_timecodes,
};
use dialogs_model::{JumpToMode, ShiftAffectKind, ShiftModeKind};
use document::CommitType;
use edit_ops::{delete_selected, stable_sort};
use hlouis_tools::{
    apply_auto_leadin, apply_blur_and_glow, apply_clip_shape, apply_fadeworks, clean_override_tags,
    find_overlapping_lines, import_svg_to_ass_events, strip_override_tags,
};
use script_props::ScriptProperties;
use std::collections::BTreeSet;
use style_editor::{AssColor, BorderStyle, StyleDraft, apply_style_edit};
use template_doctor::{DiagnosticTarget, fix_all_safe, lint_script};
use ui_dialogs::ActiveDialog;

/// Populates the Script Properties dialog model (plus extended metadata) from the current script header.
pub(crate) fn sync_properties_from_script(app: &mut EditorApp) {
    app.shell.dialogs.properties_extra.load_from_script(
        &mut app.shell.dialogs.models.properties,
        app.shell.doc.script(),
    );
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
        Some(ActiveDialog::KaraokeTemplater) => sync_karaoke_counts_on_open(app),
        Some(ActiveDialog::Properties) => sync_properties_video_info(app),
        Some(ActiveDialog::JumpTo) => {
            app.shell.dialogs.models.jump_to.total_frames = app
                .shell
                .playback
                .as_ref()
                .map_or(0, |_| app.video.frame_count());
        }
        Some(ActiveDialog::Resample) => {
            app.shell.sync_resample_extra_from_doc();
            let (vw, vh) = app.video_script_dimensions();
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
        Some(ActiveDialog::TransformFramerate) => sync_transform_fps_on_open(app),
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
        Some(ActiveDialog::FontsCheck) => sync_fonts_check_on_open(app),
        Some(ActiveDialog::OpenAutosave) => {
            if app.shell.file_menu.open_autosave.fallback_dir.is_none()
                && let Some(primary) = app.shell.file_menu.open_autosave.autosave_dir.clone()
            {
                app.shell
                    .file_menu
                    .open_autosave
                    .open_for_dirs(primary, Some(recovery::fallback_recovery_dir()));
            }
        }
        Some(ActiveDialog::Export) => {
            crate::automation_bridge::ensure_loaded(app);
            crate::automation_bridge::sync_ui_state(app);
        }
        Some(ActiveDialog::StyleEditor) => {
            app.fonts.refresh_fonts();
            app.shell.available_fonts = app.fonts.available_fonts();
            app.shell.clear_style_editor_font_refresh();
        }
        Some(ActiveDialog::StyleManager) => {
            app.fonts.refresh_fonts();
            app.shell.available_fonts = app.fonts.available_fonts();
        }
        Some(ActiveDialog::Preferences) => {
            app.fonts.refresh_fonts();
            app.shell.available_fonts = app.fonts.available_fonts();
            ui_theme::refresh_installed_system_font_families();
            app.shell.request_custom_font_sync();
        }
        _ => {}
    }
}

fn sync_fonts_check_on_open(app: &mut EditorApp) {
    app.commit_pending_editbox_time_if_needed();
    if let Err(err) = app.shell.doc.flush_amend() {
        app.notify_error(err.to_string());
    }
    if let Some(ref mut sec) = app.second_sub
        && let Err(err) = sec.doc.flush_amend()
    {
        app.notify_error(err.to_string());
    }
    app.fonts.refresh_fonts();
    app.shell.available_fonts = app.fonts.available_fonts();
    if app.shell.fonts_check.defer_start_check_to_host
        && app.shell.fonts_check.mode == ui_dialogs_extra::FontsCollectorMode::CheckOnly
        && app.shell.fonts_check.report.is_none()
        && !app.shell.fonts_check.running
        && let Err(err) = crate::file_menu::start_background_fonts_collect(app)
    {
        app.notify_error(err.to_string());
    }
}

fn sync_properties_video_info(app: &mut EditorApp) {
    let video_loaded = app.shell.has_loaded_video();
    app.shell.dialogs.properties_extra.video_loaded = video_loaded;
    if video_loaded {
        let (vw, vh) = app.video_script_dimensions();
        app.shell.dialogs.properties_extra.video_width = vw;
        app.shell.dialogs.properties_extra.video_height = vh;
        app.shell
            .video_details
            .ass_matrix_target()
            .clone_into(&mut app.shell.dialogs.properties_extra.video_ycbcr_matrix);
    } else {
        app.shell.dialogs.properties_extra.video_width = 0;
        app.shell.dialogs.properties_extra.video_height = 0;
        app.shell
            .dialogs
            .properties_extra
            .video_ycbcr_matrix
            .clear();
    }
}

fn sync_karaoke_counts_on_open(app: &mut EditorApp) {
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

fn sync_transform_fps_on_open(app: &mut EditorApp) {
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
    let has_vfr = app
        .shell
        .loaded_timecodes
        .as_ref()
        .or_else(|| {
            app.shell
                .playback
                .as_ref()
                .map(playback::PlaybackController::timecodes)
        })
        .is_some_and(|t| t.cfr_rational().is_none());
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

/// A size change alone cannot distinguish padding from cropping. Compare the same
/// display units as the resampler, not the (possibly anamorphic) `PlayRes` grid.
pub(crate) fn prompt_for_resample_mode(app: &mut EditorApp, target: &ResampleOptions) -> bool {
    let script = app.shell.doc.script();
    let props = ScriptProperties::from_script(script);
    let axis = |layout: Option<u32>, play: u32, fallback: u32| {
        layout
            .filter(|&v| v > 0)
            .unwrap_or(if play == 0 { fallback } else { play })
    };
    let width = axis(props.layout_res_x, props.play_res_x, 640);
    let height = axis(props.layout_res_y, props.play_res_y, 480);
    if u64::from(width) * u64::from(target.dest_y) == u64::from(height) * u64::from(target.dest_x) {
        return false;
    }

    // Keep the user's Tools draft intact on Cancel, Escape and title-bar close.
    let host = &mut app.shell.dialogs;
    host.snapshot_resample_on_open();
    host.models.resample = dialogs_model::ResampleDialog {
        dest_x: target.dest_x,
        dest_y: target.dest_y,
        ycbcr_matrix: target.ycbcr_matrix.clone(),
        ..dialogs_model::ResampleDialog::default()
    };
    host.resample_extra = ui_dialogs::ResampleExtraState {
        needs_aspect_choice: true,
        ..ui_dialogs::ResampleExtraState::default()
    };
    host.open = Some(ActiveDialog::Resample);
    host.reset_modal_reveal();
    app.shell.sync_resample_extra_from_doc();
    true
}

fn recovery_dir_matches(dir: &std::path::Path, candidate_parent: &std::path::Path) -> bool {
    if dir.as_os_str().is_empty() {
        return false;
    }
    if candidate_parent == dir {
        return true;
    }
    match (
        std::fs::canonicalize(candidate_parent),
        std::fs::canonicalize(dir),
    ) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

#[derive(Clone, Copy)]
enum AllowedRecoveryDir {
    Primary,
    Fallback,
}

fn allowed_recovery_dir(
    cand: &autosave::RecoveryCandidate,
    primary_dir: &std::path::Path,
    fallback_dir: &std::path::Path,
) -> Option<AllowedRecoveryDir> {
    let parent = cand.path.parent()?;
    if recovery_dir_matches(primary_dir, parent) {
        Some(AllowedRecoveryDir::Primary)
    } else if recovery_dir_matches(fallback_dir, parent) {
        Some(AllowedRecoveryDir::Fallback)
    } else {
        None
    }
}

fn is_unknown_recovery_owner(
    app: &EditorApp,
    cand: &autosave::RecoveryCandidate,
    dir: &std::path::Path,
    cache: &mut Option<Result<autosave::RecoveryLockIndex, autosave::AutosaveError>>,
) -> bool {
    let locks = cache.get_or_insert_with(|| autosave::RecoveryLockIndex::scan(dir));
    locks.as_mut().is_ok_and(|index| {
        app.recovery_candidate_owner(cand, index) == autosave::SnapshotOwner::Unknown
    }) && cand.path.is_file()
}

fn run_recovery_discard_command(app: &mut EditorApp) {
    let primary_dir = app.autosave_cfg.autosave_dir.clone();
    let fallback_dir = recovery::fallback_recovery_dir();
    let allowed_dirs = [primary_dir.as_path(), fallback_dir.as_path()];
    let mut remaining = Vec::new();
    let mut failed = Vec::new();
    let protected = app
        .shell
        .catalog
        .get("status-recovery-protected")
        .unwrap_or("Snapshot changed or ownership is not confirmed; kept on disk.");
    let candidates = std::mem::take(&mut app.recovery_candidates);
    let mut primary_locks = None;
    let mut fallback_locks = None;

    for cand in candidates {
        let Some(dir_kind) = allowed_recovery_dir(&cand, &primary_dir, &fallback_dir) else {
            failed.push(format!("{}: {protected}", cand.path.display()));
            continue;
        };
        let (cand_dir, cache) = match dir_kind {
            AllowedRecoveryDir::Primary => (primary_dir.as_path(), &mut primary_locks),
            AllowedRecoveryDir::Fallback => (fallback_dir.as_path(), &mut fallback_locks),
        };
        if is_unknown_recovery_owner(app, &cand, cand_dir, cache) {
            failed.push(format!("{}: {protected}", cand.path.display()));
            remaining.push(cand);
            continue;
        }
        let own = if cand
            .path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(autosave::is_second_sub_autosave_filename)
        {
            app.second_sub_session_lock.as_ref()
        } else {
            app.session_lock.as_ref()
        };
        match autosave::discard_snapshot_in_allowed_dirs(&cand, own, &allowed_dirs) {
            Ok(autosave::DiscardOutcome::Removed | autosave::DiscardOutcome::Missing) => {}
            Ok(autosave::DiscardOutcome::Protected) => {
                failed.push(format!("{}: {protected}", cand.path.display()));
                // If a lock was quarantined after the dialog appeared,
                // the preserved candidate remains recoverable in place.
                if autosave::RecoveryLockIndex::scan(cand_dir).is_ok_and(|mut fresh| {
                    app.recovery_candidate_owner(&cand, &mut fresh)
                        == autosave::SnapshotOwner::Unknown
                }) && cand.path.is_file()
                {
                    remaining.push(cand);
                }
            }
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
        let msg = app
            .shell
            .catalog
            .get("status-recovery-discarded")
            .unwrap_or("Discarded crash recovery snapshots.")
            .to_owned();
        app.shell.status_message = msg;
    } else {
        let joined = failed.join("; ");
        let msg = app.fmt_msg(
            "status-recovery-discarded-err",
            &[("errors", &joined)],
            &format!("Failed to discard recovery file(s): {joined}"),
        );
        app.shell.dialogs.recovery_status = Some(msg.clone());
        app.shell.dialogs.open = (!app.recovery_candidates.is_empty())
            .then_some(ui_dialogs::ActiveDialog::CrashRecovery);
        app.notify_error(msg);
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
    app.commit_pending_editbox_time_if_needed();
    let _ = app.shell.doc.flush_amend();
    if let Some(ref mut sec) = app.second_sub {
        let _ = sec.doc.flush_amend();
    }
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
            if app.shell.is_filtered_empty() {
                app.shell.notify_filter_no_visible_rows();
                app.shell.dialogs.open = None;
                return Ok(true);
            }
            let opts = app
                .shell
                .pending_hlouis_clean
                .take()
                .unwrap_or(app.shell.dialogs.hlouis_clean_opts);
            let sel_set: BTreeSet<usize> = app.shell.doc.selection().iter().copied().collect();
            let rep = hlouis_tools::clean_whitespace_in_scope(
                app.shell.doc.script(),
                &sel_set,
                opts,
                app.shell.grid.model.visible_slice(),
            );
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
                let cnt = fixed.fixed_lines.to_string();
                let msg = app.fmt_msg(
                    "status-doctor-fixed-all",
                    &[("count", &cnt)],
                    &format!(
                        "Template Doctor: applied {} safe fix(es).",
                        fixed.fixed_lines
                    ),
                );
                app.notify_status(msg);
            } else {
                app.notify_cat(
                    "status-doctor-fixed-none",
                    "Template Doctor: no safe fixes to apply.",
                );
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
                let cnt = count.to_string();
                app.fmt_msg(
                    "status-select-lines-count",
                    &[("count", &cnt)],
                    &format!("Selected {count} line(s)"),
                )
            } else {
                app.shell
                    .catalog
                    .get("status-select-lines-none")
                    .unwrap_or("Select Lines: no matching lines")
                    .to_owned()
            };
            if cmd_id == "dialog/select_lines/apply_and_close" {
                app.shell.dialogs.open = None;
            }
            Ok(true)
        }
        "dialog/resample/apply" => {
            if app.shell.dialogs.resample_extra.needs_aspect_choice {
                return Ok(true);
            }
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
            let width_s = dx.to_string();
            let height_s = dy.to_string();
            app.shell.status_message = app.fmt_msg(
                "status-resampled-script",
                &[("w", &width_s), ("h", &height_s)],
                &format!("Resampled script to {dx}x{dy}"),
            );
            app.shell.dialogs.open = None;
            Ok(true)
        }
        "dialog/properties/apply" => {
            let undo_before = app.shell.doc.undo_len();
            crate::file_menu::apply_extended_properties(app)?;
            app.shell.status_message = if app.shell.doc.undo_len() > undo_before {
                app.shell
                    .catalog
                    .get("status-properties-updated")
                    .unwrap_or("Updated script properties.")
                    .to_owned()
            } else {
                app.shell
                    .catalog
                    .get("status-properties-unchanged")
                    .unwrap_or("Script properties unchanged.")
                    .to_owned()
            };
            app.shell.dialogs.open = None;
            Ok(true)
        }
        "dialog/jump_to/apply" | "dialog/mismatch/resample" | "dialog/mismatch/header_only"
            if app.shell.playback.is_none() =>
        {
            // A stale Apply after Close Video must not change the audio marker, selection,
            // or script, or dismiss another dialog that opened in the meantime.
            if matches!(
                app.shell.dialogs.open,
                Some(ActiveDialog::JumpTo | ActiveDialog::MismatchPrompt)
            ) {
                app.shell.dialogs.open = None;
            }
            app.notify_cat("status-no-video-loaded", "No video loaded");
            Ok(true)
        }
        "dialog/jump_to/apply" => {
            apply_jump_to_dialog(app)?;
            app.shell.dialogs.open = None;
            Ok(true)
        }
        "dialog/recovery/recover" => {
            if app.recovery_candidates.is_empty() {
                let msg = app
                    .shell
                    .catalog
                    .get("err-no-recovery-candidates")
                    .unwrap_or("no recovery candidates available")
                    .to_owned();
                return Err(AppError::Autosave(msg));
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
            run_recovery_discard_command(app);
            Ok(true)
        }
        "dialog/mismatch/resample" => {
            let (vw, vh) = app.video_script_dimensions();
            let vmat = app.shell.video_details.ycbcr_matrix;
            let opts = ResampleOptions {
                dest_x: vw.max(1),
                dest_y: vh.max(1),
                source_override: None,
                ar_mode: AspectRatioMode::AddBorders,
                margin_left: 0,
                margin_right: 0,
                margin_top: 0,
                margin_bottom: 0,
                ycbcr_matrix: (vmat != script_props::YCbCrMatrix::None)
                    .then(|| vmat.as_str().to_owned()),
            };
            if prompt_for_resample_mode(app, &opts) {
                return Ok(true);
            }
            app.apply_resample(&opts)?;
            let width_s = opts.dest_x.to_string();
            let height_s = opts.dest_y.to_string();
            app.shell.status_message = app.fmt_msg(
                "status-resampled-script",
                &[("w", &width_s), ("h", &height_s)],
                &format!("Resampled script to {}x{}", opts.dest_x, opts.dest_y),
            );
            app.shell.dialogs.open = None;
            Ok(true)
        }
        "dialog/mismatch/header_only" => {
            let (vw, vh) = app.video_script_dimensions();
            let vmat = app.shell.video_details.ycbcr_matrix;
            let mut props = ScriptProperties::from_script(app.shell.doc.script());
            props.play_res_x = vw.max(1);
            props.play_res_y = vh.max(1);
            if vmat != script_props::YCbCrMatrix::None {
                props.ycbcr_matrix = Some(vmat);
            }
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
            app.shell.status_message = app
                .shell
                .catalog
                .get("status-mismatch-header-updated")
                .unwrap_or("Updated script header to match video.")
                .to_owned();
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

fn build_shift_times_command(
    app: &mut EditorApp,
    sel_set: &BTreeSet<usize>,
    active: usize,
    frame_shift: Option<(&keyframes::Timecodes, &crate::transport::FrameBoundsPair)>,
) -> Result<EditCommand, AppError> {
    let shift_res = if let Some((tc, (start_cs, end_cs))) = frame_shift {
        let opts = app
            .shell
            .dialogs
            .models
            .shift_times
            .to_shift_options(start_cs, sel_set, active)
            .map_err(|e| e.to_string());
        opts.and_then(|o| {
            let bounds = FrameTimeBounds {
                start_cs: start_cs.as_slice(),
                end_cs: end_cs.as_slice(),
            };
            shift_times_with_timecodes(app.shell.doc.script(), o, tc, Some(bounds))
                .map_err(|e| e.to_string())
        })
    } else {
        app.shell
            .dialogs
            .models
            .shift_times
            .to_shift_options(&[], sel_set, active)
            .map_err(|e| e.to_string())
            .and_then(|o| shift_times(app.shell.doc.script(), o).map_err(|e| e.to_string()))
    };
    shift_res.map_err(|msg| {
        app.shell.dialogs.open = Some(ActiveDialog::ShiftTimes);
        AppError::Edit(msg)
    })
}

fn apply_shift_times_dialog(app: &mut EditorApp) -> Result<(), AppError> {
    if app.shell.is_filtered_empty() {
        app.shell.notify_filter_no_visible_rows();
        return Ok(());
    }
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
    let (tc_opt, frame_bounds_cs) = if is_frames {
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
        let bounds = app.cached_video_frame_bounds_cs(&tc, fc);
        (Some(tc), Some(bounds))
    } else {
        (None, None)
    };

    let cmd = build_shift_times_command(
        app,
        &sel_set,
        active,
        tc_opt.as_ref().zip(frame_bounds_cs.as_ref()),
    )?;

    let shifted_count = count_cmd_events(&cmd);
    if shifted_count == 0 {
        let msg = app
            .shell
            .catalog
            .get("status-shift-none")
            .unwrap_or("Shift Times: no lines changed.")
            .to_owned();
        app.shell.status_message = msg;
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
    let cnt_s = shifted_count.to_string();
    let msg = app.fmt_msg(
        "status-shifted-lines",
        &[("count", &cnt_s)],
        &format!("Shifted {cnt_s} line(s)."),
    );
    app.notify_status(msg);
    Ok(())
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
        let cnt_s = count.to_string();
        let msg = app.fmt_msg(
            "status-kanji-timer-updated",
            &[("count", &cnt_s)],
            &format!("Kanji Timer updated {cnt_s} line(s)."),
        );
        app.notify_status(msg);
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
    if app.shell.is_filtered_empty() {
        app.shell.notify_filter_no_visible_rows();
        return Ok(());
    }
    let tc = app.active_video_timecodes();
    let keyframes_cs: Vec<u32> = app
        .active_video_keyframes()
        .into_iter()
        .map(|f| tc.frame_to_time_cs(f, keyframes::TimeType::Start))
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
        let msg = app
            .shell
            .catalog
            .get("status-tpp-none")
            .unwrap_or("Timing Post-Processor: no lines changed.")
            .to_owned();
        app.shell.status_message = msg;
    } else {
        let msg = app
            .shell
            .catalog
            .get("status-tpp-applied")
            .unwrap_or("Timing Post-Processor applied.")
            .to_owned();
        app.notify_status(msg);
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

fn find_next_match_with_filter(
    app: &EditorApp,
    after_index: Option<usize>,
) -> Result<Option<usize>, AppError> {
    let vis_opt = app.shell.grid.model.visible_slice();
    if vis_opt.is_some_and(<[usize]>::is_empty) {
        return Ok(None);
    }
    let model = &app.shell.dialogs.models.find_replace;
    let total = app
        .shell
        .doc
        .script()
        .events_section()
        .map_or(0, ass_core::EventsSection::event_count);
    let active_filter = vis_opt.filter(|vis| vis.len() < total);

    if model.selected_only {
        let sel_set: BTreeSet<usize> = match active_filter {
            Some(vis) => app
                .shell
                .doc
                .selection()
                .iter()
                .copied()
                .filter(|r| vis.binary_search(r).is_ok())
                .collect(),
            None => app.shell.doc.selection().iter().copied().collect(),
        };
        if sel_set.is_empty() {
            return Ok(None);
        }
        let mut opts = model
            .to_find_replace_options(&sel_set)
            .map_err(|e| AppError::Edit(e.to_string()))?;
        opts.scope = SearchScope::Selected(&sel_set);
        return find_next_matching_event(
            app.shell.doc.script(),
            opts,
            after_index,
            app.shell.dialogs.find_skip_comments,
        )
        .map_err(|e| AppError::Edit(e.to_string()));
    }

    let empty = BTreeSet::new();
    let opts = model
        .to_find_replace_options(&empty)
        .map_err(|e| AppError::Edit(e.to_string()))?;
    let Some(vis) = active_filter else {
        return find_next_matching_event(
            app.shell.doc.script(),
            opts,
            after_index,
            app.shell.dialogs.find_skip_comments,
        )
        .map_err(|e| AppError::Edit(e.to_string()));
    };

    // Fast path for filtered grids: probe unfiltered matches and accept the first visible row
    // without allocating a 200k-entry `BTreeSet`. Fall back to `SearchScope::Selected` only if
    // >16 consecutive hidden hits are skipped.
    let mut probe_after = after_index;
    let mut first_hit = None;
    for _ in 0..16 {
        let Some(hit) = find_next_matching_event(
            app.shell.doc.script(),
            opts,
            probe_after,
            app.shell.dialogs.find_skip_comments,
        )
        .map_err(|e| AppError::Edit(e.to_string()))?
        else {
            return Ok(None);
        };
        if vis.binary_search(&hit).is_ok() {
            return Ok(Some(hit));
        }
        match first_hit {
            Some(first) if first == hit => return Ok(None),
            None => first_hit = Some(hit),
            _ => {}
        }
        probe_after = Some(hit);
    }

    let vis_set: BTreeSet<usize> = vis.iter().copied().collect();
    let mut fallback_opts = model
        .to_find_replace_options(&vis_set)
        .map_err(|e| AppError::Edit(e.to_string()))?;
    fallback_opts.scope = SearchScope::Selected(&vis_set);
    find_next_matching_event(
        app.shell.doc.script(),
        fallback_opts,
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
    let model_selected_only = app.shell.dialogs.models.find_replace.selected_only;
    let saved_selection: Vec<usize> = if model_selected_only {
        app.shell.doc.selection().to_vec()
    } else {
        Vec::new()
    };
    let active_target = if let Some(cur) = active {
        let model = &app.shell.dialogs.models.find_replace;
        let in_selection = !model.selected_only || app.shell.doc.selection().contains(&cur);
        let in_visible = app
            .shell
            .grid
            .model
            .visible_slice()
            .is_none_or(|vis| vis.binary_search(&cur).is_ok());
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
        if model_selected_only && saved_selection.len() > 1 {
            app.shell.doc.set_selection(Some(target), &saved_selection);
        }
        let next_idx = find_next_match_with_filter(app, Some(target))?
            .filter(|&idx| idx != target)
            .unwrap_or(target);
        if model_selected_only && saved_selection.len() > 1 {
            app.shell
                .doc
                .set_selection(Some(next_idx), &saved_selection);
            app.sync_ui_from_doc();
            app.sync_transport_active_line_marker(Some(next_idx));
        } else {
            select_row_synced(app, next_idx);
        }
        app.shell.grid.scroll_to_active();
        let msg = format_replaced_count_msg(app, count);
        app.shell.dialogs.find_status_msg = Some(msg.clone());
        app.shell.status_message = msg;
    } else {
        let msg = format_replaced_count_msg(app, 0);
        app.shell.dialogs.find_status_msg = Some(msg.clone());
        app.shell.status_message = msg;
    }
    Ok(())
}

fn format_replaced_count_msg(app: &EditorApp, count: usize) -> String {
    match count {
        0 => app
            .shell
            .catalog
            .get("dlg-find-no-matches")
            .unwrap_or("No matches found.")
            .to_owned(),
        1 => app
            .shell
            .catalog
            .get("dlg-find-replaced-one")
            .unwrap_or("Replaced 1 occurrence.")
            .to_owned(),
        _ => {
            let cnt_str = count.to_string();
            let mut s = String::new();
            if !app.shell.catalog.format_into(
                "dlg-find-replaced-count",
                &[("count", &cnt_str)],
                &mut s,
            ) {
                s = format!("Replaced {count} occurrences.");
            }
            s
        }
    }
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
    let msg = format_replaced_count_msg(app, count);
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
    // Borrow the same live timeline as the preview; do not copy all indexed PTS.
    let Some(pb) = app.shell.playback.as_mut() else {
        return Err(app.no_video_error());
    };
    let tc = app
        .shell
        .loaded_timecodes
        .as_ref()
        .unwrap_or_else(|| pb.timecodes());
    let (target_frame, target_ms) = match d.mode {
        JumpToMode::Frame => {
            let ms = tc
                .frame_to_time_ms(d.frame, keyframes::TimeType::Exact)
                .max(0);
            (d.frame, ms)
        }
        JumpToMode::Time => {
            let ms = d.time_ms.max(0);
            (tc.time_ms_to_frame(ms, keyframes::TimeType::Exact), ms)
        }
    };
    pb.seek_frame(target_frame);
    let target_frame = pb.current_frame();
    let marker_ms = match d.mode {
        JumpToMode::Frame => pb.current_time_ms(),
        JumpToMode::Time => target_ms,
    };
    app.stop_audio_only();
    let f_s = target_frame.to_string();
    app.shell.status_message = app.fmt_msg(
        "status-jumped-to-frame",
        &[("frame", &f_s)],
        &format!("Jumped to frame {target_frame}"),
    );
    app.shell.set_video_marker_for_current_frame(marker_ms);
    if app.shell.video.auto_scroll_video {
        let matching_row = app
            .shell
            .doc
            .script()
            .events()
            .enumerate()
            .find(|(idx, ev)| {
                app.shell.grid.model.visible_index_of(*idx).is_some()
                    && ev.start().as_ms() <= target_ms.cast_unsigned()
                    && target_ms.cast_unsigned() < ev.end().as_ms()
            })
            .map(|(idx, _)| idx);
        if let Some(row) = matching_row {
            select_row_synced(app, row);
        }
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
    if let Some(vis) = app.shell.grid.model.visible_slice() {
        rows.retain(|r| vis.binary_search(r).is_ok());
    }
    if rows.is_empty() {
        app.shell.status_message = app
            .shell
            .catalog
            .get("status-style-select-none")
            .unwrap_or("Select by Style: no matching lines.")
            .to_owned();
    } else {
        let active = rows.first().copied();
        app.shell.doc.set_selection(active, &rows);
        app.shell.grid.model.set_selection(active, &rows);
        app.shell.grid.scroll_to_active();
        app.shell.editbox.invalidate_cache();
        app.sync_audio_selection_from_active_line();
        let cnt = rows.len().to_string();
        app.shell.status_message = app.fmt_msg(
            "status-style-selected-count",
            &[("count", &cnt)],
            &format!("Selected {} line(s) by style", rows.len()),
        );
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
    let line_s = (diag.line_index + 1).to_string();
    let msg = app.fmt_msg(
        "status-doctor-fix-applied",
        &[("line", &line_s)],
        &format!("Applied Template Doctor fix on line {line_s}"),
    );
    app.notify_status(msg);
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
    let targets_second = app.shell.second_sub_ui.style_editor_targets_second;
    let script = if targets_second {
        match app.second_sub.as_ref() {
            None => {
                let key = "err-no-second-subtitle";
                return Err(AppError::Edit(
                    app.shell.catalog.get(key).unwrap_or(key).to_owned(),
                ));
            }
            Some(sec) if sec.mode != second_sub::SecondSubMode::Editable => {
                let key = "err-second-sub-not-editable";
                return Err(AppError::Edit(
                    app.shell.catalog.get(key).unwrap_or(key).to_owned(),
                ));
            }
            Some(sec) => sec.doc.script(),
        }
    } else {
        app.shell.doc.script()
    };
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

    let (cmd, commit_type, msg) = if has_orig || has_draft_name {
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
        let msg = app.fmt_msg(
            "status-updated-style",
            &[("name", &draft.name)],
            &format!("Updated style '{}'", draft.name),
        );
        (cmd, ctype, msg)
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
        let msg = app.fmt_msg(
            "status-added-style",
            &[("name", &draft.name)],
            &format!("Added style '{}'", draft.name),
        );
        (cmd, CommitType::STYLES, msg)
    };
    if targets_second {
        if let Some(ref mut sec) = app.second_sub {
            sec.commit_edit(cmd, commit_type, "apply style editor")
                .map_err(|e| AppError::Edit(e.to_string()))?;
        }
        app.second_sub_range_sync_key = None;
        crate::second_sub_bridge::update_second_sub_dirty_menu_flags(app);
        if crate::second_sub_bridge::edit_target_is_second(app) {
            app.shell.editbox.invalidate_cache();
        }
        if crate::second_sub_bridge::video_target_is_second(app) {
            app.transport.invalidate();
        }
    } else {
        app.commit_and_sync("apply style editor", cmd, commit_type)?;
    }
    app.shell.status_message = msg;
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
        let marker_ms = if let Some(pb) = app.shell.playback.as_mut() {
            pb.seek_line_start(start_ms);
            let ms = pb.current_time_ms();
            let f = pb
                .current_frame()
                .min(app.video.frame_count().saturating_sub(1));
            app.video.seek_and_present_frame(f);
            app.transport.requested_frame = Some(f);
            ms
        } else {
            start_ms
        };
        app.shell.set_video_marker_for_current_frame(marker_ms);
    }
}

fn step_in_visible_slice(
    vis: Option<&[usize]>,
    count: usize,
    cur: usize,
    delta: isize,
) -> Option<usize> {
    if count == 0 {
        return None;
    }
    let Some(vis) = vis else {
        return Some(if delta >= 0 {
            cur.saturating_add(1).min(count - 1)
        } else {
            cur.saturating_sub(1)
        });
    };
    if vis.is_empty() {
        return None;
    }
    match vis.binary_search(&cur) {
        Ok(pos) => {
            if delta >= 0 {
                vis.get(pos + 1).copied().or_else(|| vis.last().copied())
            } else {
                pos.checked_sub(1)
                    .and_then(|p| vis.get(p).copied())
                    .or_else(|| vis.first().copied())
            }
        }
        Err(ins) => {
            if delta >= 0 {
                vis.get(ins).copied().or_else(|| vis.last().copied())
            } else {
                ins.checked_sub(1)
                    .and_then(|p| vis.get(p).copied())
                    .or_else(|| vis.first().copied())
            }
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
    let cur = app.shell.doc.active_line().unwrap_or(0);
    if let Some(next) =
        step_in_visible_slice(app.shell.grid.model.visible_slice(), count, cur, delta)
    {
        select_row_synced(app, next);
        let do_seek = app.shell.dialogs.styling_assistant.seek_to_line;
        seek_video_to_line_if_enabled(app, next, do_seek);
    }
    app.shell.sync_styling_assistant_from_doc(true);
}

fn apply_styling_assistant_style(app: &mut EditorApp) -> Result<(), AppError> {
    app.shell.dialogs.styling_assistant.error_message = None;
    if app.shell.is_filtered_empty() {
        app.shell.notify_filter_no_visible_rows();
        return Ok(());
    }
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
    if app
        .shell
        .grid
        .model
        .visible_slice()
        .is_some_and(|vis| vis.binary_search(&active).is_err())
    {
        app.shell.notify_filter_no_visible_rows();
        return Ok(());
    }
    let chosen_style = app
        .shell
        .dialogs
        .styling_assistant
        .set_style_buf
        .trim()
        .to_owned();
    if !chosen_style.is_empty() {
        let canonical_style = app
            .shell
            .doc
            .script()
            .styles()
            .find(|s| s.name() == chosen_style || s.name().eq_ignore_ascii_case(&chosen_style))
            .map(|s| s.name().to_owned());
        let Some(valid_style) = canonical_style else {
            let msg = app.fmt_msg(
                "err-styling-unknown-style",
                &[("style", &chosen_style)],
                &format!("Style '{chosen_style}' does not exist in this script."),
            );
            app.shell.dialogs.styling_assistant.error_message = Some(msg.clone());
            app.shell.status_message = msg;
            return Ok(());
        };
        if let Some(ev) = app
            .shell
            .doc
            .script()
            .events_section()
            .and_then(|s| s.get_event(active))
            && ev.style() != valid_style
        {
            let before = ev.clone();
            let mut after = ev.clone();
            after.set_style(valid_style);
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
    }
    if let Some(next) =
        step_in_visible_slice(app.shell.grid.model.visible_slice(), count, active, 1)
    {
        select_row_synced(app, next);
        let do_seek = app.shell.dialogs.styling_assistant.seek_to_line;
        seek_video_to_line_if_enabled(app, next, do_seek);
    }
    app.shell.sync_styling_assistant_from_doc(true);
    Ok(())
}

fn next_translatable_dialogue_row(
    script: &ass_core::ScriptFile,
    ta: &ui_dialogs::TranslationAssistantState,
    vis: Option<&[usize]>,
    cur: usize,
    delta: isize,
) -> Option<usize> {
    let sec = script.events_section()?;
    let count = sec.event_count();
    if count == 0 {
        return None;
    }
    let cur = cur.min(count - 1);
    let matches_row = |i: usize| {
        vis.is_none_or(|v| v.binary_search(&i).is_ok())
            && sec
                .get_event(i)
                .is_some_and(|e| e.kind() == EventKind::Dialogue && !ta.should_skip_line(e.text()))
    };
    if delta >= 0 {
        ((cur + 1)..count).find(|&i| matches_row(i))
    } else {
        (0..cur).rev().find(|&i| matches_row(i))
    }
}

fn sync_ta_row_oriented(app: &mut EditorApp, row: usize, from_end: bool, request_focus: bool) {
    let total = app
        .shell
        .doc
        .script()
        .events_section()
        .map_or(0, ass_core::EventsSection::event_count);
    let skip_ws = app.shell.settings.interface.skip_whitespace_translation;
    let raw = app
        .shell
        .doc
        .script()
        .events_section()
        .and_then(|s| s.get_event(row))
        .map(|ev| ev.text().to_owned());
    let ta = &mut app.shell.dialogs.translation_assistant;
    ta.skip_whitespace = skip_ws;
    ta.load_line_text_oriented(row, total, raw.as_deref().unwrap_or(""), from_end);
    ta.request_focus = request_focus;
}

fn step_translation_assistant(app: &mut EditorApp, delta: isize) {
    let count = app
        .shell
        .doc
        .script()
        .events_section()
        .map_or(0, ass_core::EventsSection::event_count);
    if count == 0 {
        return;
    }
    let cur = app.shell.doc.active_line().unwrap_or(0).min(count - 1);
    app.shell.dialogs.translation_assistant.skip_whitespace =
        app.shell.settings.interface.skip_whitespace_translation;
    if app.shell.dialogs.translation_assistant.total_lines != count
        || app.shell.dialogs.translation_assistant.line_index != cur
    {
        sync_ta_row_oriented(app, cur, delta < 0, true);
    }
    if app
        .shell
        .dialogs
        .translation_assistant
        .step_segment(delta >= 0)
    {
        return;
    }
    if let Some(next) = next_translatable_dialogue_row(
        app.shell.doc.script(),
        &app.shell.dialogs.translation_assistant,
        app.shell.grid.model.visible_slice(),
        cur,
        delta,
    ) {
        select_row_synced(app, next);
        let preview = app.shell.dialogs.translation_assistant.enable_preview;
        seek_video_to_line_if_enabled(app, next, preview);
        sync_ta_row_oriented(app, next, delta < 0, true);
    }
}

fn apply_translation_assistant_commit(app: &mut EditorApp) -> Result<(), AppError> {
    if app.shell.is_filtered_empty() {
        app.shell.notify_filter_no_visible_rows();
        return Ok(());
    }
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
    if app
        .shell
        .grid
        .model
        .visible_slice()
        .is_some_and(|vis| vis.binary_search(&active).is_err())
    {
        app.shell.notify_filter_no_visible_rows();
        return Ok(());
    }
    app.shell.dialogs.translation_assistant.skip_whitespace =
        app.shell.settings.interface.skip_whitespace_translation;
    if app.shell.dialogs.translation_assistant.total_lines != count
        || app.shell.dialogs.translation_assistant.line_index != active
    {
        sync_ta_row_oriented(app, active, false, true);
    }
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
        let new_text = app
            .shell
            .dialogs
            .translation_assistant
            .apply_segment_translation(raw, &translation);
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
    if app.shell.dialogs.translation_assistant.step_segment(true) {
        return Ok(());
    }
    if let Some(next) = next_translatable_dialogue_row(
        app.shell.doc.script(),
        &app.shell.dialogs.translation_assistant,
        app.shell.grid.model.visible_slice(),
        active,
        1,
    ) {
        select_row_synced(app, next);
        let preview = app.shell.dialogs.translation_assistant.enable_preview;
        seek_video_to_line_if_enabled(app, next, preview);
        sync_ta_row_oriented(app, next, false, true);
    } else {
        sync_ta_row_oriented(app, active, false, true);
    }
    Ok(())
}

fn apply_translation_assistant_delete(app: &mut EditorApp) -> Result<(), AppError> {
    if app.shell.is_filtered_empty() {
        app.shell.notify_filter_no_visible_rows();
        return Ok(());
    }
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
    if app
        .shell
        .grid
        .model
        .visible_slice()
        .is_some_and(|vis| vis.binary_search(&active).is_err())
    {
        app.shell.notify_filter_no_visible_rows();
        return Ok(());
    }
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
    let next_row = if rem == 0 {
        None
    } else if let Some(vis) = app.shell.grid.model.visible_slice() {
        if vis.is_empty() {
            None
        } else {
            let ta = &app.shell.dialogs.translation_assistant;
            let script = app.shell.doc.script();
            let is_translatable = |r: usize| {
                script
                    .events_section()
                    .and_then(|s| s.get_event(r))
                    .is_some_and(|e| {
                        e.kind() == EventKind::Dialogue && !ta.should_skip_line(e.text())
                    })
            };
            let pos = vis.partition_point(|&r| r < active);
            vis[pos..]
                .iter()
                .copied()
                .find(|&r| is_translatable(r))
                .or_else(|| {
                    vis[..pos]
                        .iter()
                        .copied()
                        .rev()
                        .find(|&r| is_translatable(r))
                })
                .or_else(|| vis.get(pos).copied())
                .or_else(|| vis.last().copied())
        }
    } else {
        Some(active.min(rem - 1))
    };
    if let Some(next) = next_row {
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
    let mut sel = find_overlapping_lines(app.shell.doc.script(), app.shell.doc.selection());
    if let Some(vis) = app.shell.grid.model.visible_slice() {
        sel.retain(|r| vis.binary_search(r).is_ok());
    }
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
    let new_sel: Vec<usize> = (insert_idx..insert_idx + count).collect();
    if let Some(&first) = new_sel.first() {
        app.shell.doc.set_selection(Some(first), &new_sel);
        app.sync_ui_from_doc();
        app.shell.grid.scroll_to_active();
    }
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
    let filter_lbl = app
        .shell
        .catalog
        .get("dlg-svg-vector-filter")
        .unwrap_or("SVG Vector")
        .to_owned();
    let Some(path) = app.file_dialogs.as_mut().and_then(|d| {
        d.pick_file_with_filters(PickKind::Subtitles, &title, &[(&filter_lbl, &["svg"])])
    }) else {
        return;
    };
    match std::fs::read_to_string(&path) {
        Ok(xml) => {
            app.shell.dialogs.svg_import.source_path = Some(path.to_string_lossy().into_owned());
            app.shell.dialogs.svg_import.svg_xml = xml;
            app.shell.dialogs.svg_import.status_msg = None;
        }
        Err(err) => {
            let path_s = path.display().to_string();
            let err_s = err.to_string();
            let msg = app.fmt_msg(
                "err-read-svg-failed",
                &[("path", &path_s), ("error", &err_s)],
                &format!("Failed to read SVG '{path_s}': {err_s}"),
            );
            app.shell.dialogs.svg_import.status_msg = Some(msg.clone());
            app.notify_error(msg);
        }
    }
}

/// Builds [`kara_templater::VideoContext`] from the active loaded video in `app`, if any.
pub(crate) fn build_kara_templater_video_ctx(
    app: &mut EditorApp,
) -> Option<kara_templater::VideoContext> {
    app.shell.playback.as_ref()?;
    let (width, height) = app.upright_video_dimensions();
    if width == 0 || height == 0 {
        return None;
    }
    let aspect_ratio_type = match app.shell.video.display.aspect_mode {
        video_geometry::AspectRatioMode::Default => 0,
        video_geometry::AspectRatioMode::Fullscreen4x3 => 1,
        video_geometry::AspectRatioMode::Widescreen16x9 => 2,
        video_geometry::AspectRatioMode::Cinematic235 => 3,
        video_geometry::AspectRatioMode::Custom(_) => 4,
    };
    let aspect_ratio = app.shell.video.display.effective_aspect();
    let tc = app.active_video_timecodes();
    let (fps_num, fps_den, frame_times_ms) = if let Some((num, den)) = tc.cfr_rational() {
        (
            u32::try_from(num).unwrap_or(24_000),
            u32::try_from(den).unwrap_or(1_001),
            Vec::new(),
        )
    } else {
        let frame_count = app.video.frame_count().max(1);
        let ms: Vec<i64> = (0..frame_count)
            .map(|f| tc.frame_to_time_ms(f, keyframes::TimeType::Exact))
            .collect();
        let (fps_num, fps_den) = kara_templater::nominal_fps_from_frame_times(&ms);
        (fps_num, fps_den, ms)
    };
    Some(kara_templater::VideoContext {
        width,
        height,
        aspect_ratio,
        aspect_ratio_type,
        fps_num,
        fps_den,
        frame_times_ms,
        keyframes: app.active_video_keyframes(),
    })
}

const KARA_TEMPLATER_TIMEOUT_SECS: u64 = 10;

/// Builds a `Send + Sync` font-byte loader resolving both attached fonts and installed style font
/// files for [`kara_templater::KaraTemplater`] (shared across sync and background runs, `Opus #47`).
pub(crate) fn build_kara_font_loader(
    target: &ass_core::ScriptFile,
    fonts: &dyn crate::media::FontProvider,
) -> kara_templater::FontFaceLoader {
    let mut attached_map: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    for name in fonts::collect_attached_fonts(target) {
        let stem = name.rsplit_once('.').map_or(name.as_str(), |(s, _)| s);
        attached_map
            .entry(stem.to_ascii_lowercase())
            .or_insert(name);
    }
    let attached_fonts_script: Option<std::sync::Arc<ass_core::ScriptFile>> =
        if attached_map.is_empty() {
            None
        } else {
            let mut fonts_only = ass_core::ScriptFile::new_default();
            fonts_only.sections = target
                .sections
                .iter()
                .filter(|s| matches!(s, ass_core::Section::Fonts(_)))
                .cloned()
                .collect();
            fonts_only.line_endings.clone_from(&target.line_endings);
            Some(std::sync::Arc::new(fonts_only))
        };
    let mut style_paths = std::collections::HashMap::new();
    let mut bucket_paths = std::collections::HashMap::new();
    let mut family_paths = std::collections::HashMap::new();
    for st in target.styles() {
        let spec = fonts::FontSpec::from_style(st);
        let fam_lower = spec.family.to_ascii_lowercase();
        if let Some(path) = fonts.font_file_with_index(&spec.family, spec.weight, spec.italic) {
            let bold = spec.weight >= 700;
            style_paths
                .entry((fam_lower.clone(), spec.weight, spec.italic))
                .or_insert_with(|| path.clone());
            bucket_paths
                .entry((fam_lower.clone(), bold, spec.italic))
                .or_insert_with(|| path.clone());
            family_paths.entry(fam_lower).or_insert(path);
        }
    }
    // One lazy read per installed file per job, even when a TTC serves several faces.
    let files = std::sync::Mutex::new(std::collections::HashMap::new());
    std::sync::Arc::new(move |fam_lower: &str, weight: u16, italic: bool| {
        if let Some(att_name) = attached_map.get(fam_lower)
            && let Some(ref fscript) = attached_fonts_script
            && let Ok(bytes) = ui_dialogs_extra::extract_attachment_bytes(
                fscript,
                ui_dialogs_extra::AttachmentKind::Font,
                att_name,
            )
        {
            return Some((std::sync::Arc::new(bytes), 0));
        }
        let fam_key = fam_lower.to_owned();
        let bold = weight >= 700;
        let (path, index) = style_paths
            .get(&(fam_key.clone(), weight, italic))
            .or_else(|| bucket_paths.get(&(fam_key, bold, italic)))
            .or_else(|| family_paths.get(fam_lower))?;
        let mut files = files.lock().ok()?;
        let bytes = files
            .entry(path.clone())
            // An unavailable file must fall through to the Yutils system fallback.
            .or_insert_with(|| std::fs::read(path).ok().map(std::sync::Arc::new));
        Some((bytes.clone()?, *index))
    })
}

/// Executes Karaoke Templater with a prebuilt [`kara_templater::FontFaceLoader`], cooperative
/// external `cancel` signal, and in-hook `timeout` (zero extra watchdog thread, `Opus #47`).
pub(crate) fn run_karaoke_templater_prepared(
    target: &mut ass_core::ScriptFile,
    font_loader: kara_templater::FontFaceLoader,
    video_ctx: Option<kara_templater::VideoContext>,
    abort_on_lint_errors: bool,
    keep_templates: bool,
    timeout: std::time::Duration,
    cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
) -> Result<kara_templater::RunReport, String> {
    let cfg = kara_templater::EngineConfig {
        timeout,
        abort_on_lint_errors,
        video: video_ctx,
        font_face_loader: Some(font_loader),
        cancel: cancel.clone(),
        ..kara_templater::EngineConfig::default()
    };
    let engine = kara_templater::KaraTemplater::new(cfg);
    let metrics = crate::text_extents::app_text_extents(target);
    let report = engine
        .apply_with_cancel(target, &metrics, cancel)
        .map_err(|e| e.to_string())?;
    if !keep_templates && let Some(sec) = target.events_section_mut() {
        let mut to_remove: Vec<usize> = sec
            .events()
            .enumerate()
            .filter_map(|(i, ev)| {
                (ev.kind() == EventKind::Comment && template_doctor::is_template_or_code_line(ev))
                    .then_some(i)
            })
            .collect();
        for idx in to_remove.drain(..).rev() {
            let _ = sec.remove_event(idx);
        }
    }
    Ok(report)
}

/// Runs Karaoke Templater over `target` in place using live attached fonts, indexed system fonts,
/// [`crate::text_extents::app_text_extents`], and optional `video_ctx` (`Opus #23`), guarded by
/// a bounded wall-clock cancellation timeout (`H12-01`).
pub(crate) fn run_karaoke_templater_on_script(
    target: &mut ass_core::ScriptFile,
    fonts: &dyn crate::media::FontProvider,
    video_ctx: Option<kara_templater::VideoContext>,
    abort_on_lint_errors: bool,
    keep_templates: bool,
) -> Result<kara_templater::RunReport, String> {
    run_karaoke_templater_on_script_with_timeout(
        target,
        fonts,
        video_ctx,
        abort_on_lint_errors,
        keep_templates,
        std::time::Duration::from_secs(KARA_TEMPLATER_TIMEOUT_SECS),
    )
}

pub(crate) fn run_karaoke_templater_on_script_with_timeout(
    target: &mut ass_core::ScriptFile,
    fonts: &dyn crate::media::FontProvider,
    video_ctx: Option<kara_templater::VideoContext>,
    abort_on_lint_errors: bool,
    keep_templates: bool,
    timeout: std::time::Duration,
) -> Result<kara_templater::RunReport, String> {
    let font_loader = build_kara_font_loader(target, fonts);
    run_karaoke_templater_prepared(
        target,
        font_loader,
        video_ctx,
        abort_on_lint_errors,
        keep_templates,
        timeout,
        None,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use ass_core::{AssEvent, AssTime, ScriptFile};

    struct ZeroClock;
    impl playback::Clock for ZeroClock {
        fn now_ns(&self) -> u64 {
            0
        }
    }

    fn write_lua_export_filter(
        dir: &std::path::Path,
        file: &str,
        filter_name: &str,
        priority: i32,
        suffix: &str,
    ) -> std::path::PathBuf {
        let p = dir.join(file);
        let body = format!(
            "script_name = \"{filter_name}\"\n\
             local function run_f(subs, cfg)\n\
                 for i = 1, #subs do\n\
                     if subs[i].class == \"dialogue\" and not subs[i].comment then\n\
                         local l = subs[i]\n\
                         l.text = l.text .. \"{suffix}\"\n\
                         subs[i] = l\n\
                     end\n\
                 end\n\
             end\n\
             aegisub.register_filter(\"{filter_name}\", \"{suffix}\", {priority}, run_f)\n"
        );
        std::fs::write(&p, body).expect("write lua filter");
        p
    }

    #[test]
    fn opus23_27_export_karaoke_template_uses_video_context_and_automation_filter_priority() {
        let dir = tempfile::tempdir().expect("tempdir");
        let script_low =
            write_lua_export_filter(dir.path(), "filter_low.lua", "Low Filter", -10, "_LOW");
        let script_high =
            write_lua_export_filter(dir.path(), "filter_high.lua", "High Filter", 50, "_HIGH");

        let raw = "[Script Info]\nScriptType: v4.00+\nPlayResX: 1280\nPlayResY: 720\n\n\
                   [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
                   Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n\
                   [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
                   Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code once,w, h = aegisub.video_size()\n\
                   Comment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template line,!w!x!h!\n\
                   Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,karaoke,{\\k50}Hi\n";
        let mut app = EditorApp::new_without_demo_media(ass_core::parse_ass(raw).value);
        app.attach_video_provider(
            Box::new(crate::media::DummyVideoProvider::new(1280, 720, 120, 2)),
            None,
        );
        crate::automation_bridge::add_script_path(&mut app, &script_low).expect("load low");
        crate::automation_bridge::add_script_path(&mut app, &script_high).expect("load high");

        // Open Export so automation filters populate into export_dialog in priority order.
        app.shell.dialogs.open = Some(ActiveDialog::Export);
        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::Vec2::new(1280.0, 800.0));
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| app.show(ui, &ZeroClock),
        );
        out.textures_delta.clear();

        let filter_names: Vec<&str> = app
            .shell
            .export_dialog
            .automation_filters
            .iter()
            .map(|f| f.name.as_str())
            .collect();
        let high_pos = filter_names.iter().position(|n| *n == "High Filter");
        let low_pos = filter_names.iter().position(|n| *n == "Low Filter");
        assert!(
            matches!((high_pos, low_pos), (Some(h), Some(l)) if h < l),
            "filters must appear sorted by descending priority: {filter_names:?}"
        );

        for entry in &mut app.shell.export_dialog.automation_filters {
            if entry.name == "High Filter" || entry.name == "Low Filter" {
                entry.enabled = true;
            }
        }
        let auto_filters = app.shell.export_dialog.automation_filters.clone();

        // Run Karaoke Templater + both filters via ExportFilterRunners (matches Export dialog runner).
        let kara_ctx = build_kara_templater_video_ctx(&mut app);
        let auto_vctx = crate::automation_bridge::build_video_context(&mut app);
        let fonts_ref = app.fonts.as_ref();
        let auto_host = &app.automation.host;
        let mut run_kt = |target: &mut ScriptFile| -> Result<(), String> {
            run_karaoke_templater_on_script(target, fonts_ref, kara_ctx.clone(), false, false)
                .map(|_| ())
        };
        let mut run_auto = |fid: &str, target: &mut ScriptFile| -> Result<(), String> {
            let mctx = automation4::MacroRunContext {
                video: auto_vctx.as_ref(),
                text_extents: Some(std::rc::Rc::new(crate::text_extents::app_text_extents(
                    target,
                ))),
                paths: None,
                cancel_flag: None,
            };
            let res = auto_host
                .run_filter_with_context(fid, target, None, mctx)
                .map_err(|e| e.to_string())?;
            *target = res.script;
            Ok(())
        };
        let runners = ui_dialogs_extra::ExportFilterRunners {
            run_karaoke_template: Some(&mut run_kt),
            run_automation_filter: Some(&mut run_auto),
        };
        let filters = vec![ui_dialogs_extra::ExportFilterItem {
            kind: ui_dialogs_extra::ExportFilterKind::KaraokeTemplate,
            enabled: true,
        }];
        let (exported, _summary) = ui_dialogs_extra::apply_export_filters_with_runners(
            app.shell.doc.script(),
            &filters,
            &auto_filters,
            &ui_dialogs_extra::ExportOptions::default(),
            None,
            runners,
        )
        .expect("export filters");

        let texts: Vec<&str> = exported.events().map(ass_core::AssEvent::text).collect();
        assert!(
            texts.contains(&"1280x720Hi_HIGH_LOW"),
            "export must pass VideoContext to KaraokeTemplater and run automation filters in order: {texts:?}"
        );
    }

    #[test]
    fn opus30_frame_mode_shift_times_preserves_lines_past_video_end() {
        let mut script = ScriptFile::new_default();
        let sec = script.ensure_events_section_mut();
        sec.insert_event(
            0,
            AssEvent::dialogue(AssTime::from_cs(100), AssTime::from_cs(200), "InRange"),
        );
        sec.insert_event(
            1,
            AssEvent::dialogue(AssTime::from_cs(1_500), AssTime::from_cs(1_700), "PastEnd"),
        );
        let mut app = EditorApp::new_without_demo_media(script);
        let video = crate::media::DummyVideoProvider::new(640, 360, 240, 2);
        app.attach_video_provider(Box::new(video), None);

        app.shell.dialogs.models.shift_times.mode = ShiftModeKind::Frames;
        app.shell.dialogs.models.shift_times.frames = 10;
        app.shell.dialogs.models.shift_times.affect = ShiftAffectKind::All;
        apply_shift_times_dialog(&mut app).expect("shift times frames");

        let evs: Vec<_> = app.shell.doc.script().events().collect();
        assert!(evs[0].start().as_cs() > 100);
        // Event 1 started at 15s (past ~10s video end): must NOT collapse to end of video!
        assert!(
            evs[1].start().as_cs() > 1_500
                && (evs[1].end().as_cs() - evs[1].start().as_cs()) >= 190,
            "line past video end must keep shifted start and duration: start={} end={}",
            evs[1].start().as_cs(),
            evs[1].end().as_cs()
        );
    }

    #[test]
    fn h12_01_h02_09_h03_04_06_07_09_dialogs_exec_regressions() {
        // 1. H12-01: infinite-loop karaoke template aborts cleanly within timeout instead of hanging.
        let loop_raw = "[Script Info]\nScriptType: v4.00+\n\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nComment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,code once,while true do end\nDialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,karaoke,{\\k50}hi\n";
        let mut loop_script = ass_core::parse_ass(loop_raw).value;
        let app_fonts = EditorApp::new_without_demo_media(ScriptFile::new_default());
        let res = run_karaoke_templater_on_script_with_timeout(
            &mut loop_script,
            app_fonts.fonts.as_ref(),
            None,
            false,
            false,
            std::time::Duration::from_millis(80),
        );
        assert!(
            res.is_err(),
            "runaway karaoke template must abort via cancel/timeout guard"
        );

        // 2. H02-09: sync_properties_from_script copies PlayResX == 0 unconditionally & mismatch header keeps YCbCr.
        let mut zero_script = ass_core::parse_ass("[Script Info]\nScriptType: v4.00+\n").value;
        zero_script.ensure_events_section_mut().insert_event(
            0,
            AssEvent::dialogue(AssTime::from_cs(0), AssTime::from_cs(100), "A"),
        );
        let mut app = EditorApp::new_without_demo_media(zero_script);
        app.shell.dialogs.models.properties.play_res_x = 1920;
        app.shell.dialogs.models.properties.play_res_y = 1080;
        sync_properties_from_script(&mut app);
        assert_eq!(app.shell.dialogs.models.properties.play_res_x, 0);
        assert_eq!(app.shell.dialogs.models.properties.play_res_y, 0);

        // 3. H03-07: Replace One with selected_only keeps multi-line selection intact.
        let mut rep_script = ScriptFile::new_default();
        let es = rep_script.ensure_events_section_mut();
        es.insert_event(
            0,
            AssEvent::dialogue(AssTime::from_cs(0), AssTime::from_cs(100), "foo 1"),
        );
        es.insert_event(
            1,
            AssEvent::dialogue(AssTime::from_cs(100), AssTime::from_cs(200), "bar 2"),
        );
        es.insert_event(
            2,
            AssEvent::dialogue(AssTime::from_cs(200), AssTime::from_cs(300), "foo 3"),
        );
        let mut rep_app = EditorApp::new_without_demo_media(rep_script);
        rep_app.shell.doc.set_selection(Some(0), &[0, 2]);
        rep_app.shell.dialogs.models.find_replace.query = "foo".to_owned();
        rep_app.shell.dialogs.models.find_replace.replacement = "baz".to_owned();
        rep_app.shell.dialogs.models.find_replace.selected_only = true;
        apply_replace_one_dialog(&mut rep_app).expect("replace one");
        assert_eq!(rep_app.shell.doc.selection(), &[0, 2]);
        assert_eq!(rep_app.shell.doc.active_line(), Some(2));
        assert_eq!(rep_app.shell.doc.effective_event_text(0), Some("baz 1"));

        // 4. H03-06: SVG Import selects newly inserted lines & step_in_visible_slice honors filter.
        assert_eq!(step_in_visible_slice(Some(&[0, 2]), 4, 0, 1), Some(2));
        assert_eq!(step_in_visible_slice(Some(&[0, 2]), 4, 2, -1), Some(0));
        let svg_doc =
            r#"<svg viewBox="0 0 100 100"><rect x="0" y="0" width="50" height="50"/></svg>"#;
        rep_app.shell.dialogs.svg_import.svg_xml = svg_doc.to_owned();
        apply_svg_import_dialog(&mut rep_app).expect("svg import");
        assert_ne!(rep_app.shell.doc.selection().len(), 0);
        assert!(rep_app.shell.doc.selection().contains(&3));
    }

    #[test]
    fn opus28_opus47_properties_upright_dims_and_vfr_nominal_fps() {
        // Opus #47: VFR ~59.94 fps video derives nominal ~59.94 fps instead of hardcoded 23.976.
        let mut pts = Vec::with_capacity(120);
        for i in 0..120 {
            pts.push(i64::from(i) * 16_683 / 1_000);
        }
        let vfr_tc = keyframes::Timecodes::from_vfr_ms(pts).expect("vfr timecodes");
        let vfr_vid = crate::media::DummyVideoProvider::with_timecodes(1920, 1080, vfr_tc, vec![0]);
        let mut app = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
        app.attach_video_provider(Box::new(vfr_vid), None);

        // Opus #28: Deg90 vertical video -> Properties dialog syncs upright 1080x1920 dimensions.
        app.set_manual_video_rotation(video_geometry::Rotation::Deg90);
        app.shell.dialogs.open = Some(ActiveDialog::Properties);
        sync_dialog_on_open(&mut app);
        assert!(app.shell.dialogs.properties_extra.video_loaded);
        assert_eq!(app.shell.dialogs.properties_extra.video_width, 1080);
        assert_eq!(app.shell.dialogs.properties_extra.video_height, 1920);

        let kctx = build_kara_templater_video_ctx(&mut app).expect("kara video ctx");
        assert_eq!((kctx.width, kctx.height), (1080, 1920));
        let fps = f64::from(kctx.fps_num) / f64::from(kctx.fps_den.max(1));
        assert!(
            (fps - 59.94).abs() < 1.5,
            "Opus #47: expected nominal VFR fps near 59.94, got {fps} ({}/{})",
            kctx.fps_num,
            kctx.fps_den
        );
    }

    #[test]
    fn w19_g1_build_kara_font_loader_preserves_intermediate_u16_weights() {
        struct WeightMapFonts(std::collections::HashMap<u16, std::path::PathBuf>);
        impl crate::media::FontProvider for WeightMapFonts {
            fn has_font(&self, family: &str) -> bool {
                family.eq_ignore_ascii_case("InterTest")
            }
            fn available_fonts(&self) -> Vec<String> {
                vec!["InterTest".to_owned()]
            }
            fn font_file(
                &self,
                family: &str,
                weight: u16,
                _italic: bool,
            ) -> Option<std::path::PathBuf> {
                if family.eq_ignore_ascii_case("InterTest") {
                    self.0.get(&weight).cloned()
                } else {
                    None
                }
            }
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let p400 = dir.path().join("inter_400.ttf");
        let p600 = dir.path().join("inter_600.ttf");
        let p700 = dir.path().join("inter_700.ttf");
        std::fs::write(&p400, b"REGULAR400").expect("write 400");
        std::fs::write(&p600, b"SEMIBOLD600").expect("write 600");
        std::fs::write(&p700, b"BOLD700").expect("write 700");

        let mut map = std::collections::HashMap::new();
        map.insert(400, p400);
        map.insert(600, p600);
        map.insert(700, p700);
        let provider = WeightMapFonts(map);

        let raw = "\
[Script Info]
ScriptType: v4.00+

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Reg,InterTest,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,400,0,0,0,100,100,0,0,1,2,0,2,10,10,10,1
Style: Semi,InterTest,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,600,0,0,0,100,100,0,0,1,2,0,2,10,10,10,1
Style: Bold,InterTest,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,700,0,0,0,100,100,0,0,1,2,0,2,10,10,10,1
";
        let script = ass_core::parse_ass(raw).value;
        let loader = build_kara_font_loader(&script, &provider);
        for (weight, expected) in [
            (400, b"REGULAR400".as_slice()),
            (600, b"SEMIBOLD600"),
            (700, b"BOLD700"),
            // Unlisted weights use the matching bold bucket.
            (300, b"REGULAR400"),
            (900, b"BOLD700"),
        ] {
            let (bytes, index) = loader("intertest", weight, false).expect("font");
            assert_eq!(bytes.as_slice(), expected);
            assert_eq!(index, 0);
        }
    }

    #[test]
    fn karaoke_collection_shares_file_bytes_without_losing_face_index() {
        struct Collection(std::path::PathBuf);
        impl crate::media::FontProvider for Collection {
            fn has_font(&self, _: &str) -> bool {
                true
            }
            fn available_fonts(&self) -> Vec<String> {
                vec!["First".into(), "Second".into()]
            }
            fn font_file_with_index(
                &self,
                family: &str,
                _: u16,
                _: bool,
            ) -> Option<(std::path::PathBuf, u32)> {
                Some((self.0.clone(), u32::from(family == "Second")))
            }
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("collection.ttc");
        let mut script = ass_core::ScriptFile::new_default();
        for family in ["First", "Second"] {
            let mut st = script.styles().next().expect("default style").clone();
            st.set_name(family);
            st.set_fontname(family);
            script
                .styles_section_mut()
                .expect("styles")
                .entries
                .push(ass_core::StyleEntry::Style(Box::new(st)));
        }
        let loader = build_kara_font_loader(&script, &Collection(path.clone()));
        std::fs::write(&path, b"shared").expect("late write");
        let (first, a) = loader("first", 400, false).expect("first");
        std::fs::remove_file(&path).expect("remove fixture");
        let (second, b) = loader("second", 400, false).expect("cached second");
        assert_eq!((a, b), (0, 1));
        assert!(std::sync::Arc::ptr_eq(&first, &second));
    }
}
