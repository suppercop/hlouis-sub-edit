//! Full Aegisub 3.5.1 Style Editor UI (`egui 0.37`) backed by [`style_editor::StyleDraft`]
//! and live RGBA preview via [`crate::preview::StylePreviewTarget`].

use crate::preview::{PreviewBackdrop, StylePreviewCache, StylePreviewTarget};
use ass_core::{AssStyle, EditCommand, ScriptFile};
use egui::{Color32, RichText, ScrollArea, Stroke, Ui, Vec2};
use i18n_catalog::Catalog;
use std::borrow::Cow;
use style_editor::{AssColor, BorderStyle, StyleDraft, apply_style_edit};
use theme::Palette;
use ui_theme::rgba;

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
        ui.label(label);
        let mut rgb = [col.r, col.g, col.b];
        if ui.color_edit_button_srgb(&mut rgb).changed() {
            col.r = rgb[0];
            col.g = rgb[1];
            col.b = rgb[2];
        }
        ui.add(
            egui::DragValue::new(&mut col.alpha)
                .prefix("Alpha: ")
                .range(0..=255),
        );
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
        .auto_shrink([false, false])
        .max_height(460.0)
        .show(ui, |ui| {
            // 1. Style name & rename propagation
            ui.horizontal(|ui| {
                ui.label("Style name:");
                ui.text_edit_singleline(&mut state.draft.name);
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
                    ui.label("Family:");
                    ui.add(
                        egui::TextEdit::singleline(&mut state.draft.fontname).desired_width(170.0),
                    );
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
                            });
                    }
                    ui.label("Size:");
                    ui.add(
                        egui::DragValue::new(&mut state.draft.fontsize)
                            .speed(0.5)
                            .range(1.0..=1000.0),
                    );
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
                        ui.add(
                            egui::DragValue::new(&mut state.draft.margin_l)
                                .prefix("L: ")
                                .range(0..=9999),
                        );
                        ui.add(
                            egui::DragValue::new(&mut state.draft.margin_r)
                                .prefix("R: ")
                                .range(0..=9999),
                        );
                        ui.add(
                            egui::DragValue::new(&mut state.draft.margin_v)
                                .prefix("V: ")
                                .range(0..=9999),
                        );
                    });
                });
            });

            // 4. Outline, Shadow, BorderStyle (1/3/4) & Transform / Encoding (-1..255)
            ui.group(|ui| {
                ui.label(RichText::new("Outline, Shadow & Border Style").strong());
                ui.horizontal_wrapped(|ui| {
                    ui.add(
                        egui::DragValue::new(&mut state.draft.outline)
                            .prefix("Outline: ")
                            .speed(0.1)
                            .range(0.0..=500.0),
                    );
                    ui.add(
                        egui::DragValue::new(&mut state.draft.shadow)
                            .prefix("Shadow: ")
                            .speed(0.1)
                            .range(0.0..=500.0),
                    );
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
                    ui.add(
                        egui::DragValue::new(&mut state.draft.scale_x)
                            .prefix("Scale X%: ")
                            .range(0.0..=10_000.0),
                    );
                    ui.add(
                        egui::DragValue::new(&mut state.draft.scale_y)
                            .prefix("Scale Y%: ")
                            .range(0.0..=10_000.0),
                    );
                    ui.add(
                        egui::DragValue::new(&mut state.draft.angle)
                            .prefix("Rotation: ")
                            .speed(0.5)
                            .range(-3600.0..=3600.0),
                    );
                    ui.add(
                        egui::DragValue::new(&mut state.draft.spacing)
                            .prefix("Spacing: ")
                            .speed(0.1)
                            .range(-1000.0..=1000.0),
                    );
                });
                ui.horizontal(|ui| {
                    ui.label("Encoding:");
                    let enc_label = encoding_label(state.draft.encoding);
                    egui::ComboBox::from_id_salt("style_ed_encoding_combo")
                        .selected_text(enc_label.as_ref())
                        .width(220.0)
                        .show_ui(ui, |ui| {
                            for &(code, label) in ENCODING_PRESETS {
                                ui.selectable_value(&mut state.draft.encoding, code, label);
                            }
                        });
                    ui.add(
                        egui::DragValue::new(&mut state.draft.encoding)
                            .prefix("Code: ")
                            .range(-1..=255),
                    );
                });
            });

            // 5. Live RGBA Preview rendered through SubtitleRenderer trait
            ui.group(|ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Live Preview").strong());
                    ui.text_edit_singleline(&mut state.draft.preview_text);
                    let mut use_solid = matches!(state.preview_backdrop, PreviewBackdrop::Solid(_));
                    if ui.checkbox(&mut use_solid, "Solid bg").changed() {
                        state.preview_backdrop = if use_solid {
                            PreviewBackdrop::Solid(state.preview_solid_rgb)
                        } else {
                            PreviewBackdrop::Checkerboard
                        };
                    }
                    if use_solid && ui.color_edit_button_srgb(&mut state.preview_solid_rgb).changed()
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

    ui.separator();
    ui.horizontal(|ui| {
        if ui.button(catalog.get("btn-ok").unwrap_or("OK")).clicked() {
            action = state.build_commit_action(script, true);
        }
        if ui
            .button(catalog.get("btn-apply").unwrap_or("Apply"))
            .clicked()
        {
            action = state.build_commit_action(script, false);
        }
        if ui
            .button(catalog.get("btn-cancel").unwrap_or("Cancel"))
            .clicked()
        {
            action = StyleEditorAction::Cancel;
        }
    });

    action
}
