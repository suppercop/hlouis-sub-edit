//! Full Aegisub 3.5.1 Style Editor UI (`egui 0.37`) backed by [`style_editor::StyleDraft`]
//! and live RGBA preview via [`crate::preview::StylePreviewTarget`].

use crate::preview::{PreviewBackdrop, StylePreviewCache, StylePreviewTarget};
use ass_core::{AssStyle, EditCommand, ScriptFile};
use egui::{Color32, RichText, ScrollArea, Stroke, Ui, Vec2, WidgetInfo};
use i18n_catalog::Catalog;
use std::borrow::Cow;
use style_editor::{AssColor, BorderStyle, StyleDraft, apply_style_edit};
use theme::Palette;
use ui_theme::rgba;

pub use ui_theme::{
    exact_color_edit_button_srgb, hsv_to_srgb, hue_pointer_to_h, srgb_to_hsv, sv_pointer_to_srgb,
};

/// Well-known ASS Windows charset encoding presets (including `-1` = Auto/Default).
pub const ENCODING_PRESETS: &[(i32, &str)] = &[
    (-1, "-1 - Auto / Default (libass)"),
    (0, "0 - ANSI"),
    (1, "1 - Default"),
    (128, "128 - Shift-JIS (Japanese)"),
    (129, "129 - Hangeul (Korean)"),
    (134, "134 - GB2312 (Simplified Chinese)"),
    (136, "136 - Chinese Big5 (Traditional)"),
    (161, "161 - Greek"),
    (162, "162 - Turkish"),
    (163, "163 - Vietnamese"),
    (177, "177 - Hebrew"),
    (178, "178 - Arabic"),
    (186, "186 - Baltic"),
    (204, "204 - Russian (Cyrillic)"),
    (222, "222 - Thai"),
    (238, "238 - East European"),
];

const ALIGNMENT_GRID: [[(u8, &str); 3]; 3] = [
    [(7, "7"), (8, "8"), (9, "9")],
    [(4, "4"), (5, "5"), (6, "6")],
    [(1, "1"), (2, "2"), (3, "3")],
];

#[inline]
fn labeled_drag_info(enabled: bool, value: f64, label: &str) -> WidgetInfo {
    let mut info = WidgetInfo::drag_value(enabled, value);
    info.label = Some(label.to_owned());
    info
}

/// Whether the Style Editor is editing a style in the active script or in a storage catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StyleEditTarget {
    /// Style belonging to the active [`ScriptFile`].
    Script { original_name: String },
    /// Style belonging to the active storage catalog at `index`.
    Storage { catalog_name: String, index: usize },
}

/// Outcome returned by [`show_style_editor`].
#[derive(Debug, Clone)]
pub enum StyleEditorAction {
    /// No button confirmed this frame.
    None,
    /// Apply an atomic [`EditCommand`] to the active script (with `close` = OK vs Apply).
    CommitScriptEdit {
        description: String,
        command: EditCommand,
        updated_name: String,
        close: bool,
    },
    /// Update a style inside the active storage catalog (with `close` = OK vs Apply).
    CommitStorageEdit {
        catalog_name: String,
        index: usize,
        style: AssStyle,
        close: bool,
    },
    /// Cancel and close the editor without saving changes.
    Cancel,
}

/// Persistent UI state for the full Style Editor dialog.
#[derive(Debug)]
pub struct StyleEditorState {
    pub target: StyleEditTarget,
    pub draft: StyleDraft,
    /// When renaming a script style, propagate the rename to event `Style` fields and `\r` tags.
    pub propagate_rename: bool,
    /// Whether the editor was opened from the Styles Manager (so closing returns there).
    pub return_to_manager: bool,
    /// Preview backdrop mode (checkerboard or solid RGB).
    pub preview_backdrop: PreviewBackdrop,
    /// Cached solid RGB when toggling solid backdrop.
    pub preview_solid_rgb: [u8; 3],
    /// Inline validation / apply error message.
    pub error_message: Option<String>,
    /// Live RGBA texture cache keyed by draft hash.
    pub preview_cache: StylePreviewCache,
}

impl Default for StyleEditorState {
    fn default() -> Self {
        let style = AssStyle::default();
        Self::for_script_style(&style, false)
    }
}

impl StyleEditorState {
    /// Opens the Style Editor targeting an existing script [`AssStyle`].
    #[must_use]
    pub fn for_script_style(style: &AssStyle, return_to_manager: bool) -> Self {
        Self {
            target: StyleEditTarget::Script {
                original_name: style.name().to_owned(),
            },
            draft: StyleDraft::from_style(style),
            propagate_rename: true,
            return_to_manager,
            preview_backdrop: PreviewBackdrop::Checkerboard,
            preview_solid_rgb: [28, 36, 52],
            error_message: None,
            preview_cache: StylePreviewCache::default(),
        }
    }

    /// Opens the Style Editor targeting a storage catalog [`AssStyle`].
    #[must_use]
    pub fn for_storage_style(
        catalog_name: impl Into<String>,
        index: usize,
        style: &AssStyle,
    ) -> Self {
        Self {
            target: StyleEditTarget::Storage {
                catalog_name: catalog_name.into(),
                index,
            },
            draft: StyleDraft::from_style(style),
            propagate_rename: false,
            return_to_manager: true,
            preview_backdrop: PreviewBackdrop::Checkerboard,
            preview_solid_rgb: [28, 36, 52],
            error_message: None,
            preview_cache: StylePreviewCache::default(),
        }
    }

    /// Loads `style_name` from `script` (falling back to the first style or default style).
    pub fn load_from_script(
        &mut self,
        script: &ScriptFile,
        style_name: Option<&str>,
        return_to_manager: bool,
    ) {
        let found = style_name
            .and_then(|n| script.styles().find(|s| s.name() == n))
            .or_else(|| script.styles().next());
        let style = found.cloned().unwrap_or_else(AssStyle::default);
        self.target = StyleEditTarget::Script {
            original_name: style.name().to_owned(),
        };
        self.draft = StyleDraft::from_style(&style);
        self.propagate_rename = true;
        self.return_to_manager = return_to_manager;
        self.error_message = None;
        self.preview_cache.invalidate();
    }

    /// Validates and builds the commit action for the current target.
    pub fn build_commit_action(&mut self, script: &ScriptFile, close: bool) -> StyleEditorAction {
        match &self.target {
            StyleEditTarget::Script { original_name } => {
                let orig = original_name.clone();
                match apply_style_edit(script, &orig, &mut self.draft, self.propagate_rename) {
                    Ok(command) => {
                        let updated_name = self.draft.name.clone();
                        self.error_message = None;
                        self.target = StyleEditTarget::Script {
                            original_name: updated_name.clone(),
                        };
                        StyleEditorAction::CommitScriptEdit {
                            description: format!("edit style '{updated_name}'"),
                            command,
                            updated_name,
                            close,
                        }
                    }
                    Err(err) => {
                        self.error_message = Some(err.to_string());
                        StyleEditorAction::None
                    }
                }
            }
            StyleEditTarget::Storage {
                catalog_name,
                index,
            } => {
                if let Err(err) = self.draft.validate_and_clamp() {
                    self.error_message = Some(err.to_string());
                    return StyleEditorAction::None;
                }
                let mut updated = AssStyle::default();
                self.draft.write_into(&mut updated);
                self.error_message = None;
                StyleEditorAction::CommitStorageEdit {
                    catalog_name: catalog_name.clone(),
                    index: *index,
                    style: updated,
                    close,
                }
            }
        }
    }
}

/// Formats `AssColor` as `&HAABBGGRR` into a 10-byte stack buffer (zero heap allocations).
#[inline]
fn format_ass_color_stack(col: AssColor, buf: &mut [u8; 10]) -> &str {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    buf[0] = b'&';
    buf[1] = b'H';
    buf[2] = HEX[usize::from(col.alpha >> 4)];
    buf[3] = HEX[usize::from(col.alpha & 0x0F)];
    buf[4] = HEX[usize::from(col.b >> 4)];
    buf[5] = HEX[usize::from(col.b & 0x0F)];
    buf[6] = HEX[usize::from(col.g >> 4)];
    buf[7] = HEX[usize::from(col.g & 0x0F)];
    buf[8] = HEX[usize::from(col.r >> 4)];
    buf[9] = HEX[usize::from(col.r & 0x0F)];
    std::str::from_utf8(buf).unwrap_or("&H00000000")
}

fn ass_color_row(ui: &mut Ui, label: &str, col: &mut AssColor, border: Color32) {
    ui.horizontal(|ui| {
        let lbl = ui.label(label);
        let mut rgb = [col.r, col.g, col.b];
        if exact_color_edit_button_srgb(ui, label.trim(), &mut rgb)
            .labelled_by(lbl.id)
            .changed()
        {
            col.r = rgb[0];
            col.g = rgb[1];
            col.b = rgb[2];
        }
        let alpha_resp = ui.add(
            egui::DragValue::new(&mut col.alpha)
                .prefix("Alpha: ")
                .range(0..=255),
        );
        let trimmed = label.trim().trim_end_matches(':');
        alpha_resp.widget_info(|| {
            let mut info = WidgetInfo::drag_value(ui.is_enabled(), f64::from(col.alpha));
            info.label = Some(format!("{trimmed} Alpha"));
            info
        });
        let preview_alpha = 255u8.saturating_sub(col.alpha);
        let swatch = Color32::from_rgba_unmultiplied(col.r, col.g, col.b, preview_alpha);
        let (r, _) = ui.allocate_exact_size(Vec2::new(14.0, 14.0), egui::Sense::hover());
        ui.painter().rect_filled(r, 2.0, swatch);
        ui.painter()
            .rect_stroke(r, 2.0, Stroke::new(0.5, border), egui::StrokeKind::Inside);
        let mut hex_buf = [0u8; 10];
        ui.monospace(format_ass_color_stack(*col, &mut hex_buf));
    });
}

fn encoding_label(code: i32) -> Cow<'static, str> {
    for &(c, label) in ENCODING_PRESETS {
        if c == code {
            return Cow::Borrowed(label);
        }
    }
    Cow::Owned(format!("{code} - Custom"))
}

/// Renders the full Style Editor dialog contents into `ui`.
#[allow(clippy::too_many_lines)]
pub fn show_style_editor(
    ui: &mut Ui,
    state: &mut StyleEditorState,
    script: &ScriptFile,
    available_fonts: &[String],
    preview_target: Option<&dyn StylePreviewTarget>,
    palette: &Palette,
    catalog: &Catalog,
) -> StyleEditorAction {
    let mut action = StyleEditorAction::None;
    let border = rgba(palette.border);
    let error_color = rgba(palette.error);

    ScrollArea::vertical()
        .id_salt("hlouis_style_editor_scroll")
        .auto_shrink([false, true])
        .max_height(340.0)
        .show(ui, |ui| {
            // 1. Style name & rename propagation
            ui.horizontal(|ui| {
                let lbl = ui.label("Style name:");
                ui.text_edit_singleline(&mut state.draft.name)
                    .labelled_by(lbl.id);
                if let StyleEditTarget::Storage {
                    ref catalog_name, ..
                } = state.target
                {
                    ui.weak(format!("[Storage: {catalog_name}]"));
                }
            });
            if let StyleEditTarget::Script { ref original_name } = state.target
                && state.draft.name.trim() != original_name.as_str()
            {
                ui.checkbox(
                    &mut state.propagate_rename,
                    format!("Update all lines using '{original_name}' (including \\r tags)"),
                );
            }

            if let Some(ref err) = state.error_message {
                ui.colored_label(error_color, err);
            }

            // 2. Font family, size, style flags
            ui.group(|ui| {
                ui.label(RichText::new("Font").strong());
                ui.horizontal(|ui| {
                    let fam_lbl = ui.label("Family:");
                    ui.add(
                        egui::TextEdit::singleline(&mut state.draft.fontname).desired_width(170.0),
                    )
                    .labelled_by(fam_lbl.id);
                    if !available_fonts.is_empty() {
                        egui::ComboBox::from_id_salt("style_ed_font_picker")
                            .selected_text("Pick...")
                            .width(90.0)
                            .show_ui(ui, |ui| {
                                for fam in available_fonts {
                                    ui.selectable_value(
                                        &mut state.draft.fontname,
                                        fam.clone(),
                                        fam,
                                    );
                                }
                            })
                            .response
                            .labelled_by(fam_lbl.id);
                    }
                    let sz_lbl = ui.label("Size:");
                    ui.add(
                        egui::DragValue::new(&mut state.draft.fontsize)
                            .speed(0.5)
                            .range(1.0..=1000.0),
                    )
                    .labelled_by(sz_lbl.id);
                });
                ui.horizontal(|ui| {
                    ui.checkbox(&mut state.draft.bold, "Bold");
                    ui.checkbox(&mut state.draft.italic, "Italic");
                    ui.checkbox(&mut state.draft.underline, "Underline");
                    ui.checkbox(&mut state.draft.strike_out, "Strikeout");
                });
            });

            // 3. Colours & Alpha + Alignment & Margins side-by-side
            ui.columns(2, |cols| {
                cols[0].group(|ui| {
                    ui.label(RichText::new("Colours & Alpha (0=opaque, 255=transp.)").strong());
                    ass_color_row(ui, "Primary:  ", &mut state.draft.primary_color, border);
                    ass_color_row(ui, "Secondary:", &mut state.draft.secondary_color, border);
                    ass_color_row(ui, "Outline:  ", &mut state.draft.outline_color, border);
                    ass_color_row(ui, "Shadow:   ", &mut state.draft.back_color, border);
                });

                cols[1].group(|ui| {
                    ui.label(RichText::new("Alignment (\\an)").strong());
                    for row in ALIGNMENT_GRID {
                        ui.horizontal(|ui| {
                            for (an, label) in row {
                                ui.radio_value(&mut state.draft.alignment, an, label);
                            }
                        });
                    }
                    ui.separator();
                    ui.label(RichText::new("Margins").strong());
                    ui.horizontal(|ui| {
                        let ml = ui.add(
                            egui::DragValue::new(&mut state.draft.margin_l)
                                .prefix("L: ")
                                .range(0..=9999),
                        );
                        ml.widget_info(|| {
                            labeled_drag_info(
                                ui.is_enabled(),
                                f64::from(state.draft.margin_l),
                                "Margin Left",
                            )
                        });
                        let mr = ui.add(
                            egui::DragValue::new(&mut state.draft.margin_r)
                                .prefix("R: ")
                                .range(0..=9999),
                        );
                        mr.widget_info(|| {
                            labeled_drag_info(
                                ui.is_enabled(),
                                f64::from(state.draft.margin_r),
                                "Margin Right",
                            )
                        });
                        let mv = ui.add(
                            egui::DragValue::new(&mut state.draft.margin_v)
                                .prefix("V: ")
                                .range(0..=9999),
                        );
                        mv.widget_info(|| {
                            labeled_drag_info(
                                ui.is_enabled(),
                                f64::from(state.draft.margin_v),
                                "Margin Vertical",
                            )
                        });
                    });
                });
            });

            // 4. Outline, Shadow, BorderStyle (1/3/4) & Transform / Encoding (-1..255)
            ui.group(|ui| {
                ui.label(RichText::new("Outline, Shadow & Border Style").strong());
                ui.horizontal_wrapped(|ui| {
                    let outline_r = ui.add(
                        egui::DragValue::new(&mut state.draft.outline)
                            .prefix("Outline: ")
                            .speed(0.1)
                            .range(0.0..=500.0),
                    );
                    outline_r.widget_info(|| {
                        labeled_drag_info(ui.is_enabled(), state.draft.outline, "Outline width")
                    });
                    let shadow_r = ui.add(
                        egui::DragValue::new(&mut state.draft.shadow)
                            .prefix("Shadow: ")
                            .speed(0.1)
                            .range(0.0..=500.0),
                    );
                    shadow_r.widget_info(|| {
                        labeled_drag_info(ui.is_enabled(), state.draft.shadow, "Shadow depth")
                    });
                    ui.label("Border:");
                    ui.radio_value(
                        &mut state.draft.border_style,
                        BorderStyle::OutlineAndShadow,
                        "1: Outline + Shadow",
                    );
                    ui.radio_value(
                        &mut state.draft.border_style,
                        BorderStyle::OpaqueBox,
                        "3: Opaque Box",
                    );
                    ui.radio_value(
                        &mut state.draft.border_style,
                        BorderStyle::ShadowBox,
                        "4: Shadow Box",
                    );
                });
                ui.horizontal_wrapped(|ui| {
                    let sx = ui.add(
                        egui::DragValue::new(&mut state.draft.scale_x)
                            .prefix("Scale X%: ")
                            .range(0.0..=10_000.0),
                    );
                    sx.widget_info(|| {
                        labeled_drag_info(ui.is_enabled(), state.draft.scale_x, "Scale X percent")
                    });
                    let sy = ui.add(
                        egui::DragValue::new(&mut state.draft.scale_y)
                            .prefix("Scale Y%: ")
                            .range(0.0..=10_000.0),
                    );
                    sy.widget_info(|| {
                        labeled_drag_info(ui.is_enabled(), state.draft.scale_y, "Scale Y percent")
                    });
                    let rot = ui.add(
                        egui::DragValue::new(&mut state.draft.angle)
                            .prefix("Rotation: ")
                            .speed(0.5)
                            .range(-3600.0..=3600.0),
                    );
                    rot.widget_info(|| {
                        labeled_drag_info(ui.is_enabled(), state.draft.angle, "Rotation angle")
                    });
                    let sp = ui.add(
                        egui::DragValue::new(&mut state.draft.spacing)
                            .prefix("Spacing: ")
                            .speed(0.1)
                            .range(-1000.0..=1000.0),
                    );
                    sp.widget_info(|| {
                        labeled_drag_info(ui.is_enabled(), state.draft.spacing, "Letter spacing")
                    });
                });
                ui.horizontal(|ui| {
                    let enc_lbl = ui.label("Encoding:");
                    let enc_label = encoding_label(state.draft.encoding);
                    egui::ComboBox::from_id_salt("style_ed_encoding_combo")
                        .selected_text(enc_label.as_ref())
                        .width(220.0)
                        .show_ui(ui, |ui| {
                            for &(code, label) in ENCODING_PRESETS {
                                ui.selectable_value(&mut state.draft.encoding, code, label);
                            }
                        })
                        .response
                        .labelled_by(enc_lbl.id);
                    let code_r = ui.add(
                        egui::DragValue::new(&mut state.draft.encoding)
                            .prefix("Code: ")
                            .range(-1..=255),
                    );
                    code_r.widget_info(|| {
                        labeled_drag_info(
                            ui.is_enabled(),
                            f64::from(state.draft.encoding),
                            "Encoding code",
                        )
                    });
                });
            });

            // 5. Live RGBA Preview rendered through SubtitleRenderer trait
            ui.group(|ui| {
                ui.horizontal(|ui| {
                    let prev_lbl = ui.label(RichText::new("Live Preview").strong());
                    ui.text_edit_singleline(&mut state.draft.preview_text)
                        .labelled_by(prev_lbl.id);
                    let mut use_solid = matches!(state.preview_backdrop, PreviewBackdrop::Solid(_));
                    if ui.checkbox(&mut use_solid, "Solid bg").changed() {
                        state.preview_backdrop = if use_solid {
                            PreviewBackdrop::Solid(state.preview_solid_rgb)
                        } else {
                            PreviewBackdrop::Checkerboard
                        };
                    }
                    if use_solid
                        && exact_color_edit_button_srgb(
                            ui,
                            "preview_solid_bg",
                            &mut state.preview_solid_rgb,
                        )
                        .changed()
                    {
                        state.preview_backdrop = PreviewBackdrop::Solid(state.preview_solid_rgb);
                    }
                });

                let preview_w = 480u32;
                let preview_h = 92u32;
                let tex_id = state.preview_cache.ensure_texture(
                    ui.ctx(),
                    &state.draft,
                    state.preview_backdrop,
                    preview_w,
                    preview_h,
                    preview_target,
                );
                let display_w = ui.available_width().clamp(240.0, 560.0);
                let display_h = display_w * (preview_h as f32 / preview_w as f32);
                let (rect, _) =
                    ui.allocate_exact_size(Vec2::new(display_w, display_h), egui::Sense::hover());
                ui.painter().image(
                    tex_id,
                    rect,
                    egui::Rect::from_min_max(egui::Pos2::ZERO, egui::Pos2::new(1.0, 1.0)),
                    Color32::WHITE,
                );
                ui.painter()
                    .rect_stroke(rect, 2.0, Stroke::new(1.0, border), egui::StrokeKind::Inside);

                let border_num = state.draft.border_style as i32;
                ui.small(format!(
                    "{} {}pt | \\an{} | BorderStyle={} | Outline {:.1} | Shadow {:.1} | Encoding {}",
                    state.draft.fontname,
                    state.draft.fontsize,
                    state.draft.alignment,
                    border_num,
                    state.draft.outline,
                    state.draft.shadow,
                    state.draft.encoding
                ));
            });
        });

    let ok_lbl = catalog.get("btn-ok").unwrap_or("OK");
    let apply_lbl = catalog.get("btn-apply").unwrap_or("Apply");
    let cancel_lbl = catalog.get("btn-cancel").unwrap_or("Cancel");
    let [ok_c, apply_c, cancel_c] = ui_theme::dialog_footer_buttons(
        ui,
        [
            (ok_lbl, true, true),
            (apply_lbl, true, false),
            (cancel_lbl, true, false),
        ],
    );
    if ok_c {
        action = state.build_commit_action(script, true);
    } else if apply_c {
        action = state.build_commit_action(script, false);
    } else if cancel_c {
        action = StyleEditorAction::Cancel;
    }

    action
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Pos2, Rect, Shape};
    use ui_theme::color_picker::PICKER_SV_SIZE;

    #[test]
    fn exact_srgb_hsv_roundtrip_including_138_92_92() {
        // Explicit regression for Bug #3: (138, 92, 92) must never quantize to (136, 91, 91).
        let target = [138u8, 92, 92];
        let (h, s, v) = srgb_to_hsv(target);
        assert_eq!(hsv_to_srgb(h, s, v), target);

        // Exhaustive greyscale & primary ramps.
        for c in 0..=255u8 {
            for rgb in [[c, c, c], [c, 0, 0], [0, c, 0], [0, 0, c]] {
                let (h, s, v) = srgb_to_hsv(rgb);
                assert_eq!(hsv_to_srgb(h, s, v), rgb, "roundtrip failed for {rgb:?}");
            }
        }

        // Dense 3D RGB cube sweep (17^3 = 4913 + off-grid primes).
        for r in (0..=255u8).step_by(15) {
            for g in (0..=255u8).step_by(15) {
                for b in (0..=255u8).step_by(15) {
                    let rgb = [r, g, b];
                    let (h, s, v) = srgb_to_hsv(rgb);
                    assert_eq!(hsv_to_srgb(h, s, v), rgb, "roundtrip failed for {rgb:?}");
                }
            }
        }
        for rgb in [
            [138, 92, 92],
            [137, 91, 91],
            [139, 93, 93],
            [1, 2, 3],
            [254, 253, 252],
            [73, 149, 211],
            [200, 100, 50],
        ] {
            let (h, s, v) = srgb_to_hsv(rgb);
            assert_eq!(hsv_to_srgb(h, s, v), rgb, "roundtrip failed for {rgb:?}");
        }
    }

    #[test]
    fn color_picker_exact_across_dpi_scales_and_return_to_100() {
        let target = [138u8, 92, 92];
        let (target_h, target_s, target_v) = srgb_to_hsv(target);

        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 520.0));
        let mut rgb = target;

        let click_events = |pos: Pos2| {
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ]
        };

        let run_frame = |ctx: &egui::Context,
                         ppp: f32,
                         events: Vec<egui::Event>,
                         rgb: &mut [u8; 3]|
         -> (Rect, egui::FullOutput) {
            ctx.set_pixels_per_point(ppp);
            let mut btn_rect = Rect::NOTHING;
            let mut out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default().show(ui, |ui| {
                        let resp = exact_color_edit_button_srgb(ui, "Primary:", rgb);
                        btn_rect = resp.rect;
                    });
                },
            );
            out.textures_delta.clear();
            (btn_rect, out)
        };

        // Test at 100%, 125%, 150%, 200%, and back to 100%.
        for &ppp in &[1.0_f32, 1.25, 1.5, 2.0, 1.0] {
            // 1. Frame with closed popup: colour untouched.
            let (btn_rect, _) = run_frame(&ctx, ppp, vec![], &mut rgb);
            assert_eq!(rgb, target, "closed popup drifted at ppp={ppp}");

            // 2. Click swatch to open popup.
            let (_, _) = run_frame(&ctx, ppp, click_events(btn_rect.center()), &mut rgb);
            assert_eq!(rgb, target, "opening popup drifted at ppp={ppp}");

            // 3. Render open popup without dragging: must stay exact (138, 92, 92).
            let (_, open_out) = run_frame(&ctx, ppp, vec![], &mut rgb);
            assert_eq!(rgb, target, "open idle popup drifted at ppp={ppp}");

            // 4. Find the 200x200 SV square rect in painted shapes and click at the exact
            //    (target_s, target_v) coordinates after perturbing rgb to a different value.
            let sv_rect = open_out
                .shapes
                .iter()
                .find_map(|cs| match &cs.shape {
                    Shape::Rect(r)
                        if (r.rect.width() - PICKER_SV_SIZE).abs() < 0.5
                            && (r.rect.height() - PICKER_SV_SIZE).abs() < 0.5 =>
                    {
                        Some(r.rect)
                    }
                    _ => None,
                })
                .expect("SV square rect must be painted when popup is open");

            // Perturb to another colour with the same hue, then click target (s, v).
            rgb = hsv_to_srgb(target_h, 0.8, 0.8);
            let (_, _) = run_frame(&ctx, ppp, vec![], &mut rgb);

            #[allow(clippy::cast_possible_truncation)]
            let click_pos = Pos2::new(
                sv_rect.left() + (target_s as f32) * sv_rect.width(),
                sv_rect.bottom() - (target_v as f32) * sv_rect.height(),
            );
            let (_, _) = run_frame(&ctx, ppp, click_events(click_pos), &mut rgb);
            assert_eq!(
                rgb, target,
                "SV pointer pick must return exact (138, 92, 92) at ppp={ppp}"
            );

            // Close popup by clicking outside.
            let (_, _) = run_frame(&ctx, ppp, click_events(Pos2::new(600.0, 500.0)), &mut rgb);
            assert_eq!(rgb, target, "closing popup drifted at ppp={ppp}");
        }
    }
}
