//! Part 3 modal dialogs (`Select`, `Transform Framerate`, `Frame Accuracy Check`,
//! and async opt-in `Check for Updates`).

use crate::hud::{cyber_card, cyber_well};
use crate::properties_help::HelpTopic;
use crate::{
    ActiveDialog, DialogAction, DialogHostState, focus_first_on_open, labeled_drag_info,
    reserved_status_slot,
};
use dialogs_model::{DialogFieldKind, SelectActionKind, SelectMatchKind, ValidationError};
use egui::{ComboBox, DragValue, Margin, RichText, ScrollArea, TextEdit, Ui, Vec2};
use i18n_catalog::Catalog;
use theme::Palette;
use ui_theme::{paint_cyber_elevation_edges, rgba, snap_rect_px};
use version_check::{SemVer, SemVerWithPre, UpdateDialogState, UpdateStatus};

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
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)]
pub struct TransformFramerateDialogState {
    pub input_fps: f64,
    pub output_fps: f64,
    pub video_fps: Option<f64>,
    pub has_video_vfr: bool,
    pub use_video_vfr_input: bool,
    pub use_video_vfr_output: bool,
    input_fps_bits: Option<u64>,
    input_fps_lbl: String,
    output_fps_bits: Option<u64>,
    output_fps_lbl: String,
}

impl PartialEq for TransformFramerateDialogState {
    fn eq(&self, other: &Self) -> bool {
        self.input_fps == other.input_fps
            && self.output_fps == other.output_fps
            && self.video_fps == other.video_fps
            && self.has_video_vfr == other.has_video_vfr
            && self.use_video_vfr_input == other.use_video_vfr_input
            && self.use_video_vfr_output == other.use_video_vfr_output
    }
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
            input_fps_bits: None,
            input_fps_lbl: String::with_capacity(12),
            output_fps_bits: None,
            output_fps_lbl: String::with_capacity(12),
        }
    }
}

impl TransformFramerateDialogState {
    /// Synchronizes loaded video FPS / VFR capability, clearing hidden VFR flags whenever
    /// the current source has no VFR timecodes so the FPS numeric inputs never stay locked.
    pub fn sync_video(&mut self, video_fps: Option<f64>, has_video_vfr: bool) {
        self.video_fps = video_fps;
        self.has_video_vfr = has_video_vfr;
        if !has_video_vfr {
            self.use_video_vfr_input = false;
            self.use_video_vfr_output = false;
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
#[derive(Debug, Clone, Default)]
pub struct FrameCheckDialogState {
    pub video_loaded: bool,
    pub checking: bool,
    pub has_run: bool,
    pub checked_events: usize,
    pub checked_boundaries: usize,
    pub mismatches: Vec<FrameCheckRow>,
    pub error: Option<String>,
    pub generation: u64,
    summary_cache_key: Option<(u64, usize, usize, i18n_catalog::Locale)>,
    row_cache_key: Option<(u64, usize)>,
    summary_buf: String,
    row_line_bufs: Vec<String>,
    row_frame_bufs: Vec<String>,
}

impl PartialEq for FrameCheckDialogState {
    fn eq(&self, other: &Self) -> bool {
        self.video_loaded == other.video_loaded
            && self.checking == other.checking
            && self.has_run == other.has_run
            && self.checked_events == other.checked_events
            && self.checked_boundaries == other.checked_boundaries
            && self.mismatches == other.mismatches
            && self.error == other.error
    }
}

/// UI state for `Help -> Check for Updates...` (`version-check`), keeping network checks
/// opt-in and asynchronous off the UI thread.
#[derive(Debug, Clone)]
pub struct UpdateCheckerUiState {
    /// Exclusive stable-tag eligibility floor, not the displayed beta's version.
    pub current: SemVerWithPre,
    pub dialog: UpdateDialogState,
    pub checking: bool,
    current_str: String,
    status_buf: String,
}

impl Default for UpdateCheckerUiState {
    fn default() -> Self {
        // No published beta-to-SemVer mapping. Preserve the existing stable-only
        // feed boundary independently of both the display label and this UI crate.
        const STABLE_TAG_FLOOR: SemVer = SemVer {
            major: 0,
            minor: 1,
            patch: 0,
        };
        let current_str = format!("{} {}", crate::APP_NAME, crate::APP_VERSION_LABEL);
        Self {
            current: SemVerWithPre::stable(STABLE_TAG_FLOOR),
            dialog: UpdateDialogState::default(),
            checking: false,
            current_str,
            status_buf: String::with_capacity(96),
        }
    }
}

/// Renders the remade Aegisub-style `Select` dialog (`~360x495`, 5 compact Tier 2 Cyber-HUD
/// cards, 4 equal footer buttons `[OK][Cancel][Apply][Help]`).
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
    ui.spacing_mut().item_spacing.y = 2.5;

    let compact_card = |ui: &mut Ui, title: &str, body: &mut dyn FnMut(&mut Ui)| {
        let mut frame = ui_theme::cyber_card_frame(palette);
        frame.inner_margin = Margin::symmetric(8, 4);
        let resp = frame.show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui_theme::paint_cyber_section_header(ui, palette, title);
            ui.add_space(2.0);
            body(ui);
        });
        let ppp = ui.ctx().pixels_per_point();
        paint_cyber_elevation_edges(
            ui.painter(),
            snap_rect_px(resp.response.rect, ppp),
            palette,
            2,
            4.0,
        );
    };

    // 1. Match
    let match_hdr = catalog.get("dlg-select-group-match").unwrap_or("Match");
    compact_card(ui, match_hdr, &mut |ui| {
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
    compact_card(ui, mode_hdr, &mut |ui| {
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
    compact_card(ui, field_hdr, &mut |ui| {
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
    compact_card(ui, kinds_hdr, &mut |ui| {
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
    compact_card(ui, action_hdr, &mut |ui| {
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

    let val_res = d.validate();
    let valid = val_res.is_ok();
    let err_msg = val_res.err().map(|e| match e {
        ValidationError::InvalidRegex => catalog
            .get("dlg-find-invalid-regex")
            .unwrap_or("Invalid regular expression.")
            .to_owned(),
        other => other.to_string(),
    });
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
    let (fps, use_vfr, fps_bits_cache, fps_lbl_cache) = if is_input {
        (
            &mut tf.input_fps,
            &mut tf.use_video_vfr_input,
            &mut tf.input_fps_bits,
            &mut tf.input_fps_lbl,
        )
    } else {
        (
            &mut tf.output_fps,
            &mut tf.use_video_vfr_output,
            &mut tf.output_fps_bits,
            &mut tf.output_fps_lbl,
        )
    };
    let bits = fps.to_bits();
    if *fps_bits_cache != Some(bits) {
        use std::fmt::Write as _;
        fps_lbl_cache.clear();
        let _ = write!(fps_lbl_cache, "{fps:.3}");
        *fps_bits_cache = Some(bits);
    }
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
            .on_hover_ui(|ui| {
                ui.label(format!("{fps:.6} fps"));
            });
        dv.widget_info(|| labeled_drag_info(!*use_vfr, *fps, label));

        ComboBox::from_id_salt(id_salt)
            .width(120.0)
            .selected_text(fps_lbl_cache.as_str())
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
    palette: &Palette,
    catalog: &Catalog,
) -> Option<DialogAction> {
    let mut out = None;
    let tf = &mut host.transform_fps;
    if !tf.has_video_vfr {
        tf.use_video_vfr_input = false;
        tf.use_video_vfr_output = false;
    }

    cyber_card(
        ui,
        palette,
        catalog
            .get("dlg-tfps-title")
            .unwrap_or("Transform Framerate"),
        |ui| {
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
            ui.add(
                egui::Label::new(
                    RichText::new(
                        catalog.get("dlg-tfps-summary").unwrap_or(
                            r"Scales event Start/End timestamps and \t(...) / \move(...) / \fad(...) time tags atomically.",
                        ),
                    )
                    .small()
                    .color(rgba(palette.text_secondary)),
                )
                .wrap(),
            );
        },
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

fn sync_frame_check_cache(fc: &mut FrameCheckDialogState, catalog: &Catalog) {
    use std::fmt::Write as _;

    let sum_key = (
        fc.generation,
        fc.checked_boundaries,
        fc.mismatches.len(),
        catalog.locale(),
    );
    if fc.summary_cache_key != Some(sum_key) {
        let mut cnt_buf = [0u8; 24];
        let cnt_str = {
            fc.summary_buf.clear();
            let _ = write!(fc.summary_buf, "{}", fc.checked_boundaries);
            let n = fc.summary_buf.len().min(cnt_buf.len());
            cnt_buf[..n].copy_from_slice(&fc.summary_buf.as_bytes()[..n]);
            std::str::from_utf8(&cnt_buf[..n]).unwrap_or("")
        };
        fc.summary_buf.clear();
        if fc.mismatches.is_empty() {
            if !catalog.format_into(
                "dlg-frame-check-clean",
                &[("count", cnt_str)],
                &mut fc.summary_buf,
            ) {
                let _ = write!(
                    fc.summary_buf,
                    "Clean: verified {} event boundary frames with 0 mismatches.",
                    fc.checked_boundaries
                );
            }
        } else {
            let mut mm_stack = String::with_capacity(16);
            let _ = write!(mm_stack, "{}", fc.mismatches.len());
            if !catalog.format_into(
                "dlg-frame-check-mismatches",
                &[("count", cnt_str), ("mismatches", mm_stack.as_str())],
                &mut fc.summary_buf,
            ) {
                fc.summary_buf.clear();
                let _ = write!(
                    fc.summary_buf,
                    "Checked {} boundary frames: {} mismatch(es) found.",
                    fc.checked_boundaries,
                    fc.mismatches.len()
                );
            }
        }
        fc.summary_cache_key = Some(sum_key);
    }
    let row_key = (fc.generation, fc.mismatches.len());
    if fc.row_cache_key != Some(row_key) || fc.row_line_bufs.len() != fc.mismatches.len() {
        fc.row_line_bufs.clear();
        fc.row_frame_bufs.clear();
        for row in &fc.mismatches {
            fc.row_line_bufs.push(row.line_num.to_string());
            fc.row_frame_bufs.push(row.frame.to_string());
        }
        fc.row_cache_key = Some(row_key);
    }
}

/// Renders `Video -> Check Frame Accuracy...` (`frame-check`).
pub(crate) fn show_frame_check_dialog(
    ui: &mut Ui,
    host: &mut DialogHostState,
    palette: &Palette,
    catalog: &Catalog,
) -> Option<DialogAction> {
    let mut out = None;
    let fc = &mut host.frame_check;

    cyber_card(
        ui,
        palette,
        catalog
            .get("dlg-frame-check-title")
            .unwrap_or("Frame Accuracy Check"),
        |ui| {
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
                sync_frame_check_cache(fc, catalog);
                let col = if fc.mismatches.is_empty() {
                    rgba(palette.grid_cps_ok)
                } else {
                    rgba(palette.warning)
                };
                ui.colored_label(col, fc.summary_buf.as_str());
            }
        },
    );

    ui.add_space(6.0);
    if !fc.mismatches.is_empty() {
        sync_frame_check_cache(fc, catalog);
        let col_line = catalog.get("dlg-frame-check-col-line").unwrap_or("Line");
        let col_bound = catalog
            .get("dlg-frame-check-col-bound")
            .unwrap_or("Boundary");
        let col_frame = catalog.get("dlg-frame-check-col-frame").unwrap_or("Frame");
        let col_verdict = catalog
            .get("dlg-frame-check-col-verdict")
            .unwrap_or("Verdict");
        cyber_well(ui, palette, |ui| {
            ScrollArea::vertical()
                .id_salt("frame_check_mismatches_scroll")
                .max_height(210.0)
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
                            for (idx, row) in fc.mismatches.iter().enumerate() {
                                ui.label(fc.row_line_bufs.get(idx).map_or("", String::as_str));
                                ui.label(&row.boundary);
                                ui.label(fc.row_frame_bufs.get(idx).map_or("", String::as_str));
                                ui.label(&row.verdict);
                                ui.end_row();
                            }
                        });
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

fn show_update_status_body(
    ui: &mut Ui,
    uc: &mut UpdateCheckerUiState,
    palette: &Palette,
    catalog: &Catalog,
) {
    use std::fmt::Write as _;

    let buf = &mut uc.status_buf;
    if uc.checking {
        ui.label(
            catalog
                .get("dlg-update-checking")
                .unwrap_or("Checking GitHub Releases..."),
        );
        return;
    }
    match &uc.dialog.status {
        None => {
            ui.label(
                catalog
                    .get("update-not-checked")
                    .unwrap_or("No update check performed yet."),
            );
        }
        Some(Err(err)) => {
            buf.clear();
            if catalog.format_into("update-error", &[("error", err)], buf) {
                ui.colored_label(rgba(palette.error), buf.as_str());
            } else {
                buf.clear();
                let _ = write!(buf, "Unable to check updates: {err}");
                ui.colored_label(rgba(palette.error), buf.as_str());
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
            buf.clear();
            if latest.name.is_empty() || latest.name == latest.tag_name {
                buf.push_str(&latest.tag_name);
            } else {
                let _ = write!(buf, "{} ({})", latest.name, latest.tag_name);
            }
            let ver_owned = buf.clone();
            buf.clear();
            if catalog.format_into("update-available", &[("version", ver_owned.as_str())], buf) {
                ui.strong(buf.as_str());
            } else {
                buf.clear();
                let _ = write!(buf, "New version available: {ver_owned}");
                ui.strong(buf.as_str());
            }
            if latest.html_url.starts_with("https://") || latest.html_url.starts_with("http://") {
                ui.hyperlink_to(
                    catalog
                        .get("update-open-release")
                        .unwrap_or("Open GitHub Release"),
                    &latest.html_url,
                );
            }
            cyber_well(ui, palette, |ui| {
                ScrollArea::vertical()
                    .id_salt("update_notes_scroll")
                    .max_height(150.0)
                    .show(ui, |ui| {
                        ui.label(&latest.body);
                    });
            });
        }
    }
}

/// Renders `Help -> Check for Updates...` backed by `version-check` (non-blocking opt-in check).
pub(crate) fn show_update_checker_dialog(
    ui: &mut Ui,
    host: &mut DialogHostState,
    palette: &Palette,
    catalog: &Catalog,
) -> Option<DialogAction> {
    use std::fmt::Write as _;

    let mut out = None;
    let uc = &mut host.update_checker;

    cyber_card(
        ui,
        palette,
        catalog.get("update-title").unwrap_or("Check for Updates"),
        |ui| {
            ui.checkbox(
                &mut uc.dialog.opt_in,
                catalog
                    .get("update-opt-in")
                    .unwrap_or("Enable optional update checks (GitHub Releases)"),
            );
            ui.add_space(4.0);

            let buf = &mut uc.status_buf;
            let cur_str = uc.current_str.as_str();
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
                buf.clear();
                if catalog.format_into("update-current-version", &[("version", cur_str)], buf) {
                    ui.label(buf.as_str());
                } else {
                    buf.clear();
                    let _ = write!(buf, "Current version: {cur_str}");
                    ui.label(buf.as_str());
                }
            });

            ui.add_space(4.0);
            show_update_status_body(ui, uc, palette, catalog);
        },
    );

    ui.add_space(6.0);
    let close_lbl = catalog.get("btn-close").unwrap_or("Close");
    if ui_theme::dialog_footer_buttons(ui, [(close_lbl, true, true)])[0] {
        out = Some(DialogAction::Close);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use i18n_catalog::{Catalog, Locale};

    #[test]
    fn frame_check_cache_invalidates_when_generation_changes_with_equal_len() {
        let cat = Catalog::for_locale(Locale::En);
        let mut fc = FrameCheckDialogState {
            video_loaded: true,
            has_run: true,
            checked_boundaries: 4,
            generation: 1,
            mismatches: vec![FrameCheckRow {
                line_num: 1,
                boundary: "start".to_owned(),
                frame: 12,
                verdict: "off".to_owned(),
            }],
            ..Default::default()
        };
        sync_frame_check_cache(&mut fc, &cat);
        assert_eq!(fc.row_line_bufs, vec!["1"]);
        assert_eq!(fc.row_frame_bufs, vec!["12"]);

        fc.generation = 2;
        fc.mismatches[0].line_num = 7;
        fc.mismatches[0].frame = 99;
        sync_frame_check_cache(&mut fc, &cat);
        assert_eq!(fc.row_line_bufs, vec!["7"]);
        assert_eq!(fc.row_frame_bufs, vec!["99"]);
    }

    #[test]
    fn transform_framerate_clears_hidden_vfr_flags_when_switching_to_cfr_video() {
        let cat = Catalog::for_locale(Locale::En);
        let pal = theme::palette(theme::ThemeSpec::Dark);
        let cmds = commands::CommandRegistry::new_default();
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
        let mut host = DialogHostState::new();
        host.open = Some(crate::ActiveDialog::TransformFramerate);
        host.transform_fps.sync_video(Some(23.976), true);
        host.transform_fps.use_video_vfr_input = true;
        host.transform_fps.use_video_vfr_output = true;

        // Switching to a CFR video must clear both hidden VFR checkboxes and unlock FPS edits.
        host.transform_fps.sync_video(Some(25.0), false);
        assert!(!host.transform_fps.use_video_vfr_input);
        assert!(!host.transform_fps.use_video_vfr_output);

        // Even if a caller toggled `has_video_vfr = false` directly without `sync_video`,
        // rendering the dialog clears stale hidden flags immediately.
        host.transform_fps.use_video_vfr_input = true;
        host.transform_fps.use_video_vfr_output = true;
        let state = std::rc::Rc::new(std::cell::RefCell::new((
            host,
            settings::AppSettings::default(),
        )));
        let state_ui = std::rc::Rc::clone(&state);
        let mut inited = false;
        let mut h = egui_kittest::Harness::builder()
            .with_size(crate::ActiveDialog::TransformFramerate.default_size())
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                if !inited {
                    ui.ctx().set_fonts(fonts.clone());
                    inited = true;
                }
                let mut g = state_ui.borrow_mut();
                let (ref mut host, ref mut settings) = *g;
                let _ = crate::show_active_dialog(ui, host, settings, &cmds, None, &pal, &cat);
            });
        h.run();
        assert!(!state.borrow().0.transform_fps.use_video_vfr_input);
        assert!(!state.borrow().0.transform_fps.use_video_vfr_output);
    }

    #[test]
    fn select_lines_disables_ok_and_apply_on_invalid_regex() {
        use egui_kittest::kittest::{NodeT as _, Queryable as _};

        let cat = Catalog::for_locale(Locale::En);
        let pal = theme::palette(theme::ThemeSpec::Dark);
        let cmds = commands::CommandRegistry::new_default();
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
        let mut host = DialogHostState::new();
        host.open = Some(crate::ActiveDialog::SelectLines);
        host.models.select_lines.mode = SelectMatchKind::Regex;
        host.models.select_lines.pattern = "[unclosed".to_owned();

        let state = std::rc::Rc::new(std::cell::RefCell::new((
            host,
            settings::AppSettings::default(),
        )));
        let state_ui = std::rc::Rc::clone(&state);
        let mut inited = false;
        let mut h = egui_kittest::Harness::builder()
            .with_size(crate::ActiveDialog::SelectLines.default_size())
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                if !inited {
                    ui.ctx().set_fonts(fonts.clone());
                    inited = true;
                }
                let mut g = state_ui.borrow_mut();
                let (ref mut host, ref mut settings) = *g;
                let _ = crate::show_active_dialog(ui, host, settings, &cmds, None, &pal, &cat);
            });
        h.run();
        assert!(h.query_by_label("Invalid regular expression.").is_some());
        assert!(h.get_by_label("OK").accesskit_node().is_disabled());
        assert!(h.get_by_label("Apply").accesskit_node().is_disabled());
    }

    #[test]
    fn update_checker_displays_beta18_brand_version() {
        use egui_kittest::kittest::Queryable as _;

        let cat = Catalog::for_locale(Locale::En);
        let pal = theme::palette(theme::ThemeSpec::Dark);
        let cmds = commands::CommandRegistry::new_default();
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
        let mut host = DialogHostState::new();
        host.open = Some(crate::ActiveDialog::UpdateChecker);
        let mut settings = settings::AppSettings::default();
        let mut inited = false;
        let mut h = egui_kittest::Harness::builder()
            .with_size(crate::ActiveDialog::UpdateChecker.default_size())
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                if !inited {
                    ui.ctx().set_fonts(fonts.clone());
                    inited = true;
                }
                let _ = crate::show_active_dialog(
                    ui,
                    &mut host,
                    &mut settings,
                    &cmds,
                    None,
                    &pal,
                    &cat,
                );
            });
        h.run();
        assert!(
            h.query_by_label("Current version: HLouisSub Beta 18")
                .is_some(),
            "Check for Updates must display the product label, not the UI crate version"
        );
    }
}
