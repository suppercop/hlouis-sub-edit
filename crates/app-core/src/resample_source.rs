//! Explicit original display geometry for Resample, independent of the authored `PlayRes` grid.

use super::{AppError, EditorApp, dialogs_exec};
use ass_tools::{AspectRatioMode, ResampleOptions};
use std::path::{Path, PathBuf};
use ui_dialogs::{ActiveDialog, OriginalDisplaySource, ResampleExtraState};

#[derive(Clone, Copy)]
enum LayoutEvidence {
    ExistingBehavior,
    LinkedVideo(u32, u32),
    Unknown,
}

fn layout_evidence(app: &EditorApp) -> LayoutEvidence {
    let script = app.shell.doc.script();
    let info = script.script_info();
    if script_props::is_script_blank_for_res_check(script)
        || ["LayoutResX", "LayoutResY"].iter().all(|key| {
            info.and_then(|info| info.get(key))
                .and_then(|value| value.trim().parse::<u32>().ok())
                .is_some_and(|value| value > 0)
        })
    {
        return LayoutEvidence::ExistingBehavior;
    }
    linked_original_dimensions(app).map_or(LayoutEvidence::Unknown, |(w, h)| {
        LayoutEvidence::LinkedVideo(w, h)
    })
}

fn linked_original_dimensions(app: &EditorApp) -> Option<(u32, u32)> {
    let subtitle = app.current_path.as_deref()?;
    let shown = app.video_path.as_deref()?;
    app.shell.playback.as_ref()?;
    let links = project::read_project_links(app.shell.doc.script());
    let authored = links.video_file.as_deref()?.trim();
    if authored.is_empty() || project::is_aegisub_marker(authored) {
        return None;
    }
    let parent = subtitle.parent()?.to_str()?;
    let declared = PathBuf::from(project::resolve_project_path(parent, authored));
    let declared = if declared.is_absolute() {
        declared
    } else {
        Path::new(parent).join(declared)
    };
    // Never perform synchronous filesystem lookups against a remote or device path on Apply.
    let same = if project::is_remote_or_device_path(&declared)
        || project::is_remote_or_device_path(shown)
    {
        declared == shown && project::shares_same_unc_root(subtitle, &declared)
    } else {
        super::same_video_file(&declared, shown)
    };
    if !same {
        return None;
    }
    let (width, height) = app.video_script_dimensions();
    (width > 0 && height > 0).then_some((width, height))
}

fn display_source(evidence: LayoutEvidence) -> OriginalDisplaySource {
    match evidence {
        LayoutEvidence::ExistingBehavior => OriginalDisplaySource::Header,
        LayoutEvidence::LinkedVideo(width, height) => {
            OriginalDisplaySource::LinkedVideo(width, height)
        }
        LayoutEvidence::Unknown => OriginalDisplaySource::AwaitingChoice,
    }
}

/// Keep the protected dialog dispatcher unchanged. Only annotate a newly opened Resample dialog.
pub(crate) fn sync_dialog_on_open(app: &mut EditorApp) {
    let source_doc_instance = (app.shell.dialogs.open == Some(ActiveDialog::Resample))
        .then(|| app.shell.doc.instance_id());
    let annotate = source_doc_instance.is_some()
        && (app.last_open_dialog != Some(ActiveDialog::Resample)
            || app.shell.dialogs.resample_extra.source_doc_instance != source_doc_instance);
    dialogs_exec::sync_dialog_on_open(app);
    if annotate {
        let source = display_source(layout_evidence(app));
        let extra = &mut app.shell.dialogs.resample_extra;
        extra.original_display_source = source;
        extra.source_doc_instance = source_doc_instance;
    }
}

pub(crate) fn try_handle_command(app: &mut EditorApp, command: &str) -> Result<bool, AppError> {
    if !matches!(
        command,
        "dialog/resample/apply" | "dialog/mismatch/resample"
    ) {
        return Ok(false);
    }
    let evidence = layout_evidence(app);
    if matches!(evidence, LayoutEvidence::ExistingBehavior) {
        return Ok(false); // Complete LayoutRes and blank untitled scripts retain the legacy path.
    }
    if command == "dialog/mismatch/resample" {
        if app.shell.playback.is_none() {
            return Ok(false); // Existing stale-click/no-video handling.
        }
        let (width, height) = app.video_script_dimensions();
        let matrix = app.shell.video_details.ycbcr_matrix;
        let mut opts = ResampleOptions::new(width.max(1), height.max(1));
        opts.ycbcr_matrix =
            (matrix != script_props::YCbCrMatrix::None).then(|| matrix.as_str().to_owned());
        if !prompt_for_unverified_source(app, &opts, evidence) {
            let LayoutEvidence::LinkedVideo(w, h) = evidence else {
                return Ok(true);
            };
            apply_resample(app, &opts, None, (w, h))?;
        }
        return Ok(true);
    }

    if app.shell.dialogs.open != Some(ActiveDialog::Resample) {
        return Ok(true); // A stale dialog Apply must not use a previous source choice.
    }
    let extra = &app.shell.dialogs.resample_extra;
    if extra.needs_aspect_choice {
        return Ok(true);
    }
    let layout = match evidence {
        LayoutEvidence::LinkedVideo(w, h) => Some((w, h)),
        LayoutEvidence::Unknown
            if extra.source_doc_instance == Some(app.shell.doc.instance_id()) =>
        {
            extra
                .original_display_source
                .explicit_choice((extra.script_width, extra.script_height))
        }
        LayoutEvidence::Unknown | LayoutEvidence::ExistingBehavior => None,
    };
    let Some(layout) = layout else {
        let instance = Some(app.shell.doc.instance_id());
        let extra = &mut app.shell.dialogs.resample_extra;
        if extra.source_doc_instance != instance || !extra.original_display_source.needs_controls()
        {
            extra.original_display_source = OriginalDisplaySource::AwaitingChoice;
            extra.source_doc_instance = instance;
        }
        app.notify_cat(
            "dlg-resample-source-choice-required",
            "Choose original display dimensions or explicitly use PlayRes before resampling.",
        );
        return Ok(true);
    };
    let mut opts = app
        .shell
        .dialogs
        .models
        .resample
        .to_resample_options()
        .map_err(|error| AppError::Edit(error.to_string()))?;
    let extra = &app.shell.dialogs.resample_extra;
    if extra.source_override_active && extra.source_x > 0 && extra.source_y > 0 {
        opts.source_override = Some((extra.source_x, extra.source_y));
    }
    if extra.manual_ar {
        opts.ar_mode = AspectRatioMode::Manual;
    }
    let source_matrix = extra.source_ycbcr_matrix.clone();
    apply_resample(app, &opts, Some(&source_matrix), layout)?;
    Ok(true)
}

fn apply_resample(
    app: &mut EditorApp,
    opts: &ResampleOptions,
    source_matrix: Option<&str>,
    layout: (u32, u32),
) -> Result<(), AppError> {
    app.apply_resample_with_display_layout(opts, source_matrix, Some(layout))?;
    let width = opts.dest_x.to_string();
    let height = opts.dest_y.to_string();
    app.shell.status_message = app.fmt_msg(
        "status-resampled-script",
        &[("w", &width), ("h", &height)],
        &format!("Resampled script to {width}x{height}"),
    );
    app.shell.dialogs.open = None;
    app.last_open_dialog = None;
    Ok(())
}

fn prompt_for_unverified_source(
    app: &mut EditorApp,
    target: &ResampleOptions,
    evidence: LayoutEvidence,
) -> bool {
    match evidence {
        LayoutEvidence::ExistingBehavior => return false,
        LayoutEvidence::LinkedVideo(w, h)
            if u64::from(w) * u64::from(target.dest_y)
                == u64::from(h) * u64::from(target.dest_x) =>
        {
            return false;
        }
        _ => {}
    }
    let source_doc_instance = Some(app.shell.doc.instance_id());
    let host = &mut app.shell.dialogs;
    host.snapshot_resample_on_open();
    host.models.resample = dialogs_model::ResampleDialog {
        dest_x: target.dest_x,
        dest_y: target.dest_y,
        ycbcr_matrix: target.ycbcr_matrix.clone(),
        ..dialogs_model::ResampleDialog::default()
    };
    host.resample_extra = ResampleExtraState {
        needs_aspect_choice: true,
        original_display_source: display_source(evidence),
        source_doc_instance,
        ..ResampleExtraState::default()
    };
    host.open = Some(ActiveDialog::Resample);
    host.reset_modal_reveal();
    app.shell.sync_resample_extra_from_doc();
    true
}

/// An automatic resolution policy must still ask for missing source geometry.
pub(crate) fn handle_automatic_missing_layout(
    app: &mut EditorApp,
    target: &ResampleOptions,
) -> bool {
    let evidence = layout_evidence(app);
    if matches!(evidence, LayoutEvidence::ExistingBehavior) {
        return false;
    }
    if !prompt_for_unverified_source(app, target, evidence)
        && let LayoutEvidence::LinkedVideo(w, h) = evidence
        && let Err(error) = apply_resample(app, target, None, (w, h))
    {
        app.notify_error(error.to_string());
    }
    true
}
