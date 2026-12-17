//! Aegisub 3.5.1 Script Properties (`dialog_properties.cpp`), contextual Help dialog,
//! Unsaved Changes prompt, and Lossy Legacy-Encoding prompt (Opus `#1` / `P0`).

use crate::hud::{cyber_card, cyber_card_visuals, cyber_well, cyber_well_visuals};
use crate::{DialogAction, labeled_drag_info};
use ass_core::ScriptFile;
use dialogs_model::{
    LossyEncodingPromptState, LossyEncodingTarget, PropertiesDialog, ValidationError,
};
use egui::{RichText, ScrollArea, Ui};
use i18n_catalog::Catalog;
use script_props::{Collisions, ScriptProperties};
use theme::Palette;
use ui_theme::rgba;

/// Contextual help topic opened from a dialog's Help button.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HelpTopic {
    Overview,
    Properties,
    Attachments,
    FontsCollector,
    Export,
    StylesManager,
    StyleEditor,
    Hotkeys,
    StylingAssistant,
    TranslationAssistant,
    ResampleResolution,
    ShiftTimes,
    Tpp,
    KanjiTimer,
    SelectLines,
    KaraokeTemplater,
    Automation,
    AudioEqualizer,
    PrefsGeneral,
    PrefsAudio,
    PrefsVideo,
    PrefsInterface,
    PrefsSpelling,
    PrefsAdvanced,
}

/// Extra Aegisub 3.5.1 Script Properties fields and loaded-video metadata held alongside
/// [`dialogs_model::PropertiesDialog`] without breaking its serialized schema.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PropertiesExtraState {
    pub original_script: String,
    pub translation: String,
    pub editing: String,
    pub timing: String,
    pub synch_point: String,
    pub updated_by: String,
    pub update_details: String,
    pub layout_res_x: u32,
    pub layout_res_y: u32,
    pub collisions: Option<Collisions>,
    pub video_loaded: bool,
    pub video_width: u32,
    pub video_height: u32,
    pub video_ycbcr_matrix: String,
}

impl PropertiesExtraState {
    /// Populates both `self` and `props` from `script`'s `[Script Info]` section.
    pub fn load_from_script(&mut self, props: &mut PropertiesDialog, script: &ScriptFile) {
        let sp = ScriptProperties::from_script(script);
        props.title = sp.title.unwrap_or_default();
        props.play_res_x = sp.play_res_x;
        props.play_res_y = sp.play_res_y;
        props.wrap_style = sp.wrap_style.map_or(0, |w| w as u8);
        props.scaled_border_and_shadow = sp.scaled_border_and_shadow.unwrap_or(true);
        props.ycbcr_matrix = sp
            .ycbcr_matrix
            .map_or_else(|| "None".to_owned(), |m| m.as_str().to_owned());

        self.original_script = sp.original_script;
        self.translation = sp.original_translation;
        self.editing = sp.original_editing;
        self.timing = sp.original_timing;
        self.synch_point = sp.synch_point;
        self.updated_by = sp.updated_by;
        self.update_details = sp.update_details;
        self.layout_res_x = sp.layout_res_x.unwrap_or(0);
        self.layout_res_y = sp.layout_res_y.unwrap_or(0);
        self.collisions = sp.collisions;
    }

    /// Combines `props` and `self` into a validated [`ScriptProperties`].
    ///
    /// # Errors
    /// Returns [`ValidationError`] if `props` fails validation.
    pub fn to_script_properties(
        &self,
        props: &PropertiesDialog,
    ) -> Result<ScriptProperties, ValidationError> {
        let mut sp = props.to_script_properties()?;
        sp.original_script.clone_from(&self.original_script);
        sp.original_translation.clone_from(&self.translation);
        sp.original_editing.clone_from(&self.editing);
        sp.original_timing.clone_from(&self.timing);
        sp.synch_point.clone_from(&self.synch_point);
        sp.updated_by.clone_from(&self.updated_by);
        sp.update_details.clone_from(&self.update_details);
        sp.layout_res_x = Some(self.layout_res_x);
        sp.layout_res_y = Some(self.layout_res_y);
        sp.collisions = self.collisions;
        Ok(sp)
    }

    /// Returns `true` when a video is loaded and its dimensions disagree with `props.play_res_x/y`.
    #[must_use]
    pub const fn has_resolution_mismatch(&self, props: &PropertiesDialog) -> bool {
        self.video_loaded
            && self.video_width > 0
            && self.video_height > 0
            && (props.play_res_x != self.video_width || props.play_res_y != self.video_height)
    }

    /// Returns `true` when a video is loaded and its YCbCr matrix disagrees with `props.ycbcr_matrix`.
    #[must_use]
    pub fn has_ycbcr_mismatch(&self, props: &PropertiesDialog) -> bool {
        self.video_loaded
            && !self.video_ycbcr_matrix.trim().is_empty()
            && !props.ycbcr_matrix.trim().is_empty()
            && !props.ycbcr_matrix.trim().eq_ignore_ascii_case("None")
            && !props
                .ycbcr_matrix
                .trim()
                .eq_ignore_ascii_case(self.video_ycbcr_matrix.trim())
    }
}

/// Status line shown when the script resolution and matrix do not conflict with the video: "aligned"
/// only when a video is loaded to compare against, otherwise a note that there is nothing to compare.
fn properties_status_message(video_loaded: bool, catalog: &Catalog) -> &str {
    if video_loaded {
        catalog
            .get("dlg-props-status-ok")
            .unwrap_or("Video & script resolution/matrix aligned.")
    } else {
        catalog
            .get("dlg-props-status-no-video")
            .unwrap_or("No video loaded: resolution and matrix are not compared.")
    }
}

/// Localised text of a Script Properties validation error.
fn localized_properties_error(
    err: ValidationError,
    catalog: &Catalog,
) -> std::borrow::Cow<'_, str> {
    match err {
        ValidationError::InvalidResolution => std::borrow::Cow::Borrowed(
            catalog
                .get("dlg-props-err-invalid-resolution")
                .unwrap_or("Resolution width and height must be between 1 and 16384."),
        ),
        other => std::borrow::Cow::Owned(other.to_string()),
    }
}

pub(crate) const YCBCR_MATRICES: [&str; 11] = [
    "None", "TV.601", "PC.601", "TV.709", "PC.709", "TV.2020", "PC.2020", "TV.FCC", "PC.FCC",
    "TV.240M", "PC.240M",
];

const WRAP_STYLES: [(u8, &str, &str); 4] = [
    (
        0,
        "dlg-props-wrap-0",
        "0: Smart wrapping, top line is wider",
    ),
    (
        1,
        "dlg-props-wrap-1",
        "1: End-of-line word wrapping, only \\N breaks",
    ),
    (
        2,
        "dlg-props-wrap-2",
        "2: No word wrapping, \\n \\N both break",
    ),
    (
        3,
        "dlg-props-wrap-3",
        "3: Smart wrapping, bottom line is wider",
    ),
];

/// Marks a widget completely outside its vertical scroll viewport as hidden with zero-area bounds
/// in AccessKit so off-screen scrolled controls never report coordinates over the pinned footer or
/// outside the dialog frame (W22 G2). Horizontal overflow and visible controls are untouched.
#[inline]
fn clip_offscreen_scroll_a11y(ui: &Ui, resp: &egui::Response) {
    let clip = ui.clip_rect();
    if resp.rect.max.y <= clip.min.y || resp.rect.min.y >= clip.max.y {
        ui.ctx().accesskit_node_builder(resp.id, |node| {
            node.set_hidden();
            node.set_bounds(egui::accesskit::Rect::default());
        });
    }
}

/// Renders the Aegisub 3.5.1 Script Properties dialog.
#[allow(clippy::too_many_lines)]
pub fn show_properties_dialog(
    ui: &mut Ui,
    d: &mut PropertiesDialog,
    extra: &mut PropertiesExtraState,
    palette: &Palette,
    catalog: &Catalog,
) -> Option<DialogAction> {
    let mut out = None;

    // W22 G2: keep the 3 property cards in a vertical scroll body capped to the available modal
    // height so the status line and OK / Cancel / Help footer stay pinned inside small windows
    // (725x485 / 840x520). Roomy windows shrink-wrap the whole form with no scrollbar.
    let max_win_h =
        ui_theme::modal::clamped_modal_max_size(ui_theme::modal::client_rect(ui.ctx())).y;
    // Title bar (30) + body margins (20) + border (2) + status slot (18) + footer (~44) + gaps (16).
    let body_max_h = (max_win_h - 130.0).max(120.0);

    ScrollArea::vertical()
        .id_salt("props_body_scroll")
        .max_height(body_max_h)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            // 1. Script section (all 8 Aegisub Script Info fields)
            cyber_card(
                ui,
                palette,
                catalog.get("dlg-props-section-script").unwrap_or("Script"),
                |ui| {
                    let field_w = (ui.available_width() - 125.0).clamp(180.0, 340.0);
                    egui::Grid::new("props_script_fields_grid")
                        .num_columns(2)
                        .spacing([10.0, 5.0])
                        .show(ui, |ui| {
                            let rows: [(&str, &str, &mut String); 8] = [
                                ("dlg-props-script-title", "Title:", &mut d.title),
                                (
                                    "dlg-props-original-script",
                                    "Original script:",
                                    &mut extra.original_script,
                                ),
                                (
                                    "dlg-props-translation",
                                    "Translation:",
                                    &mut extra.translation,
                                ),
                                ("dlg-props-editing", "Editing:", &mut extra.editing),
                                ("dlg-props-timing", "Timing:", &mut extra.timing),
                                (
                                    "dlg-props-synch-point",
                                    "Synch point:",
                                    &mut extra.synch_point,
                                ),
                                ("dlg-props-updated-by", "Updated by:", &mut extra.updated_by),
                                (
                                    "dlg-props-update-details",
                                    "Update details:",
                                    &mut extra.update_details,
                                ),
                            ];
                            for (idx, (key, fallback, value)) in rows.into_iter().enumerate() {
                                let lbl = ui.label(catalog.get(key).unwrap_or(fallback));
                                let resp = ui
                                    .add(egui::TextEdit::singleline(value).desired_width(field_w))
                                    .labelled_by(lbl.id);
                                if idx == 0 {
                                    crate::focus_first_on_open(
                                        ui,
                                        crate::ActiveDialog::Properties,
                                        &resp,
                                    );
                                }
                                clip_offscreen_scroll_a11y(ui, &resp);
                                ui.end_row();
                            }
                        });
                },
            );

            ui.add_space(6.0);

            // 2. Resolution section (Script PlayRes, Layout LayoutRes, YCbCr Matrix + From video buttons)
            cyber_card(
                ui,
                palette,
                catalog
                    .get("dlg-props-resolution-group")
                    .unwrap_or("Resolution"),
                |ui| {
                    let from_video_lbl =
                        catalog.get("dlg-props-from-video").unwrap_or("From video");
                    let vid_ready = extra.video_loaded;

                    egui::Grid::new("props_resolution_grid")
                        .num_columns(2)
                        .spacing([10.0, 5.0])
                        .show(ui, |ui| {
                            ui.label(catalog.get("dlg-props-script-res").unwrap_or("Script:"));
                            ui.horizontal(|ui| {
                                let rx = ui.add(
                                    egui::DragValue::new(&mut d.play_res_x).range(0..=16384),
                                );
                                rx.widget_info(|| {
                                    labeled_drag_info(
                                        ui.is_enabled(),
                                        f64::from(d.play_res_x),
                                        "PlayResX",
                                    )
                                });
                                clip_offscreen_scroll_a11y(ui, &rx);
                                ui.label("x");
                                let ry = ui.add(
                                    egui::DragValue::new(&mut d.play_res_y).range(0..=16384),
                                );
                                ry.widget_info(|| {
                                    labeled_drag_info(
                                        ui.is_enabled(),
                                        f64::from(d.play_res_y),
                                        "PlayResY",
                                    )
                                });
                                clip_offscreen_scroll_a11y(ui, &ry);
                                let btn = ui
                                    .add_enabled(vid_ready, egui::Button::new(from_video_lbl));
                                if btn.clicked() {
                                    d.play_res_x = extra.video_width;
                                    d.play_res_y = extra.video_height;
                                }
                                clip_offscreen_scroll_a11y(ui, &btn);
                            });
                            ui.end_row();

                            ui.label(catalog.get("dlg-props-layout-res").unwrap_or("Layout:"));
                            ui.horizontal(|ui| {
                                let lx = ui.add(
                                    egui::DragValue::new(&mut extra.layout_res_x).range(0..=16384),
                                );
                                lx.widget_info(|| {
                                    labeled_drag_info(
                                        ui.is_enabled(),
                                        f64::from(extra.layout_res_x),
                                        "LayoutResX",
                                    )
                                });
                                clip_offscreen_scroll_a11y(ui, &lx);
                                ui.label("x");
                                let ly = ui.add(
                                    egui::DragValue::new(&mut extra.layout_res_y).range(0..=16384),
                                );
                                ly.widget_info(|| {
                                    labeled_drag_info(
                                        ui.is_enabled(),
                                        f64::from(extra.layout_res_y),
                                        "LayoutResY",
                                    )
                                });
                                clip_offscreen_scroll_a11y(ui, &ly);
                                let btn = ui
                                    .add_enabled(vid_ready, egui::Button::new(from_video_lbl));
                                if btn.clicked() {
                                    extra.layout_res_x = extra.video_width;
                                    extra.layout_res_y = extra.video_height;
                                }
                                clip_offscreen_scroll_a11y(ui, &btn);
                            });
                            ui.end_row();

                            let ycbcr_lbl = ui.label(
                                catalog.get("dlg-props-ycbcr").unwrap_or("YCbCr Matrix:"),
                            );
                            ui.horizontal(|ui| {
                                // W22 D17: "None" is the stored ASS value; show it in the UI language.
                                let none_lbl =
                                    catalog.get("dlg-props-ycbcr-none").unwrap_or("None");
                                let shown = |m: &str| -> String {
                                    if m.is_empty() || m.eq_ignore_ascii_case("None") {
                                        none_lbl.to_owned()
                                    } else {
                                        m.to_owned()
                                    }
                                };
                                let combo_resp = egui::ComboBox::from_id_salt("props_ycbcr_matrix")
                                    .selected_text(shown(&d.ycbcr_matrix))
                                    .show_ui(ui, |ui| {
                                        for m in YCBCR_MATRICES {
                                            ui.selectable_value(
                                                &mut d.ycbcr_matrix,
                                                m.to_owned(),
                                                shown(m),
                                            );
                                        }
                                    })
                                    .response
                                    .labelled_by(ycbcr_lbl.id);
                                clip_offscreen_scroll_a11y(ui, &combo_resp);
                                let tagged = !extra.video_ycbcr_matrix.trim().is_empty();
                                let label = if vid_ready && !tagged {
                                    catalog.get("dlg-video-color-unknown").unwrap_or("Unknown")
                                } else {
                                    from_video_lbl
                                };
                                let btn = ui.add_enabled(vid_ready && tagged, egui::Button::new(label));
                                if btn.clicked() {
                                    d.ycbcr_matrix.clone_from(&extra.video_ycbcr_matrix);
                                }
                                clip_offscreen_scroll_a11y(ui, &btn);
                            });
                            ui.end_row();
                        });

                    let res_mismatch = extra.has_resolution_mismatch(d);
                    let ycbcr_mismatch = extra.has_ycbcr_mismatch(d);
                    ui.add_space(4.0);
                    cyber_well(ui, palette, |ui| {
                        ScrollArea::vertical()
                            .id_salt("props_mismatch_warning_slot")
                            .min_scrolled_height(36.0)
                            .max_height(36.0)
                            .show(ui, |ui| {
                                ui.set_min_height(36.0);
                                if res_mismatch || ycbcr_mismatch {
                                    let mut parts = Vec::new();
                                    if res_mismatch {
                                        let script_res =
                                            format!("{}x{}", d.play_res_x, d.play_res_y);
                                        let video_res = format!(
                                            "{}x{}",
                                            extra.video_width, extra.video_height
                                        );
                                        let mut part = String::new();
                                        if !catalog.format_into(
                                            "dlg-props-warn-res",
                                            &[("script", &script_res), ("video", &video_res)],
                                            &mut part,
                                        ) {
                                            part = format!(
                                                "Script resolution ({script_res}) does not match loaded video ({video_res})"
                                            );
                                        }
                                        parts.push(part);
                                    }
                                    if ycbcr_mismatch {
                                        let mut part = String::new();
                                        if !catalog.format_into(
                                            "dlg-props-warn-ycbcr",
                                            &[
                                                ("script", d.ycbcr_matrix.as_str()),
                                                ("video", extra.video_ycbcr_matrix.as_str()),
                                            ],
                                            &mut part,
                                        ) {
                                            part = format!(
                                                "YCbCr Matrix ({}) does not match loaded video ({})",
                                                d.ycbcr_matrix, extra.video_ycbcr_matrix
                                            );
                                        }
                                        parts.push(part);
                                    }
                                    let prefix = catalog
                                        .get("dlg-props-warn-prefix")
                                        .unwrap_or("Warning:")
                                        .trim_end();
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(format!(
                                                "{prefix} {}",
                                                parts.join("; ")
                                            ))
                                            .color(rgba(palette.warning))
                                            .small(),
                                        )
                                        .wrap(),
                                    );
                                } else {
                                    ui.label(
                                        RichText::new(properties_status_message(
                                            extra.video_loaded,
                                            catalog,
                                        ))
                                        .small()
                                        .color(rgba(palette.text_secondary)),
                                    );
                                }
                            });
                    });
                },
            );

            ui.add_space(6.0);

            // 3. Options section (Wrap Style + Scale Border and Shadow)
            cyber_card(
                ui,
                palette,
                catalog
                    .get("dlg-props-section-options")
                    .unwrap_or("Options"),
                |ui| {
                    ui.horizontal(|ui| {
                        let wrap_lbl = ui.label(
                            catalog.get("dlg-props-wrap-style").unwrap_or("Wrap Style:"),
                        );
                        let selected_idx = usize::from(d.wrap_style.min(3));
                        let (_, sel_key, sel_fallback) = WRAP_STYLES[selected_idx];
                        let selected_text = catalog.get(sel_key).unwrap_or(sel_fallback);
                        let combo_resp = egui::ComboBox::from_id_salt("props_wrap_style")
                            .selected_text(selected_text)
                            .width((ui.available_width() - 96.0).clamp(180.0, 320.0))
                            .show_ui(ui, |ui| {
                                for (code, key, fallback) in WRAP_STYLES {
                                    let text = catalog.get(key).unwrap_or(fallback);
                                    ui.selectable_value(&mut d.wrap_style, code, text);
                                }
                            })
                            .response
                            .labelled_by(wrap_lbl.id);
                        clip_offscreen_scroll_a11y(ui, &combo_resp);
                    });
                    ui.add_space(3.0);
                    ui.horizontal(|ui| {
                        let coll_lbl = ui.label(
                            catalog.get("dlg-props-collisions").unwrap_or("Collisions:"),
                        );
                        let effective = extra.collisions.unwrap_or(Collisions::Normal);
                        let norm_lbl = catalog
                            .get("dlg-props-collisions-normal")
                            .unwrap_or("Normal");
                        let rev_lbl = catalog
                            .get("dlg-props-collisions-reverse")
                            .unwrap_or("Reverse");
                        let selected_text = match effective {
                            Collisions::Normal => norm_lbl,
                            Collisions::Reverse => rev_lbl,
                        };
                        let mut picked = effective;
                        let combo_resp = egui::ComboBox::from_id_salt("props_collisions")
                            .selected_text(selected_text)
                            .width((ui.available_width() - 96.0).clamp(180.0, 320.0))
                            .show_ui(ui, |ui| {
                                ui.selectable_value(&mut picked, Collisions::Normal, norm_lbl);
                                ui.selectable_value(&mut picked, Collisions::Reverse, rev_lbl);
                            })
                            .response
                            .labelled_by(coll_lbl.id);
                        if picked != effective {
                            extra.collisions = Some(picked);
                        }
                        clip_offscreen_scroll_a11y(ui, &combo_resp);
                    });
                    ui.add_space(3.0);
                    let chk_resp = ui.checkbox(
                        &mut d.scaled_border_and_shadow,
                        catalog
                            .get("dlg-props-scaled-border")
                            .unwrap_or("Scale Border and Shadow"),
                    );
                    clip_offscreen_scroll_a11y(ui, &chk_resp);
                },
            );
        });

    let valid = d.validate().is_ok();
    crate::reserved_status_slot(ui, 18.0, |ui| {
        if let Err(err) = d.validate() {
            ui.colored_label(
                rgba(palette.error),
                localized_properties_error(err, catalog),
            );
        }
    });
    let ok_lbl = catalog.get("btn-ok").unwrap_or("OK");
    let cancel_lbl = catalog.get("btn-cancel").unwrap_or("Cancel");
    let help_lbl = catalog.get("btn-help").unwrap_or("Help");
    let [ok_c, canc_c, help_c] = ui_theme::dialog_footer_buttons(
        ui,
        [
            (ok_lbl, valid, true),
            (cancel_lbl, true, false),
            (help_lbl, true, false),
        ],
    );
    if ok_c {
        out = Some(DialogAction::ApplyProperties);
    } else if canc_c {
        out = Some(DialogAction::Close);
    } else if help_c {
        out = Some(DialogAction::OpenHelp(HelpTopic::Properties));
    }

    out
}

#[allow(clippy::too_many_lines)]
const fn help_topic_content(
    topic: HelpTopic,
) -> (
    &'static str,
    &'static str,
    &'static [(&'static str, &'static str)],
) {
    match topic {
        HelpTopic::Overview => (
            "dlg-help-overview-heading",
            "HLouis Sub Edit Overview",
            &[
                (
                    "dlg-help-overview-body",
                    "HLouis Sub Edit combines Aegisub 3.5.1 subtitle timing, visual typesetting, \
                     karaoke templating, and Vietnamese typography tools in pure Rust with Undo/Redo \
                     across edits.",
                ),
                (
                    "dlg-help-overview-workflow",
                    "Use File/Audio/Video to open media, Subtitle to edit styles or select lines, \
                     Timing to shift or snap subtitles, and View -> Command Palette (Ctrl+Shift+P) \
                     to jump to any command.",
                ),
            ],
        ),
        HelpTopic::Properties => (
            "dlg-help-properties-heading",
            "Script Properties Help",
            &[
                (
                    "dlg-help-properties-script",
                    "Script metadata: Title, Original script, Translation, Editing, Timing, \
                     Synch point, Updated by, and Update details are stored in [Script Info] \
                     for attribution and version tracking.",
                ),
                (
                    "dlg-help-properties-resolution",
                    "Resolution: Script (PlayResX x PlayResY) sets the coordinate grid used by \
                     libass for font sizes, margins, and \\pos/\\clip tags. Layout (LayoutResX x \
                     LayoutResY) optionally separates layout aspect ratio from PlayRes. Click \
                     'From video' when a video is loaded to match the video dimensions or YCbCr \
                     color matrix.",
                ),
                (
                    "dlg-help-properties-options",
                    "Options: Wrap Style (0-3) controls automatic line breaking (default 0: \
                     smart wrapping with wider top line). 'Scale Border and Shadow' scales \
                     outline and shadow thickness proportionally with PlayRes.",
                ),
            ],
        ),
        HelpTopic::Attachments => (
            "dlg-help-attachments-heading",
            "Attachment List Help",
            &[
                (
                    "dlg-help-attachments-overview",
                    "Embedded Attachments: Displays all fonts ([Fonts]) and graphics ([Graphics]) \
                     uuencoded inside the current ASS file, along with decoded size and group.",
                ),
                (
                    "dlg-help-attachments-actions",
                    "Actions: Use 'Attach Font' (.ttf/.otf/.ttc) or 'Attach Graphics' \
                     (.bmp/.jpg/.gif/.png/.ico) to embed files into the script. Select an entry \
                     in the list to enable 'Extract' (save back to disk) or 'Delete' (remove \
                     from the script).",
                ),
            ],
        ),
        HelpTopic::FontsCollector => (
            "dlg-help-fonts-heading",
            "Fonts Collector Help",
            &[
                (
                    "dlg-help-fonts-actions",
                    "Actions: 'Check fonts for availability' scans all styles and override tags \
                     for missing fonts and missing glyphs (including Vietnamese diacritics). \
                     'Copy fonts to folder', 'Copy fonts to subtitle file's folder' (requires a \
                     saved subtitle file), 'Copy fonts to zipped archive', and 'Attach fonts to \
                     current subtitles' gather the required font files.",
                ),
                (
                    "dlg-help-fonts-dest",
                    "Destination & Log: Choose a destination folder or .zip path when copying or \
                     archiving, then click 'Start!'. Missing fonts and missing glyphs are \
                     highlighted in red in the log.",
                ),
            ],
        ),
        HelpTopic::Export => (
            "dlg-help-export-heading",
            "Export Subtitles Help",
            &[
                (
                    "dlg-help-export-filters",
                    "Filters: Toggle filters with the checkboxes and reorder them with Move Up / \
                     Move Down. Karaoke template generates timed karaoke lines; Transform Framerate \
                     scales timestamps and time tags between framerates (CFR or VFR); Clean Tags \
                     simplifies override tag blocks; Fix Styles maps undefined styles to Default.",
                ),
                (
                    "dlg-help-export-output",
                    "Encoding & Formats: Choose the output character encoding, then click Export... \
                     and pick any supported subtitle format (.ass, .ssa, .srt, .sub, .txt, .ttxt, \
                     .vtt, .stl, .encore.txt, .transtation.txt).",
                ),
            ],
        ),
        HelpTopic::StylesManager => (
            "dlg-help-styles-heading",
            "Styles Manager Help",
            &[
                (
                    "dlg-help-styles-catalog",
                    "Editing styles: Store reusable style catalogs (.sty) on the left and manage \
                     styles embedded in the active script on the right. Copy styles in either \
                     direction, reorder script styles, or import styles from another .ass script.",
                ),
                (
                    "dlg-help-styles-editor",
                    "Double-click or press Edit to open the Style Editor for font face, size, \
                     colors & alpha, borders/shadows, alignment, and margins. Deleting an in-use \
                     style confirms before removing it.",
                ),
            ],
        ),
        HelpTopic::StyleEditor => (
            "dlg-help-style-editor-heading",
            "Style Editor Help",
            &[
                (
                    "dlg-help-style-editor-font",
                    "Font & Colors: Choose the font face, size, bold/italic/underline/strikeout, \
                     and Primary/Secondary/Outline/Shadow colors with per-channel alpha \
                     (0 = opaque, 255 = transparent).",
                ),
                (
                    "dlg-help-style-editor-layout",
                    "Layout & Preview: Adjust Left/Right/Vertical margins, \\an alignment, \
                     outline/shadow width, border style, scale/rotation/spacing, and encoding. \
                     Use the live preview with custom sample text and backdrop, then press Apply \
                     or OK.",
                ),
            ],
        ),
        HelpTopic::Hotkeys => (
            "dlg-help-hotkeys-heading",
            "Hotkeys Editor Help",
            &[
                (
                    "dlg-help-hotkeys-edit",
                    "Editing shortcuts: Pick a context on the left or filter commands by name or \
                     key. Select a command, press your new shortcut in the capture box, and click \
                     Assign (conflicts are highlighted immediately), Clear, or Reset to Default.",
                ),
                (
                    "dlg-help-hotkeys-import",
                    "Migration & saving: Use Import Aegisub Hotkeys to bring in an existing \
                     hotkey.json file. Press Apply to save without closing, OK to save and close, \
                     or Cancel to revert unapplied edits.",
                ),
            ],
        ),
        HelpTopic::StylingAssistant => (
            "dlg-help-styling-heading",
            "Styling Assistant Help",
            &[
                (
                    "dlg-help-styling-overview",
                    "Styling Assistant lets you rapidly assign styles line by line. Type a style \
                     name prefix in 'Set style' and press Enter (or double-click a style in 'Styles \
                     available') to apply it with full Undo and jump to the next line.",
                ),
                (
                    "dlg-help-styling-keys",
                    "Navigation & playback: PageUp/PageDown move between lines without committing; \
                     'Seek video to line start time' seeks the video automatically; Home / Play Video \
                     and End / Play Audio preview the current line.",
                ),
            ],
        ),
        HelpTopic::TranslationAssistant => (
            "dlg-help-translation-heading",
            "Translation Assistant Help",
            &[
                (
                    "dlg-help-translation-overview",
                    "Translation Assistant displays the original line with ASS {override tags} \
                     highlighted cleanly and preserves leading override tags automatically when \
                     committing your translation.",
                ),
                (
                    "dlg-help-translation-keys",
                    "Keys: Enter commits and advances to the next dialogue line; Shift+Enter inserts \
                     \\N; Insert copies the original text; PageUp/PageDown navigate lines; \
                     Ctrl+Delete removes the current line.",
                ),
            ],
        ),
        HelpTopic::ResampleResolution => (
            "dlg-help-resample-heading",
            "Resample Resolution Help",
            &[
                (
                    "dlg-help-resample-overview",
                    "Scales script PlayResX/PlayResY and LayoutResX/LayoutResY alongside styles, \
                     margins, override coordinates (\\pos, \\move, \\clip), font sizes, borders, \
                     and vector drawings. \\blur and \\be filter radii stay invariant.",
                ),
                (
                    "dlg-help-resample-options",
                    "Choose Stretch, Add borders, Remove borders, or Manual (unlocks individual or \
                     Symmetrical margin offsets). Use From script / From video and YCbCr Matrix \
                     to match color space conversion cleanly.",
                ),
            ],
        ),
        HelpTopic::ShiftTimes => (
            "dlg-help-shift-heading",
            "Shift Times Help",
            &[(
                "dlg-help-shift-body",
                "Shift timestamps by time or video frames forward or backward across All rows, \
                 Selected rows, or Selection onwards. Switch between Start and End times, \
                 Start times only, or End times only.",
            )],
        ),
        HelpTopic::Tpp => (
            "dlg-help-tpp-heading",
            "Timing Post-Processor Help",
            &[(
                "dlg-help-tpp-body",
                "Adds automatic lead-in and lead-out, makes adjacent lines continuous within \
                 thresholds, snaps line boundaries to keyframes, and prevents brief overlaps \
                 cleanly in one undoable action.",
            )],
        ),
        HelpTopic::SelectLines => (
            "dlg-help-select-heading",
            "Select Lines Help",
            &[
                (
                    "dlg-help-select-overview",
                    "Match filters events against the active line's Text, Style, Actor, or Effect \
                     using Exact match, Contains, or Regular Expression match (case-sensitive or \
                     inverted with Doesn't Match).",
                ),
                (
                    "dlg-help-select-actions",
                    "Match dialogues/comments limits whether Dialogues, Comments, or both are \
                     tested. Action applies the result via Set selection, Add to selection, \
                     Subtract from selection, or Intersect with selection. OK applies and closes; \
                     Apply keeps the dialog open.",
                ),
            ],
        ),
        HelpTopic::KaraokeTemplater => (
            "dlg-help-kara-heading",
            "Karaoke Templater Help",
            &[
                (
                    "dlg-help-kara-overview",
                    "Generates timed ASS effect lines from 'template' and 'code' comment lines \
                     using syllable tags (\\k/\\kf/\\ko) and Lua 5.1 expressions.",
                ),
                (
                    "dlg-help-kara-doctor",
                    "Use Template Doctor in Automation to inspect common template typos or run \
                     templater fixes safely.",
                ),
            ],
        ),
        HelpTopic::KanjiTimer => (
            "dlg-help-kanji-heading",
            "Kanji Timer Help",
            &[
                (
                    "dlg-help-kanji-overview",
                    "Pairs timed karaoke syllables (\\k/\\kf/\\ko/\\K) from a source style onto \
                     untimed destination lines.",
                ),
                (
                    "dlg-help-kanji-keys",
                    "Use Left/Right to change source syllables, Up/Down to adjust destination \
                     characters, Enter to accept, and Backspace to unlink.",
                ),
            ],
        ),
        HelpTopic::Automation => (
            "dlg-help-automation-heading",
            "Automation & Built-in Tools Help",
            &[
                (
                    "dlg-help-automation-manager",
                    "Automation Manager manages built-in and Lua 5.1 autoload or manually added \
                     scripts from the application's autoload folder, shows registered macros, and \
                     lets you open the autoload directory directly.",
                ),
                (
                    "dlg-help-automation-karaoke",
                    "Apply Karaoke Template... generates styled \\k karaoke effect lines \
                     immediately in one Undo step. Automatic karaoke lead-in inserts \\k0 lead-in \
                     timing cleanly. Template Doctor diagnoses template syntax/timing errors and \
                     applies safe one-click fixes.",
                ),
                (
                    "dlg-help-automation-tags",
                    "Clean Tags merges adjacent {} blocks and removes redundant overrides while \
                     keeping \\t animations. Select overlaps highlights overlapping lines. Strip \
                     tags removes all ASS {} override blocks cleanly.",
                ),
                (
                    "dlg-help-automation-fx",
                    "FadeWorks adds ms/frame fades or sequence alpha ramps. Blur & Glow creates \
                     layered glow/border/core events and can sample edge blur sigma from the video \
                     frame. Motion Data Tracker runs planar video tracking or applies imported \
                     motion data. Clip <-> Shape converts between \\clip/\\iclip vectors and \\p \
                     drawings. SVG -> ASS Drawing converts SVG paths into native ASS drawing lines.",
                ),
            ],
        ),
        HelpTopic::AudioEqualizer => (
            "dlg-help-audio-eq-heading",
            "Audio Equalizer & Spatial Sound Help",
            &[
                (
                    "dlg-help-audio-eq-presets",
                    "Choose from 12 built-in studio presets across 4 categories (Studio & \
                     Audiophile, Subtitle & Vocal, Cinema & Anime, Acoustic Compensation) or \
                     adjust the 10 ISO octave sliders (-12 to +12 dB) with automatic headroom \
                     limiting.",
                ),
                (
                    "dlg-help-audio-eq-spatial",
                    "Changes take effect live without restarting playback. Save custom profiles \
                     for quick switching and pair EQ with Audio -> Spatial Sound (Auto / System / \
                     HLouis / Off).",
                ),
            ],
        ),
        HelpTopic::PrefsGeneral => (
            "dlg-help-prefs-general-heading",
            "General Preferences Help",
            &[
                (
                    "dlg-help-prefs-general-startup",
                    "General: Configure update checks, saved script UI state and linked file \
                     loading (Never / Ask / Always). To change the interface language, use View -> \
                     Language. For saving on close, use Edit -> Auto-Save on Close.",
                ),
                (
                    "dlg-help-prefs-general-recovery",
                    "Undo & Recovery: Configure Undo stack depth and RAM budget, max Recent Files, \
                     and Recovery & Backup snapshot intervals, version keep count, max age, and \
                     .AUTOBACK files. Use Import Aegisub Settings to migrate existing Aegisub \
                     preferences with conflict review.",
                ),
            ],
        ),
        HelpTopic::PrefsAudio => (
            "dlg-help-prefs-audio-heading",
            "Audio & Timing Preferences Help",
            &[
                (
                    "dlg-help-prefs-audio-display",
                    "Display & Spectrum: Set lead-in and lead-out, frequency cutoff, spectrum \
                     colours and rendering quality. Set the cutoff to 0 to show the full \
                     frequency range.",
                ),
                (
                    "dlg-help-prefs-audio-timing",
                    "Timing & Overlays: Set the default line duration, snapping, mouse controls \
                     and timeline overlays. To choose the spatial sound mode, use Audio -> Spatial \
                     Sound.",
                ),
            ],
        ),
        HelpTopic::PrefsVideo => (
            "dlg-help-prefs-video-heading",
            "Video Preferences Help",
            &[
                (
                    "dlg-help-prefs-video-view",
                    "Playback & Viewport: Choose the initial zoom, fast-jump step, automatic \
                     audio loading, keyframe ticks and screenshot folder. In hover-only mode, \
                     move over the video or left toolbar to see the active tool’s handles and \
                     paths. They stay visible while dragging. This setting never hides toolbars, \
                     script guides or the tracking box.",
                ),
                (
                    "dlg-help-prefs-video-engine",
                    "Script resolution: Set the default resolution, match it to the first video \
                     or choose how to handle a mismatch. For HDR, use Video -> HDR Mode. Frame and \
                     index cache limits are under Preferences -> Advanced.",
                ),
            ],
        ),
        HelpTopic::PrefsInterface => (
            "dlg-help-prefs-interface-heading",
            "Interface & Colours Preferences Help",
            &[
                (
                    "dlg-help-prefs-interface-theme",
                    "Eye Comfort & Fonts: Schedule the start and end of Eye Comfort, then choose \
                     separate fonts and sizes for the Edit Box and Subtitle Grid. To switch \
                     themes, use View -> Theme.",
                ),
                (
                    "dlg-help-prefs-interface-grid",
                    "Edit Box & Subtitle Grid: Configure syntax highlighting, call tips, time-box \
                     overwrite, Shift+Enter breaks, hidden tag markers, header and line-number \
                     colours, visible-line highlighting and CPS thresholds.",
                ),
            ],
        ),
        HelpTopic::PrefsSpelling => (
            "dlg-help-prefs-spelling-heading",
            "Spelling Preferences Help",
            &[
                (
                    "dlg-help-prefs-spelling-overview",
                    "Spell Checker: Turn checking on or off with the checkbox. Choose Automatic, \
                     Vietnamese or English for the language. For Vietnamese tone placement, \
                     choose Traditional (hòa, thủy), Modern (hoà, thuỷ) or Accept both.",
                ),
                (
                    "dlg-help-prefs-spelling-dict",
                    "Custom Dictionaries: Point to a folder containing additional Hunspell \
                     .aff/.dic dictionaries or manage words saved in your personal dictionary (you \
                     can also right-click underlined words in the Edit Box to add them).",
                ),
            ],
        ),
        HelpTopic::PrefsAdvanced => (
            "dlg-help-prefs-advanced-heading",
            "Advanced Preferences Help",
            &[
                (
                    "dlg-help-prefs-advanced-auto",
                    "Automation 4 & Paths: Toggle the safe Lua 5.1 sandbox, set script log trace \
                     verbosity, register extra .lua autoload folders, and customize storage \
                     directories for autosaves, autobackups, and style catalogs.",
                ),
                (
                    "dlg-help-prefs-advanced-engine",
                    "Engine & Performance: Set frame, video index and audio cache limits, \
                     background indexing, hardware decoding, worker threads (0 = automatic), the \
                     performance overlay and the event log limit.",
                ),
            ],
        ),
    }
}

/// Renders the contextual Help dialog for a given [`HelpTopic`].
pub fn show_help_dialog(ui: &mut Ui, topic: HelpTopic, catalog: &Catalog) -> Option<DialogAction> {
    show_help_dialog_with_focus(ui, topic, catalog, false)
}

/// Renders the contextual Help dialog, optionally focusing `[Close]` on the opening frame.
pub(crate) fn show_help_dialog_with_focus(
    ui: &mut Ui,
    topic: HelpTopic,
    catalog: &Catalog,
    focus_close: bool,
) -> Option<DialogAction> {
    let mut out = None;
    let (heading_key, heading_fallback, sections) = help_topic_content(topic);

    cyber_card_visuals(
        ui,
        catalog.get(heading_key).unwrap_or(heading_fallback),
        |ui| {
            cyber_well_visuals(ui, |ui| {
                ScrollArea::vertical()
                    .id_salt("dialog_help_scroll")
                    .max_height(250.0)
                    .show(ui, |ui| {
                        for &(key, fallback) in sections {
                            ui.add(egui::Label::new(catalog.get(key).unwrap_or(fallback)).wrap());
                            ui.add_space(6.0);
                        }
                    });
            });
        },
    );
    let close_lbl = catalog.get("btn-close").unwrap_or("Close");
    let close_resp = ui_theme::modal::modal_footer(ui, |ui| {
        ui.add_space(6.0);
        ui.separator();
        ui.add_space(6.0);
        let avail = ui.available_width().max(78.0);
        let row_w = if ui.is_sizing_pass() { 78.0 } else { avail };
        ui.allocate_ui_with_layout(
            egui::Vec2::new(row_w, 27.0),
            egui::Layout::top_down(egui::Align::Max),
            |ui| ui_theme::dialog_button(ui, close_lbl, true),
        )
        .inner
    });
    if focus_close {
        close_resp.request_focus();
    }
    if close_resp.clicked() {
        out = Some(DialogAction::Close);
    }

    if out.is_none()
        && ui.is_enabled()
        && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
    {
        out = Some(DialogAction::Close);
    }

    out
}

/// Renders the Unsaved Changes confirmation prompt (`Save`, `Don't save`, `Cancel`).
pub fn show_unsaved_changes_prompt(ui: &mut Ui, catalog: &Catalog) -> Option<DialogAction> {
    let mut out = None;

    cyber_card_visuals(
        ui,
        catalog
            .get("dlg-unsaved-title")
            .unwrap_or("Unsaved Changes"),
        |ui| {
            ui.add(
                egui::Label::new(catalog.get("dlg-unsaved-message").unwrap_or(
                    "The current subtitle file has unsaved changes. Save changes before continuing?",
                ))
                .wrap(),
            );
        },
    );
    ui.add_space(4.0);
    let save_lbl = catalog.get("btn-save").unwrap_or("Save");
    let dont_save_lbl = catalog.get("btn-dont-save").unwrap_or("Don't save");
    let cancel_lbl = catalog.get("btn-cancel").unwrap_or("Cancel");
    let [save_c, dont_c, canc_c] = ui_theme::dialog_footer_buttons(
        ui,
        [
            (save_lbl, true, true),
            (dont_save_lbl, true, false),
            (cancel_lbl, true, false),
        ],
    );
    if save_c {
        out = Some(DialogAction::UnsavedSave);
    } else if dont_c {
        out = Some(DialogAction::UnsavedDontSave);
    } else if canc_c {
        out = Some(DialogAction::UnsavedCancel);
    }

    if out.is_none()
        && ui.is_enabled()
        && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
    {
        out = Some(DialogAction::UnsavedCancel);
    }

    out
}

fn show_lossy_details_well(
    ui: &mut Ui,
    state: &LossyEncodingPromptState,
    file_disp: &str,
    encoding_disp: &str,
    target_badge: &str,
    palette: &Palette,
    catalog: &Catalog,
) {
    cyber_well(ui, palette, |ui| {
        egui::Grid::new("lossy_encoding_details_grid")
            .num_columns(2)
            .spacing([10.0, 4.0])
            .show(ui, |ui| {
                ui.label(
                    RichText::new(catalog.get("dlg-lossy-col-target").unwrap_or("Document:"))
                        .small()
                        .color(rgba(palette.text_secondary)),
                );
                ui.label(RichText::new(target_badge).small().strong());
                ui.end_row();

                ui.label(
                    RichText::new(catalog.get("dlg-lossy-col-file").unwrap_or("File:"))
                        .small()
                        .color(rgba(palette.text_secondary)),
                );
                ui.label(RichText::new(file_disp).small().monospace());
                ui.end_row();

                ui.label(
                    RichText::new(catalog.get("dlg-lossy-col-encoding").unwrap_or("Encoding:"))
                        .small()
                        .color(rgba(palette.text_secondary)),
                );
                ui.label(
                    RichText::new(format!("{encoding_disp}  ->  UTF-8"))
                        .small()
                        .color(rgba(palette.focus_ring))
                        .strong(),
                );
                ui.end_row();

                if state.unmappable_count > 0 || !state.unmappable_preview.trim().is_empty() {
                    ui.label(
                        RichText::new(catalog.get("dlg-lossy-col-chars").unwrap_or("Unmappable:"))
                            .small()
                            .color(rgba(palette.text_secondary)),
                    );
                    let chars_text = if state.unmappable_count > 0
                        && !state.unmappable_preview.trim().is_empty()
                    {
                        format!(
                            "{} ({})",
                            state.unmappable_count,
                            state.unmappable_preview.trim()
                        )
                    } else if state.unmappable_count > 0 {
                        state.unmappable_count.to_string()
                    } else {
                        state.unmappable_preview.trim().to_owned()
                    };
                    ui.add(
                        egui::Label::new(
                            RichText::new(chars_text).small().color(rgba(palette.error)),
                        )
                        .wrap(),
                    );
                    ui.end_row();
                }
            });
    });
}

/// Renders the Lossy Legacy-Encoding confirmation prompt (Opus `#1` / `P0`): warns which legacy
/// encoding cannot represent characters in the script, displays file/character details in a
/// recessed Tier 0 well, and offers crisp `[Save as UTF-8]` and `[Cancel]` actions.
pub fn show_lossy_encoding_prompt(
    ui: &mut Ui,
    state: &LossyEncodingPromptState,
    palette: &Palette,
    catalog: &Catalog,
) -> Option<DialogAction> {
    let mut out = None;
    let encoding_disp = if state.encoding.trim().is_empty() {
        catalog
            .get("dlg-lossy-unknown-encoding")
            .unwrap_or("the selected legacy encoding")
    } else {
        state.encoding.as_str()
    };
    let file_disp = if !state.filename.trim().is_empty() {
        state.filename.as_str()
    } else if let Some(name) = state.dest_path.as_ref().and_then(|p| p.file_name()) {
        name.to_str().unwrap_or("(untitled)")
    } else {
        "(untitled)"
    };
    let target_badge = match state.target {
        LossyEncodingTarget::Main => catalog
            .get("dlg-lossy-target-main")
            .unwrap_or("Main Subtitles"),
        LossyEncodingTarget::Second => catalog
            .get("dlg-lossy-target-second")
            .unwrap_or("Second Subtitles"),
    };

    cyber_card(
        ui,
        palette,
        catalog
            .get("dlg-lossy-encoding-heading")
            .unwrap_or("Cannot Save in Legacy Encoding"),
        |ui| {
            let mut body_msg = String::new();
            if !catalog.format_into(
                "dlg-lossy-encoding-body",
                &[("encoding", encoding_disp), ("filename", file_disp)],
                &mut body_msg,
            ) {
                use std::fmt::Write as _;
                let _ = write!(
                    body_msg,
                    "Some characters in \"{file_disp}\" cannot be represented in {encoding_disp}. Save as UTF-8 instead?"
                );
            }
            ui.add(
                egui::Label::new(
                    RichText::new(body_msg)
                        .color(rgba(palette.warning))
                        .strong(),
                )
                .wrap(),
            );
            ui.add_space(6.0);
            show_lossy_details_well(
                ui,
                state,
                file_disp,
                encoding_disp,
                target_badge,
                palette,
                catalog,
            );
        },
    );

    let save_utf8_lbl = catalog
        .get("dlg-lossy-save-utf8")
        .unwrap_or("Save as UTF-8");
    let cancel_lbl = catalog.get("btn-cancel").unwrap_or("Cancel");
    let [save_c, cancel_c] = ui_theme::dialog_footer_buttons(
        ui,
        [(save_utf8_lbl, true, true), (cancel_lbl, true, false)],
    );
    if save_c {
        out = Some(DialogAction::LossySaveAsUtf8);
    } else if cancel_c {
        out = Some(DialogAction::LossyCancel);
    }

    if out.is_none()
        && ui.is_enabled()
        && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
    {
        out = Some(DialogAction::LossyCancel);
    }

    out
}

#[cfg(test)]
mod s2_tests {
    use super::*;
    use i18n_catalog::Locale;

    #[test]
    fn r21_no_video_is_not_reported_as_aligned() {
        for loc in [Locale::En, Locale::Vi] {
            let cat = Catalog::for_locale(loc);
            let aligned = cat.get("dlg-props-status-ok").expect("ok key");
            let none = properties_status_message(false, &cat);
            assert_ne!(none, aligned, "{loc:?}: no video must not say aligned");
            assert_ne!(none, "");
            assert_eq!(properties_status_message(true, &cat), aligned);
        }
    }

    #[test]
    fn r21_validation_error_is_localised() {
        let en = Catalog::for_locale(Locale::En);
        let vi = Catalog::for_locale(Locale::Vi);
        let raw = ValidationError::InvalidResolution.to_string();
        let e = localized_properties_error(ValidationError::InvalidResolution, &en);
        let v = localized_properties_error(ValidationError::InvalidResolution, &vi);
        assert_ne!(v, e);
        assert_ne!(v, raw, "Vietnamese UI must not show the raw English error");
    }
}
