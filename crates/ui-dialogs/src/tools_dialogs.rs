//! Part 3 modal dialogs (`Select`, `Transform Framerate`, `Frame Accuracy Check`,
//! and async opt-in `Check for Updates`).

use crate::properties_help::HelpTopic;
use crate::{
    ActiveDialog, DialogAction, DialogHostState, focus_first_on_open, labeled_drag_info,
    reserved_status_slot,
};
use dialogs_model::{DialogFieldKind, SelectActionKind, SelectMatchKind};
use egui::{ComboBox, DragValue, RichText, ScrollArea, TextEdit, Ui, Vec2};
use i18n_catalog::Catalog;
use theme::Palette;
use ui_theme::rgba;
use version_check::{SemVer, UpdateDialogState, UpdateStatus};

const FPS_PRESETS: [(&str, f64); 8] = [
    ("23.976 (24000/1001)", 24_000.0 / 1_001.0),
    ("24.000", 24.0),
    ("25.000", 25.0),
    ("29.970 (30000/1001)", 30_000.0 / 1_001.0),
    ("30.000", 30.0),
    ("50.000", 50.0),
    ("59.940 (60000/1001)", 60_000.0 / 1_001.0),
    ("60.000", 60.0),
];

/// State for `Timing -> Transform Framerate...`.
#[derive(Debug, Clone, PartialEq)]
#[allow(clippy::struct_excessive_bools)]
pub struct TransformFramerateDialogState {
    pub input_fps: f64,
    pub output_fps: f64,
    pub video_fps: Option<f64>,
    pub has_video_vfr: bool,
    pub use_video_vfr_input: bool,
    pub use_video_vfr_output: bool,
}

impl Default for TransformFramerateDialogState {
    fn default() -> Self {
        Self {
            input_fps: 24_000.0 / 1_001.0,
            output_fps: 25.0,
            video_fps: None,
            has_video_vfr: false,
            use_video_vfr_input: false,
            use_video_vfr_output: false,
        }
    }
}

/// One boundary mismatch row displayed inside [`ActiveDialog::FrameCheck`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameCheckRow {
    pub line_num: usize,
    pub boundary: String,
    pub frame: u32,
    pub verdict: String,
}

/// UI state for `Video -> Check Frame Accuracy...` (`frame-check`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FrameCheckDialogState {
    pub video_loaded: bool,
    pub checking: bool,
    pub has_run: bool,
    pub checked_events: usize,
    pub checked_boundaries: usize,
    pub mismatches: Vec<FrameCheckRow>,
    pub error: Option<String>,
}

/// UI state for `Help -> Check for Updates...` (`version-check`), keeping network checks
/// opt-in and asynchronous off the UI thread.
#[derive(Debug, Clone)]
pub struct UpdateCheckerUiState {
    pub current: SemVer,
    pub dialog: UpdateDialogState,
    pub checking: bool,
}

impl Default for UpdateCheckerUiState {
    fn default() -> Self {
        Self {
            current: SemVer::parse(env!("CARGO_PKG_VERSION")).unwrap_or(SemVer {
                major: 0,
                minor: 1,
                patch: 0,
            }),
            dialog: UpdateDialogState::default(),
            checking: false,
        }
    }
}

/// Renders the remade Aegisub-style `Select` dialog (`~360x495`, 5 stacked `titled_group_box`
/// sections, 4 equal footer buttons `[OK][Cancel][Apply][Help]`).
#[allow(clippy::too_many_lines)]
pub(crate) fn show_select_lines_dialog(
    ui: &mut Ui,
    host: &mut DialogHostState,
    palette: &Palette,
    catalog: &Catalog,
) -> Option<DialogAction> {
    let mut out = None;
    let d = &mut host.models.select_lines;
    let prev_space_y = ui.spacing().item_spacing.y;
    ui.spacing_mut().item_spacing.y = 3.0;

    // 1. Match
    let match_hdr = catalog.get("dlg-select-group-match").unwrap_or("Match");
    ui_theme::titled_group_box(ui, match_hdr, |ui| {
        ui.horizontal(|ui| {
            let match_lbl = catalog.get("dlg-select-match").unwrap_or("Matches");
            let not_match_lbl = catalog
                .get("dlg-select-not-match")
                .unwrap_or("Doesn't Match");
            let case_lbl = catalog.get("dlg-find-match-case").unwrap_or("Match case");
            ui.radio_value(&mut d.invert, false, match_lbl);
            ui.radio_value(&mut d.invert, true, not_match_lbl);
            ui.checkbox(&mut d.case_sensitive, case_lbl);
        });
        let resp = ui.add(TextEdit::singleline(&mut d.pattern).desired_width(ui.available_width()));
        focus_first_on_open(ui, ActiveDialog::SelectLines, &resp);
    });

    // 2. Mode
    let mode_hdr = catalog.get("dlg-select-group-mode").unwrap_or("Mode");
    ui_theme::titled_group_box(ui, mode_hdr, |ui| {
        ui.spacing_mut().item_spacing.y = 2.0;
        ui.radio_value(
            &mut d.mode,
            SelectMatchKind::Exact,
            catalog
                .get("dlg-select-mode-exact")
                .unwrap_or("Exact match"),
        );
        ui.radio_value(
            &mut d.mode,
            SelectMatchKind::Contains,
            catalog
                .get("dlg-select-mode-contains")
                .unwrap_or("Contains"),
        );
        ui.radio_value(
            &mut d.mode,
            SelectMatchKind::Regex,
            catalog
                .get("dlg-select-mode-regex")
                .unwrap_or("Regular Expression match"),
        );
    });

    // 3. In Field (one horizontal row)
    let field_hdr = catalog.get("dlg-select-group-field").unwrap_or("In Field");
    ui_theme::titled_group_box(ui, field_hdr, |ui| {
        ui.horizontal(|ui| {
            ui.radio_value(
                &mut d.field,
                DialogFieldKind::Text,
                catalog.get("dlg-field-text").unwrap_or("Text"),
            );
            ui.radio_value(
                &mut d.field,
                DialogFieldKind::Style,
                catalog.get("dlg-field-style").unwrap_or("Style"),
            );
            ui.radio_value(
                &mut d.field,
                DialogFieldKind::Actor,
                catalog.get("dlg-field-actor").unwrap_or("Actor"),
            );
            ui.radio_value(
                &mut d.field,
                DialogFieldKind::Effect,
                catalog.get("dlg-field-effect").unwrap_or("Effect"),
            );
        });
    });

    // 4. Match dialogues/comments (one horizontal row)
    let kinds_hdr = catalog
        .get("dlg-select-group-kinds")
        .unwrap_or("Match dialogues/comments");
    ui_theme::titled_group_box(ui, kinds_hdr, |ui| {
        ui.horizontal(|ui| {
            ui.checkbox(
                &mut d.match_dialogue,
                catalog.get("dlg-select-dialogues").unwrap_or("Dialogues"),
            );
            ui.checkbox(
                &mut d.match_comments,
                catalog.get("dlg-select-comments").unwrap_or("Comments"),
            );
        });
    });

    // 5. Action
    let action_hdr = catalog.get("dlg-select-group-action").unwrap_or("Action");
    ui_theme::titled_group_box(ui, action_hdr, |ui| {
        ui.spacing_mut().item_spacing.y = 2.0;
        ui.radio_value(
            &mut d.action,
            SelectActionKind::Set,
            catalog
                .get("dlg-select-action-set")
                .unwrap_or("Set selection"),
        );
        ui.radio_value(
            &mut d.action,
            SelectActionKind::Add,
            catalog
                .get("dlg-select-action-add")
                .unwrap_or("Add to selection"),
        );
        ui.radio_value(
            &mut d.action,
            SelectActionKind::Subtract,
            catalog
                .get("dlg-select-action-sub")
                .unwrap_or("Subtract from selection"),
        );
        ui.radio_value(
            &mut d.action,
            SelectActionKind::Intersect,
            catalog
                .get("dlg-select-action-inter")
                .unwrap_or("Intersect with selection"),
        );
    });

    ui.spacing_mut().item_spacing.y = prev_space_y;

    let valid = d.validate().is_ok();
    let err_msg = d.validate().err().map(|e| e.to_string());
    reserved_status_slot(ui, 12.0, |ui| {
        if let Some(msg) = err_msg {
            ui.colored_label(rgba(palette.error), msg);
        }
    });

    let ok_lbl = catalog.get("btn-ok").unwrap_or("OK");
    let cancel_lbl = catalog.get("btn-cancel").unwrap_or("Cancel");
    let apply_lbl = catalog.get("btn-apply").unwrap_or("Apply");
    let help_lbl = catalog.get("btn-help").unwrap_or("Help");
    let [ok_c, canc_c, apply_c, help_c] = ui_theme::dialog_footer_buttons(
        ui,
        [
            (ok_lbl, valid, true),
            (cancel_lbl, true, false),
            (apply_lbl, valid, false),
            (help_lbl, true, false),
        ],
    );
    if ok_c {
        out = Some(DialogAction::ApplySelectLines);
    } else if canc_c {
        out = Some(DialogAction::Close);
    } else if apply_c {
        out = Some(DialogAction::ApplySelectLinesKeepOpen);
    } else if help_c {
        out = Some(DialogAction::OpenHelp(HelpTopic::SelectLines));
    }

    out
}

fn fps_row(ui: &mut Ui, tf: &mut TransformFramerateDialogState, is_input: bool, catalog: &Catalog) {
    let (id_salt, label) = if is_input {
        (
            "tfps_in_preset",
            catalog.get("dlg-tfps-input").unwrap_or("Input framerate:"),
        )
    } else {
        (
            "tfps_out_preset",
            catalog
                .get("dlg-tfps-output")
                .unwrap_or("Output framerate:"),
        )
    };
    let video_fps = tf.video_fps;
    let has_video_vfr = tf.has_video_vfr;
    let (fps, use_vfr) = if is_input {
        (&mut tf.input_fps, &mut tf.use_video_vfr_input)
    } else {
        (&mut tf.output_fps, &mut tf.use_video_vfr_output)
    };
    ui.horizontal(|ui| {
        ui.add_sized(Vec2::new(148.0, 22.0), egui::Label::new(label));
        let dv = ui
            .add_enabled(
                !*use_vfr,
                DragValue::new(fps)
                    .speed(0.05)
                    .range(0.001..=1_000.0)
                    .fixed_decimals(3),
            )
            .on_hover_text(format!("{fps:.6} fps"));
        dv.widget_info(|| labeled_drag_info(!*use_vfr, *fps, label));

        ComboBox::from_id_salt(id_salt)
            .width(120.0)
            .selected_text(format!("{fps:.3}"))
            .show_ui(ui, |ui| {
                for &(preset_lbl, preset_val) in &FPS_PRESETS {
                    if ui
                        .selectable_label((*fps - preset_val).abs() < 0.005, preset_lbl)
                        .clicked()
                    {
                        *fps = preset_val;
                        *use_vfr = false;
                    }
                }
            });

        let from_vid_lbl = catalog.get("dlg-tfps-from-video").unwrap_or("From Video");
        if ui
            .add_enabled(video_fps.is_some(), egui::Button::new(from_vid_lbl))
            .clicked()
            && let Some(vfps) = video_fps
            && vfps.is_finite()
            && vfps > 0.0
        {
            *fps = vfps;
            *use_vfr = has_video_vfr;
        }
    });
    if has_video_vfr {
        ui.horizontal(|ui| {
            ui.add_space(152.0);
            ui.checkbox(
                use_vfr,
                catalog
                    .get("dlg-tfps-use-vfr")
                    .unwrap_or("Use video VFR timecodes"),
            );
        });
    }
}

/// Renders `Timing -> Transform Framerate...` (`frame_tools::transform_framerate`).
pub(crate) fn show_transform_framerate_dialog(
    ui: &mut Ui,
    host: &mut DialogHostState,
    catalog: &Catalog,
) -> Option<DialogAction> {
    let mut out = None;
    let tf = &mut host.transform_fps;

    fps_row(ui, tf, true, catalog);
    ui.add_space(4.0);
    fps_row(ui, tf, false, catalog);
    ui.add_space(6.0);
    if ui
        .button(
            catalog
                .get("dlg-tfps-reverse")
                .unwrap_or("Reverse (swap Input/Output)"),
        )
        .clicked()
    {
        std::mem::swap(&mut tf.input_fps, &mut tf.output_fps);
        std::mem::swap(&mut tf.use_video_vfr_input, &mut tf.use_video_vfr_output);
    }
    ui.add_space(4.0);
    ui.small(
        catalog.get("dlg-tfps-summary").unwrap_or(
            r"Scales event Start/End timestamps and \t(...) / \move(...) / \fad(...) time tags atomically.",
        ),
    );
    ui.add_space(6.0);

    let valid = tf.input_fps.is_finite()
        && tf.input_fps > 0.0
        && tf.output_fps.is_finite()
        && tf.output_fps > 0.0;
    let ok_lbl = catalog.get("btn-ok").unwrap_or("OK");
    let cancel_lbl = catalog.get("btn-cancel").unwrap_or("Cancel");
    let [ok_c, canc_c] =
        ui_theme::dialog_footer_buttons(ui, [(ok_lbl, valid, true), (cancel_lbl, true, false)]);
    if ok_c {
        out = Some(DialogAction::ApplyTransformFramerate);
    } else if canc_c {
        out = Some(DialogAction::Close);
    }
    out
}

/// Renders `Video -> Check Frame Accuracy...` (`frame-check`).
pub(crate) fn show_frame_check_dialog(
    ui: &mut Ui,
    host: &DialogHostState,
    palette: &Palette,
    catalog: &Catalog,
) -> Option<DialogAction> {
    let mut out = None;
    let fc = &host.frame_check;

    if !fc.video_loaded {
        ui.label(catalog.get("dlg-frame-check-no-video").unwrap_or(
            "Open a video first to check frame accuracy against timecodes and subtitles.",
        ));
    } else if fc.checking {
        ui.label(
            catalog
                .get("dlg-frame-check-checking")
                .unwrap_or("Checking frames..."),
        );
    } else if let Some(err) = &fc.error {
        ui.colored_label(rgba(palette.error), err);
    } else if !fc.has_run {
        ui.label(
            catalog
                .get("dlg-frame-check-not-run")
                .unwrap_or("Click 'Run Check' to verify subtitle boundary frames against the active video timecodes."),
        );
    } else {
        let mut msg = String::new();
        let cnt_str = fc.checked_boundaries.to_string();
        if fc.mismatches.is_empty() {
            if !catalog.format_into("dlg-frame-check-clean", &[("count", &cnt_str)], &mut msg) {
                msg = format!(
                    "Clean: verified {} event boundary frames with 0 mismatches.",
                    fc.checked_boundaries
                );
            }
            ui.colored_label(rgba(palette.grid_cps_ok), msg);
        } else {
            let mm_str = fc.mismatches.len().to_string();
            if !catalog.format_into(
                "dlg-frame-check-mismatches",
                &[("count", &cnt_str), ("mismatches", &mm_str)],
                &mut msg,
            ) {
                msg = format!(
                    "Checked {} boundary frames: {} mismatch(es) found.",
                    fc.checked_boundaries,
                    fc.mismatches.len()
                );
            }
            ui.colored_label(rgba(palette.warning), msg);
        }
    }

    ui.add_space(6.0);
    if !fc.mismatches.is_empty() {
        let col_line = catalog.get("dlg-frame-check-col-line").unwrap_or("Line");
        let col_bound = catalog
            .get("dlg-frame-check-col-bound")
            .unwrap_or("Boundary");
        let col_frame = catalog.get("dlg-frame-check-col-frame").unwrap_or("Frame");
        let col_verdict = catalog
            .get("dlg-frame-check-col-verdict")
            .unwrap_or("Verdict");
        ScrollArea::vertical()
            .id_salt("frame_check_mismatches_scroll")
            .max_height(220.0)
            .show(ui, |ui| {
                egui::Grid::new("frame_check_mismatches_grid")
                    .striped(true)
                    .num_columns(4)
                    .spacing([12.0, 4.0])
                    .show(ui, |ui| {
                        ui.label(RichText::new(col_line).strong());
                        ui.label(RichText::new(col_bound).strong());
                        ui.label(RichText::new(col_frame).strong());
                        ui.label(RichText::new(col_verdict).strong());
                        ui.end_row();
                        for row in &fc.mismatches {
                            ui.label(row.line_num.to_string());
                            ui.label(&row.boundary);
                            ui.label(row.frame.to_string());
                            ui.label(&row.verdict);
                            ui.end_row();
                        }
                    });
            });
    }

    ui.add_space(6.0);
    let run_lbl = catalog.get("dlg-frame-check-run").unwrap_or("Run Check");
    let close_lbl = catalog.get("btn-close").unwrap_or("Close");
    let [run_c, close_c] = ui_theme::dialog_footer_buttons(
        ui,
        [
            (run_lbl, fc.video_loaded && !fc.checking, true),
            (close_lbl, true, false),
        ],
    );
    if run_c {
        out = Some(DialogAction::RunFrameCheck);
    } else if close_c {
        out = Some(DialogAction::Close);
    }
    out
}

/// Renders `Help -> Check for Updates...` backed by `version-check` (non-blocking opt-in check).
pub(crate) fn show_update_checker_dialog(
    ui: &mut Ui,
    host: &mut DialogHostState,
    palette: &Palette,
    catalog: &Catalog,
) -> Option<DialogAction> {
    let mut out = None;
    let uc = &mut host.update_checker;

    ui.checkbox(
        &mut uc.dialog.opt_in,
        catalog
            .get("update-opt-in")
            .unwrap_or("Enable optional update checks (GitHub Releases)"),
    );
    ui.add_space(4.0);

    let mut buf = String::with_capacity(96);
    let cur_str = uc.current.to_string();
    ui.horizontal(|ui| {
        if ui
            .add_enabled(
                uc.dialog.opt_in && !uc.checking,
                egui::Button::new(catalog.get("update-check-now").unwrap_or("Check Now")),
            )
            .clicked()
        {
            out = Some(DialogAction::CheckUpdatesNow);
        }
        if catalog.format_into("update-current-version", &[("version", &cur_str)], &mut buf) {
            ui.label(&buf);
        } else {
            ui.label(format!("Current version: {cur_str}"));
        }
    });

    ui.separator();
    if uc.checking {
        ui.label(
            catalog
                .get("dlg-update-checking")
                .unwrap_or("Checking GitHub Releases..."),
        );
    } else {
        match &uc.dialog.status {
            None => {
                ui.label(
                    catalog
                        .get("update-not-checked")
                        .unwrap_or("No update check performed yet."),
                );
            }
            Some(Err(err)) => {
                if catalog.format_into("update-error", &[("error", err)], &mut buf) {
                    ui.colored_label(rgba(palette.error), &buf);
                } else {
                    ui.colored_label(
                        rgba(palette.error),
                        format!("Unable to check updates: {err}"),
                    );
                }
            }
            Some(Ok(UpdateStatus::UpToDate { .. })) => {
                ui.colored_label(
                    rgba(palette.grid_cps_ok),
                    catalog
                        .get("update-up-to-date")
                        .unwrap_or("You are running the latest version."),
                );
            }
            Some(Ok(UpdateStatus::UpdateAvailable { latest, .. })) => {
                let ver_label = if latest.name.is_empty() || latest.name == latest.tag_name {
                    latest.tag_name.clone()
                } else {
                    format!("{} ({})", latest.name, latest.tag_name)
                };
                if catalog.format_into("update-available", &[("version", &ver_label)], &mut buf) {
                    ui.strong(&buf);
                } else {
                    ui.strong(format!("New version available: {ver_label}"));
                }
                if latest.html_url.starts_with("https://") || latest.html_url.starts_with("http://")
                {
                    ui.hyperlink_to(
                        catalog
                            .get("update-open-release")
                            .unwrap_or("Open GitHub Release"),
                        &latest.html_url,
                    );
                }
                ScrollArea::vertical()
                    .id_salt("update_notes_scroll")
                    .max_height(160.0)
                    .show(ui, |ui| {
                        ui.label(&latest.body);
                    });
            }
        }
    }

    ui.add_space(6.0);
    let close_lbl = catalog.get("btn-close").unwrap_or("Close");
    if ui_theme::dialog_footer_buttons(ui, [(close_lbl, true, true)])[0] {
        out = Some(DialogAction::Close);
    }
    out
}
