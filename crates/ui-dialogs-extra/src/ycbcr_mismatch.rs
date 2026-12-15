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

impl YCbCrMismatchInfo {
    /// Returns `true` when `script_res` and `video_res` represent differing non-empty resolutions.
    #[must_use]
    pub fn has_resolution_mismatch(&self) -> bool {
        fn parse_pair(raw: &str) -> Option<(u32, u32)> {
            let clean = raw.replace('×', "x");
            let (w, h) = clean.split_once('x')?;
            let w = w.trim().parse::<u32>().ok().filter(|&v| v > 0)?;
            let h = h.trim().parse::<u32>().ok().filter(|&v| v > 0)?;
            Some((w, h))
        }
        match (parse_pair(&self.script_res), parse_pair(&self.video_res)) {
            (Some(a), Some(b)) => a != b,
            _ => {
                !self.script_res.trim().is_empty()
                    && !self.video_res.trim().is_empty()
                    && self.script_res.trim() != self.video_res.trim()
            }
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

/// Unified outcome emitted by [`show_mismatch_prompt`] covering both `YCbCr Matrix`
/// and script/video resolution mismatches (`H00-08`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MismatchPromptAction {
    None,
    /// Update `YCbCr Matrix` header in `[Script Info]` to match the loaded video.
    SetHeaderToVideo(YCbCrMatrix),
    /// Set `YCbCr Matrix` header to `None`.
    SetHeaderNone,
    /// Resample script coordinates/styles to match the loaded video resolution.
    ResampleToVideo,
    /// Update script `PlayResX`/`PlayResY` (and YCbCr when applicable) header without resampling.
    MatchHeaderResolution,
    /// Keep the script unchanged and close the prompt.
    KeepScript,
}

/// Renders the YCbCr Matrix Mismatch prompt into `ui`.
pub fn show_ycbcr_mismatch(
    ui: &mut Ui,
    info: &YCbCrMismatchInfo,
    catalog: &Catalog,
) -> YCbCrMismatchAction {
    match show_mismatch_prompt_inner(ui, info, catalog, false) {
        MismatchPromptAction::None => YCbCrMismatchAction::None,
        MismatchPromptAction::SetHeaderToVideo(mat) => YCbCrMismatchAction::SetHeaderToVideo(mat),
        MismatchPromptAction::SetHeaderNone => YCbCrMismatchAction::SetHeaderNone,
        MismatchPromptAction::KeepScript
        | MismatchPromptAction::ResampleToVideo
        | MismatchPromptAction::MatchHeaderResolution => YCbCrMismatchAction::KeepScript,
    }
}

/// Renders the combined Resolution + `YCbCr Matrix` mismatch prompt (`H00-08`), exposing
/// `"Resample Script"` and `"Update Header Only"` resolution actions alongside YCbCr options.
#[must_use]
pub fn show_mismatch_prompt(
    ui: &mut Ui,
    info: &YCbCrMismatchInfo,
    catalog: &Catalog,
) -> MismatchPromptAction {
    show_mismatch_prompt_inner(ui, info, catalog, true)
}

fn show_mismatch_info_grid(ui: &mut Ui, info: &YCbCrMismatchInfo, catalog: &Catalog) {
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
            ui.label(if info.video_matrix == YCbCrMatrix::None {
                catalog.get("dlg-video-color-unknown").unwrap_or("Unknown")
            } else {
                info.video_matrix.as_str()
            });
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
}

fn show_mismatch_prompt_inner(
    ui: &mut Ui,
    info: &YCbCrMismatchInfo,
    catalog: &Catalog,
    include_resolution_actions: bool,
) -> MismatchPromptAction {
    crate::hud::cyber_card_visuals(ui, "", |ui| {
        let res_differs = include_resolution_actions && info.has_resolution_mismatch();
        if res_differs {
            let mut res_msg = String::new();
            if !catalog.format_into(
                "prompt-res-mismatch-body",
                &[
                    ("script_res", info.script_res.as_str()),
                    ("video_res", info.video_res.as_str()),
                ],
                &mut res_msg,
            ) {
                res_msg = format!(
                    "Script resolution ({}) differs from video ({}). Resample script?",
                    info.script_res, info.video_res
                );
            }
            ui.colored_label(ui.visuals().warn_fg_color, RichText::new(res_msg).strong());
        } else {
            ui.colored_label(
                ui.visuals().warn_fg_color,
                RichText::new(
                    catalog
                        .get("prompt-ycbcr-mismatch-title")
                        .unwrap_or("The script's YCbCr Matrix does not match the loaded video."),
                )
                .strong(),
            );
        }
        if info.video_matrix == YCbCrMatrix::None {
            ui.label(
                catalog
                    .get("status-video-color-unknown")
                    .unwrap_or("Video matrix or range unknown. Script colors unchanged."),
            );
        } else {
            ui.label(catalog.get("dlg-ycbcr-mismatch-desc").unwrap_or(
                "Rendered subtitle colours may differ from expectations unless the header matches.",
            ));
        }
        ui.add_space(4.0);
        crate::hud::cyber_well_visuals(ui, |ui| {
            show_mismatch_info_grid(ui, info, catalog);
        });
    });

    let res_differs = include_resolution_actions && info.has_resolution_mismatch();
    show_mismatch_footer(ui, info, catalog, res_differs)
}

fn show_mismatch_footer(
    ui: &mut Ui,
    info: &YCbCrMismatchInfo,
    catalog: &Catalog,
    res_differs: bool,
) -> MismatchPromptAction {
    let mut set_btn = String::new();
    if !catalog.format_into(
        "dlg-ycbcr-set-header",
        &[("matrix", info.video_matrix.as_str())],
        &mut set_btn,
    ) {
        set_btn = format!("Set Header to {}", info.video_matrix.as_str());
    }
    let none_lbl = catalog.get("dlg-ycbcr-set-none").unwrap_or("Set to None");
    let keep_lbl = catalog
        .get("prompt-res-mismatch-ignore")
        .or_else(|| catalog.get("btn-cancel"))
        .unwrap_or("Keep As Is");

    let unknown = info.video_matrix == YCbCrMatrix::None;
    let mut action = MismatchPromptAction::None;
    if res_differs {
        let resample_lbl = catalog
            .get("prompt-res-mismatch-resample")
            .unwrap_or("Resample Script");
        let header_lbl = catalog
            .get("prompt-res-mismatch-set-header")
            .unwrap_or("Update Header Only");
        let [res_c, hdr_c, set_c, none_c, keep_c] = if unknown {
            let [res, header, keep] = ui_theme::dialog_footer_buttons(
                ui,
                [
                    (resample_lbl, true, true),
                    (header_lbl, true, false),
                    (keep_lbl, true, false),
                ],
            );
            [res, header, false, false, keep]
        } else {
            ui_theme::dialog_footer_buttons(
                ui,
                [
                    (resample_lbl, true, true),
                    (header_lbl, true, false),
                    (set_btn.as_str(), true, false),
                    (none_lbl, true, false),
                    (keep_lbl, true, false),
                ],
            )
        };
        if res_c {
            action = MismatchPromptAction::ResampleToVideo;
        } else if hdr_c {
            action = MismatchPromptAction::MatchHeaderResolution;
        } else if set_c {
            action = MismatchPromptAction::SetHeaderToVideo(info.video_matrix);
        } else if none_c {
            action = MismatchPromptAction::SetHeaderNone;
        } else if keep_c {
            action = MismatchPromptAction::KeepScript;
        }
    } else if unknown {
        if ui_theme::dialog_footer_buttons(ui, [(keep_lbl, true, true)])[0] {
            action = MismatchPromptAction::KeepScript;
        }
    } else {
        let [set_c, none_c, keep_c] = ui_theme::dialog_footer_buttons(
            ui,
            [
                (set_btn.as_str(), true, true),
                (none_lbl, true, false),
                (keep_lbl, true, false),
            ],
        );
        if set_c {
            action = MismatchPromptAction::SetHeaderToVideo(info.video_matrix);
        } else if none_c {
            action = MismatchPromptAction::SetHeaderNone;
        } else if keep_c {
            action = MismatchPromptAction::KeepScript;
        }
    }

    action
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable as _;
    use i18n_catalog::Locale;

    #[test]
    fn w23_sar_unknown_color_offers_only_geometry_or_keep() {
        let info = YCbCrMismatchInfo {
            video_matrix: YCbCrMatrix::None,
            script_matrix: YCbCrMatrix::Pc709,
            script_res: "1920x1080".to_owned(),
            video_res: "320x180".to_owned(),
        };
        let cat = Catalog::for_locale(Locale::En);
        let mut h = Harness::builder()
            .with_size(egui::vec2(640.0, 260.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let _ = show_mismatch_prompt(ui, &info, &cat);
            });
        h.run();
        for label in [
            "Unknown",
            "Resample Script",
            "Update Header Only",
            "Keep As Is",
        ] {
            assert!(h.query_by_label(label).is_some(), "{label}");
        }
        for label in ["Set Header to None", "Set to None"] {
            assert!(h.query_by_label(label).is_none(), "{label}");
        }
    }

    #[test]
    fn mismatch_prompt_exposes_resample_and_header_resolution_buttons_on_res_mismatch() {
        let info = YCbCrMismatchInfo {
            script_matrix: YCbCrMatrix::Tv601,
            video_matrix: YCbCrMatrix::Tv709,
            script_res: "1280 x 720".to_owned(),
            video_res: "1920 x 1080".to_owned(),
        };
        assert!(info.has_resolution_mismatch());

        let cat = Catalog::for_locale(Locale::En);
        let picked = std::rc::Rc::new(std::cell::Cell::new(MismatchPromptAction::None));
        let picked_ui = std::rc::Rc::clone(&picked);
        let mut h = Harness::builder()
            .with_size(egui::vec2(520.0, 260.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let act = show_mismatch_prompt(ui, &info, &cat);
                if act != MismatchPromptAction::None {
                    picked_ui.set(act);
                }
            });
        h.run();
        assert!(h.query_by_label("Resample Script").is_some());
        assert!(h.query_by_label("Update Header Only").is_some());
        assert!(h.query_by_label("Keep As Is").is_some());
        h.get_by_label("Resample Script").click();
        h.run();
        assert_eq!(picked.get(), MismatchPromptAction::ResampleToVideo);
    }

    #[test]
    fn mismatch_prompt_places_all_footer_buttons_on_one_horizontal_row() {
        let info = YCbCrMismatchInfo {
            script_matrix: YCbCrMatrix::Tv601,
            video_matrix: YCbCrMatrix::Tv709,
            script_res: "1280 x 720".to_owned(),
            video_res: "1920 x 1080".to_owned(),
        };
        let cat = Catalog::for_locale(Locale::En);
        let mut h = Harness::builder()
            .with_size(egui::vec2(640.0, 240.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let _ = show_mismatch_prompt(ui, &info, &cat);
            });
        h.run();

        let labels = [
            "Resample Script",
            "Update Header Only",
            "Set Header to TV.709",
            "Set to None",
            "Keep As Is",
        ];
        let rects: Vec<egui::Rect> = labels
            .iter()
            .map(|lbl| h.get_by_label(lbl).rect())
            .collect();
        let y0 = rects[0].center().y;
        for w in rects.windows(2) {
            assert!(
                (w[0].center().y - y0).abs() <= 1.0 && (w[1].center().y - y0).abs() <= 1.0,
                "footer buttons must sit on one single row: {rects:?}"
            );
            assert!(
                w[0].right() <= w[1].left() + 0.5,
                "footer buttons overlapped horizontally: {rects:?}"
            );
        }
        assert!(
            rects[4].right() <= 640.0,
            "last footer button overflowed 640 dp dialog: {rects:?}"
        );
    }
}
