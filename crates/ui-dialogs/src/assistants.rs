//! Dedicated Find, Replace, Resample Resolution, Styling Assistant, and Translation Assistant
//! dialog views matching Aegisub 3.5.1 layouts cleanly inside `ui-dialogs`.

use crate::properties_help::{HelpTopic, YCBCR_MATRICES};
use crate::{
    ActiveDialog, DialogAction, DialogHostState, focus_first_on_open, labeled_drag_info,
    reserved_status_slot,
};
use dialogs_model::{ArModeKind, DialogFieldKind};
use egui::text::{CCursor, CCursorRange, LayoutJob, TextFormat};
use egui::{Color32, FontId, Key, Modifiers, RichText, ScrollArea, TextEdit, Ui, Vec2};
use i18n_catalog::Catalog;
use theme::Palette;
use ui_theme::rgba;

/// Extra Resample Resolution state held on [`DialogHostState`] (source override, `LayoutRes` /
/// video metadata, Manual AR mode, and symmetrical margin lock).
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct ResampleExtraState {
    pub source_x: u32,
    pub source_y: u32,
    pub source_override_active: bool,
    pub source_ycbcr_matrix: String,
    pub script_width: u32,
    pub script_height: u32,
    pub script_ycbcr_matrix: String,
    pub video_loaded: bool,
    pub video_width: u32,
    pub video_height: u32,
    pub video_ycbcr_matrix: String,
    pub manual_ar: bool,
    pub symmetrical: bool,
}

impl Default for ResampleExtraState {
    fn default() -> Self {
        Self {
            source_x: 1280,
            source_y: 720,
            source_override_active: false,
            source_ycbcr_matrix: "None".to_owned(),
            script_width: 1280,
            script_height: 720,
            script_ycbcr_matrix: "None".to_owned(),
            video_loaded: false,
            video_width: 0,
            video_height: 0,
            video_ycbcr_matrix: String::new(),
            manual_ar: false,
            symmetrical: true,
        }
    }
}

/// Live UI state for `Subtitle -> Styling Assistant...`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StylingAssistantState {
    pub line_index: usize,
    pub total_lines: usize,
    pub current_line_text: String,
    pub current_style: String,
    pub available_styles: Vec<String>,
    pub set_style_buf: String,
    pub seek_to_line: bool,
    pub request_focus: bool,
}

impl Default for StylingAssistantState {
    fn default() -> Self {
        Self {
            line_index: 0,
            total_lines: 1,
            current_line_text: String::new(),
            current_style: "Default".to_owned(),
            available_styles: vec!["Default".to_owned()],
            set_style_buf: "Default".to_owned(),
            seek_to_line: true,
            request_focus: false,
        }
    }
}

/// Live UI state for `Subtitle -> Translation Assistant...`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranslationAssistantState {
    pub line_index: usize,
    pub total_lines: usize,
    pub original_text: String,
    pub leading_tags: String,
    pub plain_original: String,
    pub translation_buf: String,
    pub enable_preview: bool,
    pub request_focus: bool,
}

impl Default for TranslationAssistantState {
    fn default() -> Self {
        Self {
            line_index: 0,
            total_lines: 1,
            original_text: String::new(),
            leading_tags: String::new(),
            plain_original: String::new(),
            translation_buf: String::new(),
            enable_preview: true,
            request_focus: false,
        }
    }
}

/// Renders compact non-resizable Find (`is_replace == false`) or Replace (`is_replace == true`)
/// matching Aegisub 3.5.1's dual-pane layout with recent-history dropdowns and group boxes.
#[allow(clippy::too_many_lines)]
pub(crate) fn show_find_or_replace_dialog(
    ui: &mut Ui,
    host: &mut DialogHostState,
    palette: &Palette,
    catalog: &Catalog,
    is_replace: bool,
) -> Option<DialogAction> {
    let mut out = None;
    let d = &mut host.models.find_replace;
    let active_dlg = if is_replace {
        ActiveDialog::FindReplace
    } else {
        ActiveDialog::Find
    };
    let valid = d.validate().is_ok();

    ui.horizontal_top(|ui| {
        ui.vertical(|ui| {
            ui.set_width(274.0);
            let lbl_w = 88.0_f32;
            let box_w = 152.0_f32;

            ui.horizontal(|ui| {
                ui.add_sized(
                    Vec2::new(lbl_w, 20.0),
                    egui::Label::new(catalog.get("dlg-find-what-colon").unwrap_or("Find what:")),
                );
                let resp = ui.add_sized(Vec2::new(box_w, 20.0), TextEdit::singleline(&mut d.query));
                focus_first_on_open(ui, active_dlg, &resp);
                egui::ComboBox::from_id_salt(if is_replace {
                    "replace_find_hist"
                } else {
                    "find_only_hist"
                })
                .width(18.0)
                .selected_text("")
                .show_ui(ui, |ui| {
                    if d.search_history.is_empty() {
                        ui.label(catalog.get("dlg-find-no-history").unwrap_or("(empty)"));
                    } else {
                        for entry in d.search_history.clone() {
                            if ui.selectable_label(d.query == entry, &entry).clicked() {
                                d.query = entry;
                            }
                        }
                    }
                });
            });

            if is_replace {
                ui.add_space(2.0);
                ui.horizontal(|ui| {
                    ui.add_sized(
                        Vec2::new(lbl_w, 20.0),
                        egui::Label::new(
                            catalog
                                .get("dlg-find-replace-with-colon")
                                .unwrap_or("Replace with:"),
                        ),
                    );
                    let _ = ui.add_sized(
                        Vec2::new(box_w, 20.0),
                        TextEdit::singleline(&mut d.replacement),
                    );
                    egui::ComboBox::from_id_salt("replace_with_hist")
                        .width(18.0)
                        .selected_text("")
                        .show_ui(ui, |ui| {
                            if d.replace_history.is_empty() {
                                ui.label(catalog.get("dlg-find-no-history").unwrap_or("(empty)"));
                            } else {
                                for entry in d.replace_history.clone() {
                                    if ui
                                        .selectable_label(d.replacement == entry, &entry)
                                        .clicked()
                                    {
                                        d.replacement = entry;
                                    }
                                }
                            }
                        });
                });
            }

            ui.add_space(4.0);
            ui.checkbox(
                &mut d.case_sensitive,
                catalog.get("dlg-find-match-case").unwrap_or("Match case"),
            );
            ui.checkbox(
                &mut d.use_regex,
                catalog
                    .get("dlg-find-regex")
                    .unwrap_or("Use regular expressions"),
            );
            ui.checkbox(
                &mut host.find_skip_comments,
                catalog
                    .get("dlg-find-skip-comments")
                    .unwrap_or("Skip Comments"),
            );
            ui.checkbox(
                &mut d.skip_tags,
                catalog
                    .get("dlg-find-skip-tags")
                    .unwrap_or("Skip Override Tags"),
            );
        });

        ui.add_space(6.0);
        ui.vertical(|ui| {
            let btn_w = 98.0_f32;
            let btn_h = 24.0_f32;
            let btn_size = Vec2::new(btn_w, btn_h);
            let next_lbl = catalog.get("dlg-find-next").unwrap_or("Find next");
            let next_btn = ui.add_enabled(valid, egui::Button::new(next_lbl).min_size(btn_size));
            if next_btn.clicked() {
                d.push_history();
                out = Some(DialogAction::FindNext);
            }
            if is_replace {
                ui.add_space(3.0);
                let rep_lbl = catalog
                    .get("dlg-find-replace-next")
                    .unwrap_or("Replace next");
                if ui
                    .add_enabled(valid, egui::Button::new(rep_lbl).min_size(btn_size))
                    .clicked()
                {
                    d.push_history();
                    out = Some(DialogAction::ReplaceOne);
                }
                ui.add_space(3.0);
                let rep_all_lbl = catalog.get("dlg-find-replace-all").unwrap_or("Replace all");
                if ui
                    .add_enabled(valid, egui::Button::new(rep_all_lbl).min_size(btn_size))
                    .clicked()
                {
                    d.push_history();
                    out = Some(DialogAction::ReplaceAll);
                }
            }
            ui.add_space(3.0);
            let cancel_lbl = catalog.get("btn-cancel").unwrap_or("Cancel");
            if ui
                .add(egui::Button::new(cancel_lbl).min_size(btn_size))
                .clicked()
            {
                out = Some(DialogAction::Close);
            }
        });
    });

    ui.add_space(6.0);
    ui.columns(2, |cols| {
        cols[0].group(|ui| {
            ui.set_min_width(ui.available_width());
            ui.label(
                RichText::new(catalog.get("dlg-find-in-field").unwrap_or("In Field"))
                    .small()
                    .strong(),
            );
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
            });
            ui.horizontal(|ui| {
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

        cols[1].group(|ui| {
            ui.set_min_width(ui.available_width());
            ui.label(
                RichText::new(catalog.get("dlg-find-limit-to").unwrap_or("Limit to"))
                    .small()
                    .strong(),
            );
            ui.radio_value(
                &mut d.selected_only,
                false,
                catalog.get("dlg-find-all-rows").unwrap_or("All rows"),
            );
            ui.radio_value(
                &mut d.selected_only,
                true,
                catalog
                    .get("dlg-find-selected-rows")
                    .unwrap_or("Selected rows"),
            );
        });
    });

    reserved_status_slot(ui, 18.0, |ui| {
        if let Some(ref msg) = host.find_status_msg {
            ui.colored_label(rgba(palette.text_secondary), msg);
        } else if !valid {
            ui.colored_label(
                rgba(palette.text_secondary),
                catalog
                    .get("dlg-find-enter-hint")
                    .unwrap_or("Enter search text to find."),
            );
        }
    });

    out
}

/// Renders Aegisub 3.5.1 Resample Resolution dialog (`Source Resolution`, `Destination Resolution`,
/// `Aspect Ratio Handling` 4 radios incl. `Manual`, `Margin offset` + `Symmetrical`, and `Help`).
#[allow(clippy::too_many_lines)]
pub(crate) fn show_resample_dialog(
    ui: &mut Ui,
    host: &mut DialogHostState,
    palette: &Palette,
    catalog: &Catalog,
) -> Option<DialogAction> {
    let mut out = None;
    let re = &mut host.resample_extra;
    let d = &mut host.models.resample;

    ui.columns(2, |cols| {
        cols[0].group(|ui| {
            ui.set_min_width(ui.available_width());
            ui.label(
                RichText::new(
                    catalog
                        .get("dlg-resample-source-title")
                        .unwrap_or("Source Resolution"),
                )
                .small()
                .strong(),
            );
            ui.horizontal(|ui| {
                let mut sx = re.source_x;
                let mut sy = re.source_y;
                let width_resp = ui.add(egui::DragValue::new(&mut sx).range(1..=16384));
                width_resp.widget_info(|| {
                    labeled_drag_info(ui.is_enabled(), f64::from(sx), "Source width")
                });
                ui.label("×");
                let height_resp = ui.add(egui::DragValue::new(&mut sy).range(1..=16384));
                height_resp.widget_info(|| {
                    labeled_drag_info(ui.is_enabled(), f64::from(sy), "Source height")
                });
                if width_resp.changed() || height_resp.changed() {
                    re.source_x = sx;
                    re.source_y = sy;
                    re.source_override_active = true;
                    d.source_override = Some((sx, sy));
                }
                if ui
                    .button(
                        catalog
                            .get("dlg-resample-from-script")
                            .unwrap_or("From script"),
                    )
                    .clicked()
                {
                    re.source_x = re.script_width.max(1);
                    re.source_y = re.script_height.max(1);
                    re.source_override_active = false;
                    d.source_override = None;
                    if !re.script_ycbcr_matrix.is_empty() {
                        re.source_ycbcr_matrix.clone_from(&re.script_ycbcr_matrix);
                    }
                }
            });
            ui.horizontal(|ui| {
                ui.label(
                    catalog
                        .get("dlg-resample-ycbcr-matrix")
                        .unwrap_or("YCbCr Matrix:"),
                );
                let cur = if re.source_ycbcr_matrix.is_empty() {
                    "None"
                } else {
                    re.source_ycbcr_matrix.as_str()
                };
                egui::ComboBox::from_id_salt("resample_src_ycbcr")
                    .width(96.0)
                    .selected_text(cur)
                    .show_ui(ui, |ui| {
                        for m in YCBCR_MATRICES {
                            ui.selectable_value(&mut re.source_ycbcr_matrix, m.to_owned(), m);
                        }
                    });
            });
        });

        cols[1].group(|ui| {
            ui.set_min_width(ui.available_width());
            ui.label(
                RichText::new(
                    catalog
                        .get("dlg-resample-dest-title")
                        .unwrap_or("Destination Resolution"),
                )
                .small()
                .strong(),
            );
            ui.horizontal(|ui| {
                let dx = ui.add(egui::DragValue::new(&mut d.dest_x).range(1..=16384));
                focus_first_on_open(ui, ActiveDialog::Resample, &dx);
                dx.widget_info(|| {
                    labeled_drag_info(ui.is_enabled(), f64::from(d.dest_x), "Destination width")
                });
                ui.label("×");
                let dy = ui.add(egui::DragValue::new(&mut d.dest_y).range(1..=16384));
                dy.widget_info(|| {
                    labeled_drag_info(ui.is_enabled(), f64::from(d.dest_y), "Destination height")
                });
                let vid_ok = re.video_loaded && re.video_width > 0 && re.video_height > 0;
                if ui
                    .add_enabled(
                        vid_ok,
                        egui::Button::new(
                            catalog
                                .get("dlg-resample-from-video")
                                .unwrap_or("From video"),
                        ),
                    )
                    .clicked()
                {
                    d.dest_x = re.video_width;
                    d.dest_y = re.video_height;
                    if !re.video_ycbcr_matrix.is_empty() {
                        d.ycbcr_matrix = Some(re.video_ycbcr_matrix.clone());
                    }
                }
            });
            ui.horizontal(|ui| {
                ui.label(
                    catalog
                        .get("dlg-resample-ycbcr-matrix")
                        .unwrap_or("YCbCr Matrix:"),
                );
                let cur = d.ycbcr_matrix.as_deref().unwrap_or("None").to_owned();
                egui::ComboBox::from_id_salt("resample_dst_ycbcr")
                    .width(96.0)
                    .selected_text(&cur)
                    .show_ui(ui, |ui| {
                        for m in YCBCR_MATRICES {
                            let sel = cur == m;
                            if ui.selectable_label(sel, m).clicked() {
                                d.ycbcr_matrix = if m == "None" {
                                    None
                                } else {
                                    Some(m.to_owned())
                                };
                            }
                        }
                    });
            });
        });
    });

    ui.add_space(6.0);
    ui.columns(2, |cols| {
        cols[0].group(|ui| {
            ui.set_min_width(ui.available_width());
            ui.label(
                RichText::new(
                    catalog
                        .get("dlg-resample-ar-title")
                        .unwrap_or("Aspect Ratio Handling"),
                )
                .small()
                .strong(),
            );
            let stretch_sel = !re.manual_ar && d.ar_mode == ArModeKind::Stretch;
            if ui
                .radio(
                    stretch_sel,
                    catalog.get("dlg-resample-ar-stretch").unwrap_or("Stretch"),
                )
                .clicked()
            {
                re.manual_ar = false;
                d.ar_mode = ArModeKind::Stretch;
            }
            let add_sel = !re.manual_ar && d.ar_mode == ArModeKind::AddBorders;
            if ui
                .radio(
                    add_sel,
                    catalog.get("dlg-resample-ar-add").unwrap_or("Add borders"),
                )
                .clicked()
            {
                re.manual_ar = false;
                d.ar_mode = ArModeKind::AddBorders;
            }
            let rem_sel = !re.manual_ar && d.ar_mode == ArModeKind::RemoveBorders;
            if ui
                .radio(
                    rem_sel,
                    catalog
                        .get("dlg-resample-ar-crop")
                        .unwrap_or("Remove borders"),
                )
                .clicked()
            {
                re.manual_ar = false;
                d.ar_mode = ArModeKind::RemoveBorders;
            }
            if ui
                .radio(
                    re.manual_ar,
                    catalog.get("dlg-resample-ar-manual").unwrap_or("Manual"),
                )
                .clicked()
            {
                re.manual_ar = true;
            }
        });

        cols[1].group(|ui| {
            ui.set_min_width(ui.available_width());
            ui.label(
                RichText::new(
                    catalog
                        .get("dlg-resample-margin-offset")
                        .unwrap_or("Margin offset"),
                )
                .small()
                .strong(),
            );
            ui.add_enabled_ui(re.manual_ar, |ui| {
                ui.horizontal(|ui| {
                    ui.add_space(46.0);
                    let mt = ui.add(egui::DragValue::new(&mut d.margin_top).prefix("T:"));
                    mt.widget_info(|| {
                        labeled_drag_info(ui.is_enabled(), f64::from(d.margin_top), "Margin Top")
                    });
                    if mt.changed() && re.symmetrical {
                        d.margin_bottom = d.margin_top;
                    }
                });
                ui.horizontal(|ui| {
                    let ml = ui.add(egui::DragValue::new(&mut d.margin_left).prefix("L:"));
                    ml.widget_info(|| {
                        labeled_drag_info(ui.is_enabled(), f64::from(d.margin_left), "Margin Left")
                    });
                    if ml.changed() && re.symmetrical {
                        d.margin_right = d.margin_left;
                    }
                    let mr = ui.add(egui::DragValue::new(&mut d.margin_right).prefix("R:"));
                    mr.widget_info(|| {
                        labeled_drag_info(
                            ui.is_enabled(),
                            f64::from(d.margin_right),
                            "Margin Right",
                        )
                    });
                    if mr.changed() && re.symmetrical {
                        d.margin_left = d.margin_right;
                    }
                });
                ui.horizontal(|ui| {
                    ui.add_space(46.0);
                    let mb = ui.add(egui::DragValue::new(&mut d.margin_bottom).prefix("B:"));
                    mb.widget_info(|| {
                        labeled_drag_info(
                            ui.is_enabled(),
                            f64::from(d.margin_bottom),
                            "Margin Bottom",
                        )
                    });
                    if mb.changed() && re.symmetrical {
                        d.margin_top = d.margin_bottom;
                    }
                });
                if ui
                    .checkbox(
                        &mut re.symmetrical,
                        catalog
                            .get("dlg-resample-symmetrical")
                            .unwrap_or("Symmetrical"),
                    )
                    .changed()
                    && re.symmetrical
                {
                    d.margin_right = d.margin_left;
                    d.margin_bottom = d.margin_top;
                }
            });
        });
    });

    let valid = d.validate().is_ok();
    let err_msg = d.validate().err().map(|e| e.to_string());
    reserved_status_slot(ui, 18.0, |ui| {
        if let Some(msg) = err_msg {
            ui.colored_label(rgba(palette.error), msg);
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
        out = Some(DialogAction::ApplyResample);
    } else if canc_c {
        out = Some(DialogAction::Close);
    } else if help_c {
        out = Some(DialogAction::OpenHelp(HelpTopic::ResampleResolution));
    }

    out
}

fn match_style_completion<'a>(styles: &'a [String], query: &str) -> Option<&'a str> {
    let q = query.trim();
    if q.is_empty() {
        return styles.first().map(String::as_str);
    }
    if let Some(exact) = styles.iter().find(|s| s.eq_ignore_ascii_case(q)) {
        return Some(exact.as_str());
    }
    let q_low = q.to_ascii_lowercase();
    styles
        .iter()
        .find(|s| s.to_ascii_lowercase().starts_with(&q_low))
        .map(String::as_str)
}

/// Renders Aegisub 3.5.1 Styling Assistant (`Current line`, `Styles available`, `Set style`,
/// `Keys`, `[x] Seek video to line start time`, `Actions`: Play Audio / Play Video, `Cancel`/`Help`).
#[allow(clippy::too_many_lines)]
pub(crate) fn show_styling_assistant_dialog(
    ui: &mut Ui,
    host: &mut DialogHostState,
    palette: &Palette,
    catalog: &Catalog,
) -> Option<DialogAction> {
    let mut out = None;
    let sa = &mut host.styling_assistant;

    ui.group(|ui| {
        ui.set_min_width(ui.available_width());
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(catalog.get("dlg-sa-current-line").unwrap_or("Current line"))
                    .small()
                    .strong(),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let mut pos = String::new();
                let cur_n = (sa.line_index + 1).to_string();
                let tot_n = sa.total_lines.max(1).to_string();
                if !catalog.format_into(
                    "dlg-assistant-line-counter",
                    &[("cur", &cur_n), ("total", &tot_n)],
                    &mut pos,
                ) {
                    pos = format!("{cur_n}/{tot_n}");
                }
                ui.small(pos);
            });
        });
        ScrollArea::vertical()
            .id_salt("styling_assistant_cur_line")
            .max_height(58.0)
            .show(ui, |ui| {
                ui.add(egui::Label::new(sa.current_line_text.as_str()).wrap());
            });
    });

    ui.add_space(6.0);
    ui.columns(2, |cols| {
        cols[0].group(|ui| {
            ui.set_min_width(ui.available_width());
            ui.label(
                RichText::new(
                    catalog
                        .get("dlg-sa-styles-available")
                        .unwrap_or("Styles available"),
                )
                .small()
                .strong(),
            );
            ui_theme::sunken_list_frame(ui).show(ui, |ui| {
                ScrollArea::vertical()
                    .id_salt("styling_assistant_list")
                    .max_height(190.0)
                    .show(ui, |ui| {
                        for st in sa.available_styles.clone() {
                            let is_cur = sa.set_style_buf.eq_ignore_ascii_case(&st);
                            let resp = ui.selectable_label(is_cur, &st);
                            if resp.clicked() {
                                sa.set_style_buf.clone_from(&st);
                            }
                            if resp.double_clicked() {
                                sa.set_style_buf.clone_from(&st);
                                out = Some(DialogAction::StylingSetStyle(st));
                            }
                        }
                    });
            });
        });

        cols[1].vertical(|ui| {
            ui.group(|ui| {
                ui.set_min_width(ui.available_width());
                ui.label(
                    RichText::new(catalog.get("dlg-sa-set-style").unwrap_or("Set style"))
                        .small()
                        .strong(),
                );
                let set_id = ui.make_persistent_id("sa_set_style_input");
                let set_resp = ui.add(
                    TextEdit::singleline(&mut sa.set_style_buf)
                        .id(set_id)
                        .desired_width(ui.available_width()),
                );
                focus_first_on_open(ui, ActiveDialog::StylingAssistant, &set_resp);
                if sa.request_focus {
                    set_resp.request_focus();
                    sa.request_focus = false;
                }
                if let Some(matched) =
                    match_style_completion(&sa.available_styles, &sa.set_style_buf)
                    && !sa.set_style_buf.trim().is_empty()
                    && !matched.eq_ignore_ascii_case(sa.set_style_buf.trim())
                {
                    ui.colored_label(rgba(palette.text_secondary), format!("-> {matched}"));
                }
            });

            ui.add_space(4.0);
            ui.group(|ui| {
                ui.set_min_width(ui.available_width());
                ui.label(
                    RichText::new(catalog.get("dlg-assistant-keys").unwrap_or("Keys"))
                        .small()
                        .strong(),
                );
                ui.small(
                    catalog
                        .get("dlg-sa-key-enter")
                        .unwrap_or("Enter: Apply & Next"),
                );
                ui.small(
                    catalog
                        .get("dlg-sa-key-pg")
                        .unwrap_or("PgUp / PgDn: Prev / Next"),
                );
                ui.small(
                    catalog
                        .get("dlg-sa-key-he")
                        .unwrap_or("Home / End: Video / Audio"),
                );
                ui.small(catalog.get("dlg-sa-key-f8").unwrap_or("F8: Preview"));
            });

            ui.add_space(4.0);
            ui.checkbox(
                &mut sa.seek_to_line,
                catalog
                    .get("dlg-sa-seek-video")
                    .unwrap_or("Seek video to line start time"),
            );

            ui.add_space(4.0);
            ui.group(|ui| {
                ui.set_min_width(ui.available_width());
                ui.label(
                    RichText::new(catalog.get("dlg-assistant-actions").unwrap_or("Actions"))
                        .small()
                        .strong(),
                );
                ui.horizontal(|ui| {
                    if ui
                        .button(
                            catalog
                                .get("dlg-assistant-play-audio")
                                .unwrap_or("Play Audio"),
                        )
                        .clicked()
                    {
                        out = Some(DialogAction::StylingPlayAudio);
                    }
                    if ui
                        .button(
                            catalog
                                .get("dlg-assistant-play-video")
                                .unwrap_or("Play Video"),
                        )
                        .clicked()
                    {
                        out = Some(DialogAction::StylingPlayVideo);
                    }
                });
            });
        });
    });

    if out.is_none() {
        let enter = ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter));
        let pgup = ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::PageUp));
        let pgdn = ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::PageDown));
        let f8 = ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::F8));
        let text_focused = ui
            .ctx()
            .memory(|m| m.has_focus(ui.make_persistent_id("sa_set_style_input")));
        let home = !text_focused && ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Home));
        let end = !text_focused && ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::End));

        if enter {
            let chosen = match_style_completion(&sa.available_styles, &sa.set_style_buf)
                .map_or_else(|| sa.set_style_buf.clone(), str::to_owned);
            if !chosen.is_empty() {
                sa.set_style_buf.clone_from(&chosen);
                out = Some(DialogAction::StylingSetStyle(chosen));
            }
        } else if pgup {
            out = Some(DialogAction::StylingPrevLine);
        } else if pgdn {
            out = Some(DialogAction::StylingNextLine);
        } else if f8 || home {
            out = Some(DialogAction::StylingPlayVideo);
        } else if end {
            out = Some(DialogAction::StylingPlayAudio);
        }
    }

    ui.add_space(6.0);
    let cancel_lbl = catalog.get("btn-cancel").unwrap_or("Cancel");
    let help_lbl = catalog.get("btn-help").unwrap_or("Help");
    let [help_c, canc_c] =
        ui_theme::dialog_footer_buttons(ui, [(help_lbl, true, false), (cancel_lbl, true, false)]);
    if help_c {
        out = Some(DialogAction::OpenHelp(HelpTopic::StylingAssistant));
    } else if canc_c {
        out = Some(DialogAction::Close);
    }

    out
}

/// Splits adjacent leading `{...}` override blocks from `text`, returning
/// `(leading_tags, body_text)`. Only complete `{...}` blocks starting at byte 0 are treated as
/// leading override tags so plain `{` in text is left untouched.
#[must_use]
pub fn split_leading_override_tags(text: &str) -> (&str, &str) {
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() && bytes[i] == b'{' {
        if let Some(rel_close) = text[i + 1..].find('}') {
            i = i + 1 + rel_close + 1;
        } else {
            break;
        }
    }
    (&text[..i], &text[i..])
}

/// Builds a wrapped [`LayoutJob`] where `{...}` ASS override tag blocks are rendered in accent blue.
pub(crate) fn build_ass_highlighted_job(
    text: &str,
    max_width: f32,
    normal_col: Color32,
    tag_col: Color32,
) -> LayoutJob {
    let mut job = LayoutJob::default();
    job.wrap.max_width = max_width.max(40.0);
    let font = FontId::proportional(13.0);
    let fmt_normal = TextFormat::simple(font.clone(), normal_col);
    let fmt_tag = TextFormat::simple(font, tag_col);
    let bytes = text.as_bytes();
    let mut i = 0usize;
    let mut plain_start = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'{' {
            if i > plain_start {
                job.append(&text[plain_start..i], 0.0, fmt_normal.clone());
            }
            let close = text[i + 1..]
                .find('}')
                .map_or(bytes.len(), |rel| i + 1 + rel + 1);
            job.append(&text[i..close], 0.0, fmt_tag.clone());
            i = close;
            plain_start = close;
        } else {
            i += 1;
        }
    }
    if plain_start < text.len() {
        job.append(&text[plain_start..], 0.0, fmt_normal);
    }
    job
}

/// Renders Aegisub 3.5.1 Translation Assistant (`Original`, `Translation` multiline, `Keys`,
/// `[x] Enable preview`, `Actions`: Play Audio / Play Video, `Cancel`/`Help`).
#[allow(clippy::too_many_lines)]
pub(crate) fn show_translation_assistant_dialog(
    ui: &mut Ui,
    host: &mut DialogHostState,
    palette: &Palette,
    catalog: &Catalog,
) -> Option<DialogAction> {
    let mut out = None;
    let ta = &mut host.translation_assistant;

    ui.group(|ui| {
        ui.set_min_width(ui.available_width());
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(catalog.get("dlg-ta-original").unwrap_or("Original"))
                    .small()
                    .strong(),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let mut counter = String::new();
                let cur_n = (ta.line_index + 1).to_string();
                let tot_n = ta.total_lines.max(1).to_string();
                if !catalog.format_into(
                    "dlg-ta-current-line-fmt",
                    &[("cur", &cur_n), ("total", &tot_n)],
                    &mut counter,
                ) {
                    counter = format!("Current line: {cur_n}/{tot_n}");
                }
                ui.small(counter);
            });
        });
        let avail_w = (ui.available_width() - 10.0).max(80.0);
        let job = build_ass_highlighted_job(
            &ta.original_text,
            avail_w,
            rgba(palette.text_primary),
            rgba(palette.focus_ring),
        );
        ScrollArea::vertical()
            .id_salt("ta_original_scroll")
            .max_height(84.0)
            .show(ui, |ui| {
                ui.add(egui::Label::new(job).wrap());
            });
    });

    ui.add_space(6.0);
    let tr_id = ui.make_persistent_id("ta_translation_multiline");

    // Intercept keyboard shortcuts before TextEdit::multiline consumes Enter / Shift+Enter.
    let shift_enter = ui.input_mut(|i| i.consume_key(Modifiers::SHIFT, Key::Enter));
    let plain_enter = ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter));
    let insert_key = ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Insert));
    let ctrl_delete = ui.input_mut(|i| i.consume_key(Modifiers::CTRL, Key::Delete));
    let pgup = ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::PageUp));
    let pgdn = ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::PageDown));
    let f8 = ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::F8));

    if shift_enter {
        if let Some(mut state) = egui::TextEdit::load_state(ui.ctx(), tr_id)
            && let Some(range) = state.cursor.char_range()
        {
            let cur_chars =
                usize::from(range.primary.index).min(ta.translation_buf.chars().count());
            let byte_pos = ta
                .translation_buf
                .char_indices()
                .nth(cur_chars)
                .map_or(ta.translation_buf.len(), |(b, _)| b);
            ta.translation_buf.insert_str(byte_pos, r"\N");
            let next_c = cur_chars + 2;
            state
                .cursor
                .set_char_range(Some(CCursorRange::one(CCursor::new(next_c))));
            state.store(ui.ctx(), tr_id);
        } else {
            ta.translation_buf.push_str(r"\N");
        }
    }
    if insert_key {
        ta.translation_buf.clone_from(&ta.plain_original);
    }

    ui.group(|ui| {
        ui.set_min_width(ui.available_width());
        ui.label(
            RichText::new(catalog.get("dlg-ta-translation").unwrap_or("Translation"))
                .small()
                .strong(),
        );
        let te_out = TextEdit::multiline(&mut ta.translation_buf)
            .id(tr_id)
            .desired_rows(4)
            .desired_width(ui.available_width())
            .show(ui);
        focus_first_on_open(ui, ActiveDialog::TranslationAssistant, &te_out.response);
        if ta.request_focus {
            te_out.response.request_focus();
            ta.request_focus = false;
        }
    });

    ui.add_space(6.0);
    ui.columns(2, |cols| {
        cols[0].group(|ui| {
            ui.set_min_width(ui.available_width());
            ui.label(
                RichText::new(catalog.get("dlg-assistant-keys").unwrap_or("Keys"))
                    .small()
                    .strong(),
            );
            ui.small(
                catalog
                    .get("dlg-ta-key-enter")
                    .unwrap_or("Enter: Commit & Next"),
            );
            ui.small(
                catalog
                    .get("dlg-ta-key-shift-enter")
                    .unwrap_or(r"Shift+Enter: Insert \N"),
            );
            ui.small(
                catalog
                    .get("dlg-ta-key-insert")
                    .unwrap_or("Insert: Copy Original"),
            );
            ui.small(
                catalog
                    .get("dlg-ta-key-pg")
                    .unwrap_or("PgUp / PgDn: Prev / Next"),
            );
            ui.small(
                catalog
                    .get("dlg-ta-key-del")
                    .unwrap_or("Ctrl+Del: Delete Line"),
            );
            ui.small(
                catalog
                    .get("dlg-ta-key-he")
                    .unwrap_or("Home / End: Video / Audio"),
            );
            ui.small(catalog.get("dlg-ta-key-f8").unwrap_or("F8: Preview"));
            ui.add_space(4.0);
            ui.checkbox(
                &mut ta.enable_preview,
                catalog
                    .get("dlg-ta-enable-preview")
                    .unwrap_or("Enable preview"),
            );
        });

        cols[1].group(|ui| {
            ui.set_min_width(ui.available_width());
            ui.label(
                RichText::new(catalog.get("dlg-assistant-actions").unwrap_or("Actions"))
                    .small()
                    .strong(),
            );
            if ui
                .button(
                    catalog
                        .get("dlg-assistant-play-audio")
                        .unwrap_or("Play Audio"),
                )
                .clicked()
            {
                out = Some(DialogAction::TranslationPlayAudio);
            }
            ui.add_space(4.0);
            if ui
                .button(
                    catalog
                        .get("dlg-assistant-play-video")
                        .unwrap_or("Play Video"),
                )
                .clicked()
            {
                out = Some(DialogAction::TranslationPlayVideo);
            }
        });
    });

    if out.is_none() {
        let tr_focused = ui.ctx().memory(|m| m.has_focus(tr_id));
        let home = !tr_focused && ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Home));
        let end = !tr_focused && ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::End));
        if plain_enter {
            out = Some(DialogAction::TranslationCommitNext(
                ta.translation_buf.clone(),
            ));
        } else if ctrl_delete {
            out = Some(DialogAction::TranslationDeleteCurrentLine);
        } else if pgup {
            out = Some(DialogAction::TranslationPrevLine);
        } else if pgdn {
            out = Some(DialogAction::TranslationNextLine);
        } else if f8 || home {
            out = Some(DialogAction::TranslationPlayVideo);
        } else if end {
            out = Some(DialogAction::TranslationPlayAudio);
        }
    }

    ui.add_space(6.0);
    let cancel_lbl = catalog.get("btn-cancel").unwrap_or("Cancel");
    let help_lbl = catalog.get("btn-help").unwrap_or("Help");
    let [help_c, canc_c] =
        ui_theme::dialog_footer_buttons(ui, [(help_lbl, true, false), (cancel_lbl, true, false)]);
    if help_c {
        out = Some(DialogAction::OpenHelp(HelpTopic::TranslationAssistant));
    } else if canc_c {
        out = Some(DialogAction::Close);
    }

    out
}
