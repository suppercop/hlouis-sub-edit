//! YCbCr Matrix mismatch detection and prompt dialog (`src/video_controller.cpp`).

use ass_core::{EditCommand, ScriptFile};
use egui::{Grid, RichText, Ui};
use i18n_catalog::Catalog;
use script_props::{ScriptProperties, YCbCrMatrix, YCbCrMismatchDecision, check_ycbcr_mismatch};

/// Details of a detected `YCbCr Matrix` mismatch between the script header and loaded video.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct YCbCrMismatchInfo {
    pub script_matrix: YCbCrMatrix,
    pub video_matrix: YCbCrMatrix,
    pub script_res: String,
    pub video_res: String,
}

impl Default for YCbCrMismatchInfo {
    fn default() -> Self {
        Self {
            script_matrix: YCbCrMatrix::Tv601,
            video_matrix: YCbCrMatrix::Tv709,
            script_res: "1280 x 720".to_owned(),
            video_res: "1920 x 1080".to_owned(),
        }
    }
}

/// Checks whether `script`'s `YCbCr Matrix` header conflicts with `video_matrix`,
/// delegating the mismatch decision to [`script_props::check_ycbcr_mismatch`].
#[must_use]
pub fn detect_ycbcr_mismatch(
    script: &ScriptFile,
    video_matrix: YCbCrMatrix,
    video_w: u32,
    video_h: u32,
) -> Option<YCbCrMismatchInfo> {
    let props = ScriptProperties::from_script(script);
    let (script_matrix, resolved_video_matrix) = match check_ycbcr_mismatch(&props, video_matrix) {
        YCbCrMismatchDecision::NoAction => return None,
        YCbCrMismatchDecision::SetHeader(vm) => (YCbCrMatrix::None, vm),
        YCbCrMismatchDecision::PromptUser {
            script_matrix,
            video_matrix,
        } => (script_matrix, video_matrix),
    };
    Some(YCbCrMismatchInfo {
        script_matrix,
        video_matrix: resolved_video_matrix,
        script_res: format!("{} x {}", props.play_res_x, props.play_res_y),
        video_res: format!("{video_w} x {video_h}"),
    })
}

/// Builds an atomic, undoable [`EditCommand::SetScriptInfo`] updating `YCbCr Matrix` in `[Script Info]`.
#[must_use]
pub fn build_set_ycbcr_command(script: &ScriptFile, matrix: YCbCrMatrix) -> EditCommand {
    let before = script
        .script_info()
        .and_then(|info| info.get("YCbCr Matrix"))
        .map(ToOwned::to_owned);
    EditCommand::SetScriptInfo {
        key: "YCbCr Matrix".to_owned(),
        before,
        after: Some(matrix.as_str().to_owned()),
    }
}

/// Outcome emitted by [`show_ycbcr_mismatch`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum YCbCrMismatchAction {
    None,
    /// Update `YCbCr Matrix` header in `[Script Info]` to match the loaded video.
    SetHeaderToVideo(YCbCrMatrix),
    /// Set `YCbCr Matrix` header to `None`.
    SetHeaderNone,
    /// Keep the script header unchanged and close the prompt.
    KeepScript,
}

/// Renders the YCbCr Matrix Mismatch prompt into `ui`.
pub fn show_ycbcr_mismatch(
    ui: &mut Ui,
    info: &YCbCrMismatchInfo,
    catalog: &Catalog,
) -> YCbCrMismatchAction {
    let mut action = YCbCrMismatchAction::None;

    ui.colored_label(
        ui.visuals().warn_fg_color,
        RichText::new(
            catalog
                .get("prompt-ycbcr-mismatch-title")
                .unwrap_or("The script's YCbCr Matrix does not match the loaded video."),
        )
        .strong(),
    );
    ui.label(catalog.get("dlg-ycbcr-mismatch-desc").unwrap_or(
        "Rendered subtitle colours may differ from expectations unless the header matches.",
    ));
    ui.separator();

    Grid::new("hlouis_ycbcr_mismatch_grid")
        .num_columns(2)
        .spacing([14.0, 6.0])
        .show(ui, |ui| {
            ui.label(
                RichText::new(
                    catalog
                        .get("dlg-ycbcr-script-matrix")
                        .unwrap_or("Script YCbCr Matrix:"),
                )
                .strong(),
            );
            ui.label(info.script_matrix.as_str());
            ui.end_row();

            ui.label(
                RichText::new(
                    catalog
                        .get("dlg-ycbcr-video-matrix")
                        .unwrap_or("Video YCbCr Matrix:"),
                )
                .strong(),
            );
            ui.label(info.video_matrix.as_str());
            ui.end_row();

            ui.label(
                RichText::new(
                    catalog
                        .get("dlg-ycbcr-res-pair")
                        .unwrap_or("Script / Video Res:"),
                )
                .strong(),
            );
            let vs = catalog.get("dlg-ycbcr-vs").unwrap_or("vs");
            ui.label(format!("{}  {vs}  {}", info.script_res, info.video_res));
            ui.end_row();
        });

    ui.separator();
    ui.horizontal_wrapped(|ui| {
        let mut set_btn = String::new();
        if !catalog.format_into(
            "dlg-ycbcr-set-header",
            &[("matrix", info.video_matrix.as_str())],
            &mut set_btn,
        ) {
            set_btn = format!("Set Header to {}", info.video_matrix.as_str());
        }
        if ui.button(set_btn).clicked() {
            action = YCbCrMismatchAction::SetHeaderToVideo(info.video_matrix);
        }
        if ui
            .button(catalog.get("dlg-ycbcr-set-none").unwrap_or("Set to None"))
            .clicked()
        {
            action = YCbCrMismatchAction::SetHeaderNone;
        }
        if ui
            .button(
                catalog
                    .get("prompt-res-mismatch-ignore")
                    .or_else(|| catalog.get("btn-cancel"))
                    .unwrap_or("Keep Current"),
            )
            .clicked()
        {
            action = YCbCrMismatchAction::KeepScript;
        }
    });

    action
}
