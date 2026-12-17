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
    exact_color_edit_button_srgb_localized, exact_color_edit_button_srgb_sized_localized,
    hsv_to_srgb, hue_pointer_to_h, srgb_to_hsv, sv_pointer_to_srgb,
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
    /// Open the Styles Manager / Style Editor help overlay without closing the editor.
    OpenHelp,
}

const DEFAULT_PREVIEW_BG_RGB: [u8; 3] = [110, 133, 156];

/// Persistent UI state for the full Style Editor dialog.
#[derive(Debug)]
pub struct StyleEditorState {
    pub target: StyleEditTarget,
    pub draft: StyleDraft,
    /// Live filter text inside the installed-only Font family `ComboBox` popup.
    pub font_search: String,
    /// When renaming a script style, propagate the rename to event `Style` fields and `\r` tags.
    pub propagate_rename: bool,
    /// Whether the editor was opened from the Styles Manager (so closing returns there).
    pub return_to_manager: bool,
    /// Preview backdrop mode (tinted checkerboard by default, or checkerboard/solid).
    pub preview_backdrop: PreviewBackdrop,
    /// Cached backdrop RGB for the steel-blue preview checkerboard / color button.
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
            font_search: String::new(),
            propagate_rename: true,
            return_to_manager,
            preview_backdrop: PreviewBackdrop::TintedCheckerboard(DEFAULT_PREVIEW_BG_RGB),
            preview_solid_rgb: DEFAULT_PREVIEW_BG_RGB,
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
            font_search: String::new(),
            propagate_rename: false,
            return_to_manager: true,
            preview_backdrop: PreviewBackdrop::TintedCheckerboard(DEFAULT_PREVIEW_BG_RGB),
            preview_solid_rgb: DEFAULT_PREVIEW_BG_RGB,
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
        self.font_search.clear();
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

fn script_attached_font_names(script: &ScriptFile) -> Vec<String> {
    let mut out = Vec::new();
    for sec in &script.sections {
        if let ass_core::Section::Fonts(raw) = sec {
            for line in &raw.lines {
                if let Some((k, rest)) = line.trim().split_once(':')
                    && k.trim().eq_ignore_ascii_case("fontname")
                {
                    let file = rest.trim();
                    if !file.is_empty() {
                        let base = file.rsplit_once('.').map_or(file, |(b, _)| b);
                        if !base.is_empty()
                            && !out.iter().any(|x: &String| x.eq_ignore_ascii_case(base))
                        {
                            out.push(base.to_owned());
                        }
                    }
                }
            }
        }
    }
    out
}

fn font_matches_installed_or_attached(
    fontname: &str,
    available_fonts: &[String],
    attached_fonts: &[String],
) -> bool {
    let trimmed = fontname.trim();
    if trimmed.is_empty() || available_fonts.is_empty() {
        return true;
    }
    if available_fonts
        .iter()
        .any(|f| f.eq_ignore_ascii_case(trimmed))
    {
        return true;
    }
    let norm = trimmed
        .chars()
        .filter(|c| !c.is_ascii_whitespace() && *c != '_' && *c != '-')
        .flat_map(char::to_lowercase)
        .collect::<String>();
    attached_fonts.iter().any(|a| {
        let a_norm = a
            .chars()
            .filter(|c| !c.is_ascii_whitespace() && *c != '_' && *c != '-')
            .flat_map(char::to_lowercase)
            .collect::<String>();
        a.eq_ignore_ascii_case(trimmed) || (!norm.is_empty() && a_norm.starts_with(&norm))
    })
}

fn contains_ignore_case(haystack: &str, needle: &str) -> bool {
    let q = needle.trim();
    if q.is_empty() {
        return true;
    }
    if q.is_ascii() {
        haystack
            .as_bytes()
            .windows(q.len())
            .any(|w| w.eq_ignore_ascii_case(q.as_bytes()))
    } else {
        haystack.to_lowercase().contains(&q.to_lowercase())
    }
}

fn show_color_column(
    ui: &mut Ui,
    title: &str,
    alpha_a11y_suffix: &str,
    col: &mut AssColor,
    swatch_w: f32,
    catalog: &Catalog,
) {
    ui.vertical_centered(|ui| {
        ui.spacing_mut().item_spacing.y = 2.0;
        // W22: a header never breaks mid-word ("Secondar/y"); the column budget fits it.
        ui.add(egui::Label::new(title).wrap_mode(egui::TextWrapMode::Extend));
        let mut rgb = [col.r, col.g, col.b];
        if exact_color_edit_button_srgb_sized_localized(
            ui,
            title,
            &mut rgb,
            Vec2::new(swatch_w, 20.0),
            catalog,
        )
        .changed()
        {
            col.r = rgb[0];
            col.g = rgb[1];
            col.b = rgb[2];
        }
        let alpha_resp = ui.add_sized(
            Vec2::new(swatch_w, 19.0),
            egui::DragValue::new(&mut col.alpha).range(0..=255),
        );
        alpha_resp.widget_info(|| {
            let mut info = WidgetInfo::drag_value(ui.is_enabled(), f64::from(col.alpha));
            info.label = Some(format!("{title} {alpha_a11y_suffix}"));
            info
        });
    });
}

fn localized_encoding_label(code: i32, catalog: &Catalog) -> Cow<'static, str> {
    if code == -1 {
        return Cow::Borrowed(
            catalog
                .get("dlg-style-ed-enc-auto")
                .unwrap_or("-1 - Auto / Default (libass)"),
        );
    }
    for &(c, label) in ENCODING_PRESETS {
        if c == code {
            return Cow::Borrowed(label);
        }
    }
    Cow::Owned(format!("{code} - Custom"))
}

fn localized_border_label(border_style: BorderStyle, catalog: &Catalog) -> &str {
    match border_style {
        BorderStyle::OutlineAndShadow => catalog
            .get("dlg-style-ed-border-opt-outline")
            .unwrap_or("Outline"),
        BorderStyle::OpaqueBox => catalog
            .get("dlg-style-ed-border-opt-opaque")
            .unwrap_or("Opaque box"),
        BorderStyle::ShadowBox => catalog
            .get("dlg-style-ed-border-opt-shadow")
            .unwrap_or("Shadow box"),
    }
}

#[derive(Clone, Copy)]
struct EditorColumnCtx<'a> {
    script: &'a ScriptFile,
    catalog: &'a Catalog,
    palette: &'a Palette,
    warning_color: Color32,
    error_color: Color32,
    border: Color32,
}

#[derive(Clone, Copy)]
struct StylePreviewParams<'a> {
    col_w: f32,
    script_play_res_y: u32,
    preview_target: Option<&'a dyn StylePreviewTarget>,
}

fn show_left_column(
    ui: &mut Ui,
    state: &mut StyleEditorState,
    ctx: EditorColumnCtx<'_>,
    available_fonts: &[String],
    name_valid: bool,
) {
    ui.spacing_mut().item_spacing.y = 3.0;
    show_name_group(
        ui,
        state,
        ctx.palette,
        name_valid,
        ctx.error_color,
        ctx.catalog,
    );
    show_font_group(
        ui,
        state,
        ctx.script,
        ctx.palette,
        available_fonts,
        ctx.warning_color,
        ctx.catalog,
    );
    show_colors_group(ui, state, ctx.palette, ctx.catalog);
    show_margins_and_alignment_row(ui, state, ctx.palette, ctx.catalog);
}

fn show_name_group(
    ui: &mut Ui,
    state: &mut StyleEditorState,
    palette: &Palette,
    name_valid: bool,
    error_color: Color32,
    catalog: &Catalog,
) {
    crate::hud::cyber_card_compact(ui, palette, "", |ui, _| {
        let name_lbl = ui.label(
            RichText::new(catalog.get("dlg-style-ed-name").unwrap_or("Style name:")).strong(),
        );
        ui.add(egui::TextEdit::singleline(&mut state.draft.name).desired_width(f32::INFINITY))
            .labelled_by(name_lbl.id);

        if let StyleEditTarget::Storage {
            ref catalog_name, ..
        } = state.target
        {
            let mut badge = String::new();
            if !catalog.format_into(
                "dlg-style-ed-storage-badge",
                &[("name", catalog_name)],
                &mut badge,
            ) {
                badge = format!("[Storage: {catalog_name}]");
            }
            ui.weak(badge);
        }

        if let StyleEditTarget::Script { ref original_name } = state.target
            && state.draft.name.trim() != original_name.as_str()
        {
            let mut rename_lbl = String::new();
            if !catalog.format_into(
                "dlg-style-ed-propagate-rename",
                &[("name", original_name)],
                &mut rename_lbl,
            ) {
                rename_lbl =
                    format!("Update all lines using '{original_name}' (including \\r tags)");
            }
            ui.checkbox(&mut state.propagate_rename, rename_lbl);
        }

        if !name_valid {
            ui.colored_label(
                error_color,
                catalog
                    .get("dlg-style-ed-invalid-name")
                    .unwrap_or("Style name cannot be empty or contain commas."),
            );
        } else if let Some(ref err) = state.error_message {
            ui.colored_label(error_color, err);
        }
    });
}

fn show_font_picker_combo(
    ui: &mut Ui,
    state: &mut StyleEditorState,
    picker_w: f32,
    hint: &str,
    attached_fonts: &[String],
    available_fonts: &[String],
) {
    egui::ComboBox::from_id_salt("style_ed_font_combo")
        .selected_text("")
        .width(picker_w)
        .show_ui(ui, |ui| {
            if available_fonts.is_empty() && attached_fonts.is_empty() {
                let _ = ui.selectable_label(true, &state.draft.fontname);
                return;
            }
            ui.add(
                egui::TextEdit::singleline(&mut state.font_search)
                    .hint_text(hint)
                    .desired_width(210.0),
            );
            ScrollArea::vertical()
                .id_salt("style_ed_font_list_scroll")
                .max_height(240.0)
                .show(ui, |ui| {
                    for att in attached_fonts {
                        if contains_ignore_case(att, &state.font_search) {
                            ui.selectable_value(&mut state.draft.fontname, att.clone(), att);
                        }
                    }
                    for fam in available_fonts {
                        if contains_ignore_case(fam, &state.font_search) {
                            ui.selectable_value(&mut state.draft.fontname, fam.clone(), fam);
                        }
                    }
                });
        });
}

fn show_font_group(
    ui: &mut Ui,
    state: &mut StyleEditorState,
    script: &ScriptFile,
    palette: &Palette,
    available_fonts: &[String],
    warning_color: Color32,
    catalog: &Catalog,
) {
    let attached_fonts = script_attached_font_names(script);
    let known_font =
        font_matches_installed_or_attached(&state.draft.fontname, available_fonts, &attached_fonts);
    crate::hud::cyber_card_compact(
        ui,
        palette,
        catalog.get("dlg-style-ed-font-group").unwrap_or("Font"),
        |ui, font_hdr_id| {
            ui.horizontal(|ui| {
                let size_w = 56.0;
                let picker_w = 24.0;
                let gap = ui.spacing().item_spacing.x;
                let edit_w =
                    (ui.available_width() - size_w - picker_w - gap * 2.0).clamp(110.0, 220.0);
                let hint = catalog
                    .get("dlg-style-ed-font-filter-hint")
                    .unwrap_or("Filter fonts...");
                let edit_resp = ui.add_sized(
                    Vec2::new(edit_w, 22.0),
                    egui::TextEdit::singleline(&mut state.draft.fontname),
                );
                if let Some(id) = font_hdr_id {
                    edit_resp.labelled_by(id);
                }
                show_font_picker_combo(ui, state, picker_w, hint, &attached_fonts, available_fonts);
                let sz_resp = ui.add_sized(
                    Vec2::new(size_w, 22.0),
                    egui::DragValue::new(&mut state.draft.fontsize)
                        .speed(0.5)
                        .range(1.0..=1000.0),
                );
                let sz_a11y = catalog.get("dlg-style-ed-size").unwrap_or("Size:");
                sz_resp.widget_info(|| {
                    labeled_drag_info(ui.is_enabled(), state.draft.fontsize, sz_a11y)
                });
            });
            if !known_font {
                ui.colored_label(
                    warning_color,
                    catalog
                        .get("dlg-style-ed-font-not-installed")
                        .unwrap_or("Font not installed on this system (name preserved)."),
                );
            }
            ui.horizontal_wrapped(|ui| {
                ui.checkbox(
                    &mut state.draft.bold,
                    catalog.get("dlg-style-ed-bold").unwrap_or("Bold"),
                );
                ui.checkbox(
                    &mut state.draft.italic,
                    catalog.get("dlg-style-ed-italic").unwrap_or("Italic"),
                );
                ui.checkbox(
                    &mut state.draft.underline,
                    catalog.get("dlg-style-ed-underline").unwrap_or("Underline"),
                );
                ui.checkbox(
                    &mut state.draft.strike_out,
                    catalog.get("dlg-style-ed-strikeout").unwrap_or("Strikeout"),
                );
            });
        },
    );
}

fn show_colors_group(
    ui: &mut Ui,
    state: &mut StyleEditorState,
    palette: &Palette,
    catalog: &Catalog,
) {
    crate::hud::cyber_card_compact(
        ui,
        palette,
        catalog
            .get("dlg-style-ed-colors-section")
            .unwrap_or("Colors"),
        |ui, _| {
            let alpha_a11y = catalog.get("dlg-style-ed-alpha-a11y").unwrap_or("Alpha");
            let primary_lbl = catalog.get("dlg-style-ed-hdr-primary").unwrap_or("Primary");
            let secondary_lbl = catalog
                .get("dlg-style-ed-hdr-secondary")
                .unwrap_or("Secondary");
            let outline_col_lbl = catalog.get("dlg-style-ed-hdr-outline").unwrap_or("Outline");
            let shadow_col_lbl = catalog.get("dlg-style-ed-hdr-shadow").unwrap_or("Shadow");
            ui.columns(4, |cols| {
                let swatch_w = (cols[0].available_width() - 4.0).clamp(48.0, 66.0);
                show_color_column(
                    &mut cols[0],
                    primary_lbl,
                    alpha_a11y,
                    &mut state.draft.primary_color,
                    swatch_w,
                    catalog,
                );
                show_color_column(
                    &mut cols[1],
                    secondary_lbl,
                    alpha_a11y,
                    &mut state.draft.secondary_color,
                    swatch_w,
                    catalog,
                );
                show_color_column(
                    &mut cols[2],
                    outline_col_lbl,
                    alpha_a11y,
                    &mut state.draft.outline_color,
                    swatch_w,
                    catalog,
                );
                show_color_column(
                    &mut cols[3],
                    shadow_col_lbl,
                    alpha_a11y,
                    &mut state.draft.back_color,
                    swatch_w,
                    catalog,
                );
            });
        },
    );
}

fn show_margin_column(ui: &mut Ui, header: &str, a11y_label: &str, value: &mut i32, box_w: f32) {
    ui.vertical_centered(|ui| {
        ui.label(header);
        let resp = ui.add_sized(
            Vec2::new(box_w, 22.0),
            egui::DragValue::new(value).range(0..=9999),
        );
        resp.widget_info(|| labeled_drag_info(ui.is_enabled(), f64::from(*value), a11y_label));
    });
}

fn show_margins_group(
    ui: &mut Ui,
    state: &mut StyleEditorState,
    palette: &Palette,
    catalog: &Catalog,
) {
    crate::hud::cyber_card_compact(
        ui,
        palette,
        catalog
            .get("dlg-style-ed-margins-group")
            .unwrap_or("Margins"),
        |ui, _| {
            let left_hdr = catalog
                .get("dlg-style-ed-margin-left-hdr")
                .unwrap_or("Left");
            let right_hdr = catalog
                .get("dlg-style-ed-margin-right-hdr")
                .unwrap_or("Right");
            let vert_hdr = catalog
                .get("dlg-style-ed-margin-vert-hdr")
                .unwrap_or("Vert");
            let left_a11y = catalog
                .get("dlg-style-ed-margin-l-a11y")
                .unwrap_or("Margin Left");
            let right_a11y = catalog
                .get("dlg-style-ed-margin-r-a11y")
                .unwrap_or("Margin Right");
            let vert_a11y = catalog
                .get("dlg-style-ed-margin-v-a11y")
                .unwrap_or("Margin Vertical");
            ui.columns(3, |mcols| {
                let box_w = (mcols[0].available_width() - 4.0).clamp(38.0, 56.0);
                show_margin_column(
                    &mut mcols[0],
                    left_hdr,
                    left_a11y,
                    &mut state.draft.margin_l,
                    box_w,
                );
                show_margin_column(
                    &mut mcols[1],
                    right_hdr,
                    right_a11y,
                    &mut state.draft.margin_r,
                    box_w,
                );
                show_margin_column(
                    &mut mcols[2],
                    vert_hdr,
                    vert_a11y,
                    &mut state.draft.margin_v,
                    box_w,
                );
            });
        },
    );
}

fn show_alignment_group(
    ui: &mut Ui,
    state: &mut StyleEditorState,
    palette: &Palette,
    catalog: &Catalog,
) {
    crate::hud::cyber_card_compact(
        ui,
        palette,
        catalog
            .get("dlg-style-ed-align-group")
            .unwrap_or("Alignment"),
        |ui, _| {
            ui.spacing_mut().item_spacing.y = 2.0;
            ui.spacing_mut().interact_size.y = 18.0;
            for row in ALIGNMENT_GRID {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    for (an, label) in row {
                        ui.radio_value(&mut state.draft.alignment, an, label);
                    }
                });
            }
        },
    );
}

fn show_margins_and_alignment_row(
    ui: &mut Ui,
    state: &mut StyleEditorState,
    palette: &Palette,
    catalog: &Catalog,
) {
    let sub_gap = 6.0;
    let total_sub_w = ui.available_width();
    let margins_w = ((total_sub_w - sub_gap) * 0.58).max(150.0);
    let align_w = (total_sub_w - sub_gap - margins_w).max(110.0);
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = sub_gap;
        ui.allocate_ui_with_layout(
            Vec2::new(margins_w, 0.0),
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                ui.set_max_width(margins_w);
                show_margins_group(ui, state, palette, catalog);
            },
        );
        ui.allocate_ui_with_layout(
            Vec2::new(align_w, 0.0),
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                ui.set_max_width(align_w);
                show_alignment_group(ui, state, palette, catalog);
            },
        );
    });
}

fn show_right_column(
    ui: &mut Ui,
    state: &mut StyleEditorState,
    ctx: EditorColumnCtx<'_>,
    preview: StylePreviewParams<'_>,
) {
    ui.spacing_mut().item_spacing.y = 4.0;
    show_outline_group(ui, state, ctx.palette, ctx.catalog);
    show_misc_group(ui, state, ctx.palette, ctx.catalog);
    show_preview_group(ui, state, ctx, preview);
}

fn show_outline_group(
    ui: &mut Ui,
    state: &mut StyleEditorState,
    palette: &Palette,
    catalog: &Catalog,
) {
    crate::hud::cyber_card_compact(
        ui,
        palette,
        catalog
            .get("dlg-style-ed-outline-section")
            .unwrap_or("Outline"),
        |ui, _| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                let ol_lbl = ui.label(
                    catalog
                        .get("dlg-style-ed-outline-lbl")
                        .unwrap_or("Outline:"),
                );
                let outline_r = ui.add_sized(
                    Vec2::new(54.0, 22.0),
                    egui::DragValue::new(&mut state.draft.outline)
                        .speed(0.1)
                        .range(0.0..=500.0)
                        .fixed_decimals(2),
                );
                outline_r.widget_info(|| {
                    labeled_drag_info(
                        ui.is_enabled(),
                        state.draft.outline,
                        catalog
                            .get("dlg-style-ed-outline-a11y")
                            .unwrap_or("Outline width"),
                    )
                });
                outline_r.labelled_by(ol_lbl.id);

                let shadow_lbl =
                    ui.label(catalog.get("dlg-style-ed-shadow-lbl").unwrap_or("Shadow:"));
                let shadow_r = ui.add_sized(
                    Vec2::new(54.0, 22.0),
                    egui::DragValue::new(&mut state.draft.shadow)
                        .speed(0.1)
                        .range(0.0..=500.0)
                        .fixed_decimals(2),
                );
                shadow_r.widget_info(|| {
                    labeled_drag_info(
                        ui.is_enabled(),
                        state.draft.shadow,
                        catalog
                            .get("dlg-style-ed-shadow-a11y")
                            .unwrap_or("Shadow depth"),
                    )
                });
                shadow_r.labelled_by(shadow_lbl.id);
            });
            ui.horizontal(|ui| {
                let border_lbl = ui.label(
                    catalog
                        .get("dlg-style-ed-border-style-lbl")
                        .unwrap_or("Border style:"),
                );
                let combo_w = ui.available_width().clamp(96.0, 140.0);
                let selected = localized_border_label(state.draft.border_style, catalog);
                egui::ComboBox::from_id_salt("style_ed_border_combo")
                    .selected_text(selected)
                    .width(combo_w)
                    .show_ui(ui, |ui| {
                        for bs in [
                            BorderStyle::OutlineAndShadow,
                            BorderStyle::OpaqueBox,
                            BorderStyle::ShadowBox,
                        ] {
                            let lbl = localized_border_label(bs, catalog);
                            ui.selectable_value(&mut state.draft.border_style, bs, lbl);
                        }
                    })
                    .response
                    .labelled_by(border_lbl.id);
            });
        },
    );
}

fn show_misc_drag_cell(
    ui: &mut Ui,
    label_text: &str,
    a11y_label: &str,
    current_value: f64,
    drag: egui::DragValue<'_>,
) {
    let lbl = ui.label(label_text);
    let resp = ui.add_sized(Vec2::new(76.0, 22.0), drag);
    resp.widget_info(|| labeled_drag_info(ui.is_enabled(), current_value, a11y_label));
    resp.labelled_by(lbl.id);
}

fn show_misc_group(
    ui: &mut Ui,
    state: &mut StyleEditorState,
    palette: &Palette,
    catalog: &Catalog,
) {
    crate::hud::cyber_card_compact(
        ui,
        palette,
        catalog
            .get("dlg-style-ed-misc-group")
            .unwrap_or("Miscellaneous"),
        |ui, _| {
            egui::Grid::new("style_ed_misc_grid")
                .num_columns(4)
                .spacing(Vec2::new(8.0, 5.0))
                .show(ui, |ui| {
                    show_misc_drag_cell(
                        ui,
                        catalog.get("dlg-style-ed-scale-x").unwrap_or("Scale X%:"),
                        catalog
                            .get("dlg-style-ed-scale-x-a11y")
                            .unwrap_or("Scale X percent"),
                        state.draft.scale_x,
                        egui::DragValue::new(&mut state.draft.scale_x)
                            .speed(0.5)
                            .range(0.0..=10_000.0)
                            .fixed_decimals(2),
                    );
                    show_misc_drag_cell(
                        ui,
                        catalog.get("dlg-style-ed-scale-y").unwrap_or("Scale Y%:"),
                        catalog
                            .get("dlg-style-ed-scale-y-a11y")
                            .unwrap_or("Scale Y percent"),
                        state.draft.scale_y,
                        egui::DragValue::new(&mut state.draft.scale_y)
                            .speed(0.5)
                            .range(0.0..=10_000.0)
                            .fixed_decimals(2),
                    );
                    ui.end_row();

                    show_misc_drag_cell(
                        ui,
                        catalog.get("dlg-style-ed-rotation").unwrap_or("Rotation:"),
                        catalog
                            .get("dlg-style-ed-rotation-a11y")
                            .unwrap_or("Rotation angle"),
                        state.draft.angle,
                        egui::DragValue::new(&mut state.draft.angle)
                            .speed(0.5)
                            .range(-3600.0..=3600.0)
                            .fixed_decimals(2),
                    );
                    show_misc_drag_cell(
                        ui,
                        catalog.get("dlg-style-ed-spacing").unwrap_or("Spacing:"),
                        catalog
                            .get("dlg-style-ed-spacing-a11y")
                            .unwrap_or("Letter spacing"),
                        state.draft.spacing,
                        egui::DragValue::new(&mut state.draft.spacing)
                            .speed(0.1)
                            .range(-1000.0..=1000.0)
                            .fixed_decimals(3),
                    );
                    ui.end_row();
                });

            ui.horizontal(|ui| {
                let enc_lbl = ui.label(catalog.get("dlg-style-ed-encoding").unwrap_or("Encoding:"));
                let enc_label = localized_encoding_label(state.draft.encoding, catalog);
                let combo_w = ui.available_width().max(160.0);
                egui::ComboBox::from_id_salt("style_ed_encoding_combo")
                    .selected_text(enc_label.as_ref())
                    .width(combo_w)
                    .show_ui(ui, |ui| {
                        for &(code, label) in ENCODING_PRESETS {
                            let disp = if code == -1 {
                                catalog.get("dlg-style-ed-enc-auto").unwrap_or(label)
                            } else {
                                label
                            };
                            ui.selectable_value(&mut state.draft.encoding, code, disp);
                        }
                    })
                    .response
                    .labelled_by(enc_lbl.id);
            });
        },
    );
}

fn show_preview_group(
    ui: &mut Ui,
    state: &mut StyleEditorState,
    ctx: EditorColumnCtx<'_>,
    preview: StylePreviewParams<'_>,
) {
    let EditorColumnCtx {
        script,
        catalog,
        palette,
        border,
        ..
    } = ctx;
    let StylePreviewParams {
        col_w,
        script_play_res_y,
        preview_target,
    } = preview;
    crate::hud::cyber_card_compact(
        ui,
        palette,
        catalog
            .get("dlg-style-ed-preview-group")
            .unwrap_or("Preview"),
        |ui, prev_hdr_id| {
            // Derive preview width from deterministic column allocation minus 2x8 px compact
            // card margin so initial sizing passes don't trigger redundant duplicate preview renders.
            let display_w = (col_w - 16.0).max(220.0);
            let display_h = 92.0_f32;
            let ppp = ui.ctx().pixels_per_point().clamp(1.0, 4.0);
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let preview_w = (((display_w * ppp * 0.5).round() as u32) * 2).clamp(64, 1536);
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let preview_h = (((display_h * ppp * 0.5).round() as u32) * 2).clamp(32, 512);
            let tex_id = state.preview_cache.ensure_texture_with_script(
                ui.ctx(),
                &state.draft,
                state.preview_backdrop,
                preview_w,
                preview_h,
                script_play_res_y,
                Some(script),
                preview_target,
            );
            let (raw_rect, _) =
                ui.allocate_exact_size(Vec2::new(display_w, display_h), egui::Sense::hover());
            let rect = ui_theme::snap_rect_px(raw_rect, ppp);
            ui.painter().image(
                tex_id,
                rect,
                egui::Rect::from_min_max(egui::Pos2::ZERO, egui::Pos2::new(1.0, 1.0)),
                Color32::WHITE,
            );
            ui.painter().rect_stroke(
                rect,
                3.0,
                Stroke::new(1.0, border),
                egui::StrokeKind::Inside,
            );
            ui_theme::paint_cyber_elevation_edges(ui.painter(), rect, palette, 0, 3.0);

            ui.horizontal(|ui| {
                let swatch_w = 36.0;
                let text_w = (ui.available_width() - swatch_w - 6.0).max(120.0);
                let te_resp = ui.add(
                    egui::TextEdit::singleline(&mut state.draft.preview_text).desired_width(text_w),
                );
                if let Some(id) = prev_hdr_id {
                    te_resp.labelled_by(id);
                }
                let bg_a11y = catalog
                    .get("dlg-style-ed-preview-bg-a11y")
                    .unwrap_or("Preview backdrop color");
                if exact_color_edit_button_srgb_sized_localized(
                    ui,
                    bg_a11y,
                    &mut state.preview_solid_rgb,
                    Vec2::new(swatch_w, 22.0),
                    catalog,
                )
                .changed()
                {
                    state.preview_backdrop =
                        PreviewBackdrop::TintedCheckerboard(state.preview_solid_rgb);
                }
            });
        },
    );
}

/// W22 D5: the cards draw their margin and stroke outside the column width they are given
/// (measured: left +18, right +6 points). The Style Editor budgets for it, so the two columns
/// and the footer fit the dialog instead of running past its right edge (Help button cut).
const CARD_OVERRUN: f32 = 24.0;
/// Modal frame around the editor body (margins and stroke). The width budget comes from the
/// widest the dialog may be (client area less this frame), not from `available_width`: in an
/// auto-sized window that width is last frame's content, and feeding it back made the editor
/// creep wider frame after frame, so its buttons moved under the pointer.
const MODAL_CHROME_W: f32 = 22.0;

/// Renders the full Aegisub-style 2-column non-scrolling Style Editor dialog contents into `ui`.
pub fn show_style_editor(
    ui: &mut Ui,
    state: &mut StyleEditorState,
    script: &ScriptFile,
    available_fonts: &[String],
    preview_target: Option<&dyn StylePreviewTarget>,
    palette: &Palette,
    catalog: &Catalog,
) -> StyleEditorAction {
    let popup_was_open = egui::Popup::is_any_open(ui.ctx());
    let mut action = StyleEditorAction::None;
    let border = rgba(palette.border);
    let warning_color = rgba(palette.warning);
    let error_color = rgba(palette.error);
    let trimmed_name = state.draft.name.trim();
    let name_valid = !trimmed_name.is_empty() && !trimmed_name.contains(',');

    // W22 D5: budget the cards' overrun; the width comes from the widest the dialog may be.
    let max_inner_w =
        ui_theme::modal::clamped_modal_max_size(ui_theme::modal::client_rect(ui.ctx())).x
            - MODAL_CHROME_W;
    let avail_w = (max_inner_w - CARD_OVERRUN).clamp(536.0, 720.0);
    let col_gap = 10.0;
    // W22: 45 % keeps the four colour columns wide enough for their headers at 725 lp.
    let left_w = ((avail_w - col_gap) * 0.45).clamp(250.0, 320.0);
    let right_w = (avail_w - col_gap - left_w).clamp(276.0, 400.0);
    let script_play_res_y = script
        .script_info()
        .and_then(|s| s.get("PlayResY"))
        .and_then(|v| v.trim().parse::<u32>().ok())
        .filter(|&y| y > 0)
        .unwrap_or(1080);

    let col_ctx = EditorColumnCtx {
        script,
        catalog,
        palette,
        warning_color,
        error_color,
        border,
    };
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = col_gap;
        ui.allocate_ui_with_layout(
            Vec2::new(left_w, 0.0),
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                ui.set_max_width(left_w);
                show_left_column(ui, state, col_ctx, available_fonts, name_valid);
            },
        );
        ui.allocate_ui_with_layout(
            Vec2::new(right_w, 0.0),
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                ui.set_max_width(right_w);
                show_right_column(
                    ui,
                    state,
                    col_ctx,
                    StylePreviewParams {
                        col_w: right_w,
                        script_play_res_y,
                        preview_target,
                    },
                );
            },
        );
    });

    let ok_lbl = catalog.get("btn-ok").unwrap_or("OK");
    let cancel_lbl = catalog.get("btn-cancel").unwrap_or("Cancel");
    let apply_lbl = catalog.get("btn-apply").unwrap_or("Apply");
    let help_lbl = catalog.get("btn-help").unwrap_or("Help");
    let [ok_c, cancel_c, apply_c, help_c] = ui_theme::dialog_footer_buttons(
        ui,
        [
            (ok_lbl, name_valid, true),
            (cancel_lbl, true, false),
            (apply_lbl, name_valid, false),
            (help_lbl, true, false),
        ],
    );
    if ok_c {
        action = state.build_commit_action(script, true);
    } else if cancel_c || ui_theme::modal::consume_dialog_key(ui, popup_was_open, egui::Key::Escape)
    {
        action = StyleEditorAction::Cancel;
    } else if apply_c {
        action = state.build_commit_action(script, false);
    } else if help_c {
        action = StyleEditorAction::OpenHelp;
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
                        let cat = Catalog::for_locale(i18n_catalog::Locale::En);
                        let resp =
                            exact_color_edit_button_srgb_localized(ui, "Primary:", rgb, &cat);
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

    #[test]
    fn style_editor_localizes_in_vi_and_validates_empty_name() {
        use egui_kittest::Harness;
        use egui_kittest::kittest::Queryable;
        use i18n_catalog::Locale;
        use theme::ThemeSpec;

        let script = ScriptFile::new_default();
        let pal = theme::palette(ThemeSpec::Dark);
        let cat_vi = Catalog::for_locale(Locale::Vi);
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
        let st_rc = std::rc::Rc::new(std::cell::RefCell::new(StyleEditorState::default()));
        st_rc.borrow_mut().draft.name.clear();
        let st_ui = std::rc::Rc::clone(&st_rc);
        let mut inited = false;
        let mut harness = Harness::builder()
            .with_size(Vec2::new(680.0, 440.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                if !inited {
                    ui.ctx().set_fonts(fonts.clone());
                    inited = true;
                }
                let mut st = st_ui.borrow_mut();
                let _ = show_style_editor(ui, &mut st, &script, &[], None, &pal, &cat_vi);
            });
        harness.run();
        assert!(harness.query_by_label("Tên kiểu:").is_some());
        assert!(harness.query_by_label("Phông chữ").is_some());
        assert!(harness.query_by_label("Xem trước").is_some());
        assert!(harness.query_by_label("Màu sắc").is_some());
        assert!(harness.query_by_label("Khác").is_some());
        assert!(harness.query_by_label("Trợ giúp").is_some());
        assert!(
            harness
                .query_by_label("Tên kiểu không được để trống hoặc chứa dấu phẩy.")
                .is_some()
        );
    }

    #[test]
    fn default_ass_style_matches_aegisub_1080p_spec() {
        let st = AssStyle::default();
        assert_eq!(st.name(), "Default");
        assert_eq!(st.fontname(), "Arial");
        assert!((st.fontsize() - 68.0).abs() < f64::EPSILON);
        assert_eq!(st.primary_colour(), "&H00FFFFFF");
        assert_eq!(st.secondary_colour(), "&H000000FF");
        assert_eq!(st.outline_colour(), "&H00000000");
        assert_eq!(st.back_colour(), "&H00000000");
        assert_eq!(st.bold(), 0);
        assert_eq!(st.italic(), 0);
        assert_eq!(st.underline(), 0);
        assert_eq!(st.strike_out(), 0);
        assert!((st.scale_x() - 100.0).abs() < f64::EPSILON);
        assert!((st.scale_y() - 100.0).abs() < f64::EPSILON);
        assert!((st.spacing() - 0.0).abs() < f64::EPSILON);
        assert!((st.angle() - 0.0).abs() < f64::EPSILON);
        assert_eq!(st.border_style(), 1);
        assert!((st.outline() - 3.5).abs() < f64::EPSILON);
        assert!((st.shadow() - 1.5).abs() < f64::EPSILON);
        assert_eq!(st.alignment(), 2);
        assert_eq!(st.margin_l(), 96);
        assert_eq!(st.margin_r(), 96);
        assert_eq!(st.margin_v(), 55);
        assert_eq!(st.encoding(), 1);

        let draft = StyleDraft::from_style(&st);
        assert_eq!(draft.preview_text, "HLouisSub\\N0123 日本語");
        let ed = StyleEditorState::default();
        assert_eq!(ed.preview_solid_rgb, [110, 133, 156]);
        assert_eq!(
            ed.preview_backdrop,
            PreviewBackdrop::TintedCheckerboard([110, 133, 156])
        );
    }

    #[test]
    fn style_editor_two_column_no_scroll_and_ok_cancel_apply_help_footer() {
        use egui_kittest::Harness;
        use egui_kittest::kittest::Queryable;
        use i18n_catalog::Locale;
        use theme::ThemeSpec;

        let script = ScriptFile::new_default();
        let pal = theme::palette(ThemeSpec::Dark);
        let cat = Catalog::for_locale(Locale::En);
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
        let st_rc = std::rc::Rc::new(std::cell::RefCell::new(StyleEditorState::default()));
        let last_act = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let st_ui = std::rc::Rc::clone(&st_rc);
        let act_ui = std::rc::Rc::clone(&last_act);
        let avail_fonts = vec!["Arial".to_owned(), "Segoe UI".to_owned()];
        let mut inited = false;
        let mut harness = Harness::builder()
            .with_size(Vec2::new(800.0, 415.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                if !inited {
                    ui.ctx().set_fonts(fonts.clone());
                    inited = true;
                }
                let mut st = st_ui.borrow_mut();
                let act = show_style_editor(ui, &mut st, &script, &avail_fonts, None, &pal, &cat);
                if !matches!(act, StyleEditorAction::None) {
                    act_ui.borrow_mut().push(act);
                }
            });
        harness.run();

        // 2-column Aegisub group alignment: Font (left column) sits beside Outline (right column),
        // and footer [OK] [Cancel] [Apply] [Help] sits cleanly left-to-right at the bottom.
        let font_rect = harness.get_by_label("Font").rect();
        let colors_rect = harness.get_by_label("Colors").rect();
        let outline_rect = harness
            .query_all_by_value("Outline")
            .find(|n| n.rect().top() < colors_rect.top())
            .expect("top-right Outline group header")
            .rect();
        let misc_rect = harness.get_by_label("Miscellaneous").rect();
        let preview_rect = harness.get_by_label("Preview").rect();
        assert!(
            outline_rect.left() > font_rect.right(),
            "Outline must sit in right column beside Font (font={font_rect:?}, outline={outline_rect:?})"
        );
        assert!(
            misc_rect.top() >= outline_rect.bottom() - 2.0
                && preview_rect.top() >= misc_rect.bottom() - 2.0,
            "Right column must stack Outline -> Miscellaneous -> Preview"
        );

        let ok_r = harness.get_by_label("OK").rect();
        let cancel_r = harness.get_by_label("Cancel").rect();
        let apply_r = harness.get_by_label("Apply").rect();
        let help_r = harness.get_by_label("Help").rect();
        assert!(
            ok_r.right() <= cancel_r.left()
                && cancel_r.right() <= apply_r.left()
                && apply_r.right() <= help_r.left(),
            "Footer order must be [OK] [Cancel] [Apply] [Help], got ok={ok_r:?} cancel={cancel_r:?} apply={apply_r:?} help={help_r:?}"
        );
        assert!(
            help_r.bottom() <= 415.0,
            "Entire 2-column Style Editor must fit without vertical scrolling (help_r={help_r:?})"
        );

        // Clicking Help emits OpenHelp cleanly.
        harness.get_by_label("Help").click();
        harness.run();
        assert!(
            matches!(last_act.borrow().last(), Some(StyleEditorAction::OpenHelp)),
            "Clicking Help must emit StyleEditorAction::OpenHelp, got {:?}",
            *last_act.borrow()
        );
    }

    #[test]
    fn style_editor_preserves_embedded_and_uninstalled_fonts_and_bounds_wide_panel() {
        use egui_kittest::Harness;
        use egui_kittest::kittest::Queryable as _;
        use i18n_catalog::Locale;
        use theme::ThemeSpec;

        let mut script = ScriptFile::new_default();
        if let Some(st) = script
            .styles_section_mut()
            .and_then(|sec| sec.get_style_mut(0))
        {
            st.set_fontname("UninstalledCustomFont999");
        }
        let pal = theme::palette(ThemeSpec::Dark);
        let cat = Catalog::for_locale(Locale::En);
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());

        let mut state = StyleEditorState::default();
        state.load_from_script(&script, Some("Default"), false);
        assert_eq!(state.draft.fontname, "UninstalledCustomFont999");

        let st_rc = std::rc::Rc::new(std::cell::RefCell::new(state));
        let st_ui = std::rc::Rc::clone(&st_rc);
        let installed_fonts = vec![
            "Arial".to_owned(),
            "Segoe UI".to_owned(),
            "Tahoma".to_owned(),
        ];
        let mut inited = false;
        let mut harness = Harness::builder()
            .with_size(Vec2::new(1440.0, 460.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                if !inited {
                    ui.ctx().set_fonts(fonts.clone());
                    inited = true;
                }
                let mut st = st_ui.borrow_mut();
                let _ = show_style_editor(ui, &mut st, &script, &installed_fonts, None, &pal, &cat);
            });
        harness.run();

        // H10B-01: Uninstalled / remote / embedded font name MUST be preserved instead of replaced by Arial.
        assert_eq!(st_rc.borrow().draft.fontname, "UninstalledCustomFont999");
        assert!(
            harness
                .query_by_label("Font not installed on this system (name preserved).")
                .is_some()
        );
        // W17-11: Even in a 1440dp wide container, Style Editor stays compact instead of stretching full screen.
        let preview_rect = harness.get_by_label("Preview").rect();
        assert!(
            preview_rect.right() <= 760.0,
            "Style Editor stretched horizontally across wide window: preview_rect={preview_rect:?}"
        );
    }

    #[test]
    fn w24_h5_star_ci_missing_style_no_premature_mutate_and_compact_footer() {
        use egui_kittest::Harness;
        use egui_kittest::kittest::Queryable as _;
        use i18n_catalog::Locale;
        use theme::ThemeSpec;

        // 1. `*default` (star-prefixed + different ASCII case) must match `Default` even when `Sign` is first.
        let script = ass_core::parse_ass(
            "[Script Info]\nScriptType: v4.00+\n\n\
             [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
             Style: Sign,Tahoma,36,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,8,10,10,10,1\n\
             Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n",
        )
        .value;
        let mut state = StyleEditorState::default();
        state.load_from_script(&script, Some("*default"), false);
        assert_eq!(
            state.draft.name, "Default",
            "*default must match existing Default style, not fall back to first style Sign"
        );
        assert_eq!(
            state.target,
            StyleEditTarget::Script {
                original_name: "Default".to_owned(),
            }
        );

        // 2. Missing style & missing [V4+ Styles] (e.g. .srt/.vtt SecondSub) must insert cleanly on commit.
        let mut srt_like = ass_core::parse_ass(
            "[Script Info]\nScriptType: v4.00+\n\n\
             [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
             Dialogue: 0,0:00:01.00,0:00:03.00,SecondSub,,0,0,0,,Line 1\n",
        )
        .value;
        state.load_from_script(&srt_like, Some("SecondSub"), false);
        assert_eq!(state.draft.name, "SecondSub");
        let act = state.build_commit_action(&srt_like, true);
        let StyleEditorAction::CommitScriptEdit {
            command,
            updated_name,
            ..
        } = act
        else {
            panic!(
                "missing style on script without [V4+ Styles] must build CommitScriptEdit, got err={:?}",
                state.error_message
            );
        };
        assert_eq!(updated_name, "SecondSub");
        command
            .apply(&mut srt_like)
            .expect("insert style onto srt-like script");
        assert!(srt_like.styles().any(|s| s.name() == "SecondSub"));

        // 3. Premature original_name mutation: build_commit_action must NOT mutate target.original_name before host commit.
        let mut rename_state = StyleEditorState::default();
        rename_state.load_from_script(&script, Some("Default"), false);
        rename_state.draft.name = "DefaultRenamed".to_owned();
        let rename_act = rename_state.build_commit_action(&script, false);
        assert!(matches!(
            rename_act,
            StyleEditorAction::CommitScriptEdit { .. }
        ));
        assert_eq!(
            rename_state.target,
            StyleEditTarget::Script {
                original_name: "Default".to_owned(),
            },
            "build_commit_action must not mutate target.original_name before host confirms commit"
        );
        // Simulating failed host commit: retry against unchanged `&script` still succeeds.
        rename_state.error_message = Some("host commit failed".to_owned());
        let retry_act = rename_state.build_commit_action(&script, true);
        assert!(
            matches!(retry_act, StyleEditorAction::CommitScriptEdit { .. }),
            "retrying after failed host commit must still find original style Default, err={:?}",
            rename_state.error_message
        );

        // 4. Compact window (1200x760 @ 2x DPI = 600x380 logical): footer [OK] [Cancel] [Apply] [Help] stays pinned & visible.
        for locale in [Locale::En, Locale::Vi] {
            let pal = theme::palette(ThemeSpec::Dark);
            let cat = Catalog::for_locale(locale);
            let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
            let st_rc = std::rc::Rc::new(std::cell::RefCell::new(StyleEditorState::default()));
            let st_ui = std::rc::Rc::clone(&st_rc);
            let script_c = script.clone();
            let cat_ui = cat.clone();
            let mut inited = false;
            let mut harness = Harness::builder()
                .with_size(Vec2::new(600.0, 380.0))
                .with_accessibility_check(false)
                .build_ui(move |ui| {
                    if !inited {
                        ui.ctx().set_fonts(fonts.clone());
                        inited = true;
                    }
                    let mut st = st_ui.borrow_mut();
                    let _ = show_style_editor(ui, &mut st, &script_c, &[], None, &pal, &cat_ui);
                });
            harness.run();
            for key in ["btn-ok", "btn-cancel", "btn-apply", "btn-help"] {
                let lbl = cat.get(key).unwrap_or(key);
                let rect = harness.get_by_label(lbl).rect();
                assert!(
                    rect.is_positive() && rect.bottom() <= 380.0 && rect.right() <= 600.0,
                    "compact 600x380 footer button {lbl:?} clipped: rect={rect:?} (locale={locale:?})"
                );
            }
        }
    }

    #[test]
    fn w24_l1_4_alpha_a11y_separator_tooltip_and_size_a11y_no_colon() {
        use egui_kittest::Harness;
        use egui_kittest::kittest::Queryable as _;
        use i18n_catalog::Locale;
        use theme::ThemeSpec;

        for (locale, expected_alpha_lbl, expected_size_lbl, expected_tip_sub) in [
            (Locale::Vi, "Chính: Độ trong suốt Alpha", "Cỡ chữ", "255"),
            (Locale::En, "Primary: Alpha", "Size", "255 = transparent"),
        ] {
            let script = ScriptFile::new_default();
            let pal = theme::palette(ThemeSpec::Light);
            let cat = Catalog::for_locale(locale);
            let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
            let st_rc = std::rc::Rc::new(std::cell::RefCell::new(StyleEditorState::default()));
            let st_ui = std::rc::Rc::clone(&st_rc);
            let mut inited = false;
            let mut harness = Harness::builder()
                .with_size(Vec2::new(800.0, 480.0))
                .with_accessibility_check(false)
                .build_ui(move |ui| {
                    if !inited {
                        ui.ctx().set_fonts(fonts.clone());
                        inited = true;
                    }
                    let mut st = st_ui.borrow_mut();
                    let _ = show_style_editor(ui, &mut st, &script, &[], None, &pal, &cat);
                });
            harness.run();

            let alpha_node = harness
                .query_by_label(expected_alpha_lbl)
                .unwrap_or_else(|| panic!("missing alpha a11y label {expected_alpha_lbl:?}"));
            assert!(
                harness.query_by_label(expected_size_lbl).is_some(),
                "missing size a11y label without colon {expected_size_lbl:?}"
            );
            assert!(
                harness
                    .query_by_label(&format!("{expected_size_lbl}:"))
                    .is_none(),
                "size a11y label must not retain trailing colon"
            );

            alpha_node.hover();
            harness.run();
            assert!(
                harness
                    .query_all_by_label_contains(expected_tip_sub)
                    .next()
                    .is_some(),
                "hovering alpha spinner must show 0=opaque..255=transparent tooltip (expected {expected_tip_sub:?}, locale={locale:?})"
            );
        }
    }

    #[test]
    fn w24_s6_s10_localized_dup_clear_on_edit_color_hex_enter_non_overlap_and_even_margins_align() {
        use egui_kittest::Harness;
        use egui_kittest::kittest::Queryable as _;
        use i18n_catalog::Locale;
        use theme::ThemeSpec;

        let script = ass_core::parse_ass(
            "[Script Info]\nScriptType: v4.00+\n\n\
             [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
             Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\
             Style: Sign,Arial,36,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,8,10,10,10,1\n",
        )
        .value;

        // 1. Vietnamese duplicate-name error is localized and clears immediately when editing Style name.
        {
            let pal = theme::palette(ThemeSpec::Dark);
            let cat_vi = Catalog::for_locale(Locale::Vi);
            let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
            let mut init_st = StyleEditorState::default();
            init_st.load_from_script(&script, Some("Sign"), false);
            init_st.draft.name = "Default".to_owned();
            let st_rc = std::rc::Rc::new(std::cell::RefCell::new(init_st));
            let st_ui = std::rc::Rc::clone(&st_rc);
            let script_c = script.clone();
            let mut inited = false;
            let mut harness = Harness::builder()
                .with_size(Vec2::new(800.0, 480.0))
                .with_accessibility_check(false)
                .build_ui(move |ui| {
                    if !inited {
                        ui.ctx().set_fonts(fonts.clone());
                        inited = true;
                    }
                    let mut st = st_ui.borrow_mut();
                    let _ = show_style_editor(ui, &mut st, &script_c, &[], None, &pal, &cat_vi);
                });
            harness.run();
            harness.get_by_label("Áp dụng").click();
            harness.run();
            let err = st_rc
                .borrow()
                .error_message
                .clone()
                .expect("duplicate error must be set");
            assert!(
                !err.contains("style name already exists") && err.contains("Default"),
                "VI duplicate error leaked raw English: {err:?}"
            );
            // Editing the Style name input clears error_message immediately without needing Apply/OK.
            let name_edit = harness.get_by_label("Tên kiểu:");
            name_edit.click();
            harness.run();
            harness.get_by_label("Tên kiểu:").type_text("1");
            harness.run();
            assert!(
                st_rc.borrow().error_message.is_none(),
                "error_message must clear immediately when editing style name, stayed {:?}",
                st_rc.borrow().error_message
            );
        }

        // 2. Inline color popup: Hex: Enter parses/applies #22CC44 and does not overlap Primary Alpha or Alignment.
        {
            let pal = theme::palette(ThemeSpec::Light);
            let cat_en = Catalog::for_locale(Locale::En);
            let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
            let mut init_st = StyleEditorState::default();
            init_st.load_from_script(&script, Some("Default"), false);
            let st_rc = std::rc::Rc::new(std::cell::RefCell::new(init_st));
            let st_ui = std::rc::Rc::clone(&st_rc);
            let script_c = script.clone();
            let mut inited = false;
            let mut harness = Harness::builder()
                .with_size(Vec2::new(820.0, 520.0))
                .with_accessibility_check(false)
                .build_ui(move |ui| {
                    if !inited {
                        ui.ctx().set_fonts(fonts.clone());
                        inited = true;
                    }
                    let mut st = st_ui.borrow_mut();
                    let _ = show_style_editor(ui, &mut st, &script_c, &[], None, &pal, &cat_en);
                });
            harness.run();

            let alpha_rect = harness.get_by_label("Primary: Alpha").rect();
            let align_rect = harness.get_by_label("Alignment (\\an)").rect();
            harness
                .get_by_role_and_label(egui::accesskit::Role::ColorWell, "Primary")
                .click();
            harness.run();

            let hex_rect = harness.get_by_label("Hex:").rect();
            assert!(
                !hex_rect.intersects(alpha_rect) && !hex_rect.intersects(align_rect),
                "color popup Hex field ({hex_rect:?}) must not overlap Primary Alpha ({alpha_rect:?}) or Alignment ({align_rect:?})"
            );

            harness.get_by_label("Hex:").click();
            harness.run();
            harness.key_combination_modifiers(egui::Modifiers::COMMAND, &[egui::Key::A]);
            harness.run();
            harness.get_by_label("Hex:").type_text("#22CC44");
            harness.key_press(egui::Key::Enter);
            harness.run();

            let col = st_rc.borrow().draft.primary_color;
            assert_eq!(
                (col.r, col.g, col.b),
                (0x22, 0xCC, 0x44),
                "typing #22CC44 + Enter in Hex: must update primary_color, got {col:?}"
            );
        }

        // 3. Margins and Alignment (\an) group cards must have equal bottom/height in EN and VI.
        for (locale, margins_lbl, align_lbl) in [
            (Locale::En, "Margins", "Alignment (\\an)"),
            (Locale::Vi, "Lề", "Căn lề (\\an)"),
        ] {
            let pal = theme::palette(ThemeSpec::Light);
            let cat = Catalog::for_locale(locale);
            let ctx = egui::Context::default();
            ctx.set_fonts(ui_theme::build_font_definitions(
                &ui_theme::FontConfig::default(),
            ));
            let mut st = StyleEditorState::default();
            st.load_from_script(&script, Some("Default"), false);
            let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 500.0));
            let mut out = egui::FullOutput::default();
            for _ in 0..2 {
                out = ctx.run_ui(
                    egui::RawInput {
                        screen_rect: Some(screen),
                        ..Default::default()
                    },
                    |ui| {
                        egui::CentralPanel::default().show(ui, |ui| {
                            let _ = show_style_editor(ui, &mut st, &script, &[], None, &pal, &cat);
                            let _ = ui.ctx().accesskit_node_builder(egui::Id::NULL, |_| {});
                        });
                    },
                );
                out.textures_delta.clear();
            }
            let find_text_pos = |needle: &str| -> Option<Pos2> {
                out.shapes.iter().find_map(|cs| match &cs.shape {
                    Shape::Text(t) if t.galley.text() == needle => Some(t.pos),
                    _ => None,
                })
            };
            let m_pos = find_text_pos(margins_lbl).expect("margins header pos");
            let a_pos = find_text_pos(align_lbl).expect("alignment header pos");
            let margins_hdr_rect = Rect::from_min_size(m_pos, Vec2::splat(10.0));
            let align_hdr_rect = Rect::from_min_size(a_pos, Vec2::splat(10.0));
            let find_card = |inner: Rect| -> Rect {
                out.shapes
                    .iter()
                    .filter_map(|cs| match &cs.shape {
                        Shape::Rect(r)
                            if r.rect.contains(inner.center())
                                && r.rect.width() > 90.0
                                && r.rect.width() < 260.0
                                && r.rect.height() > 50.0
                                && r.rect.height() < 160.0 =>
                        {
                            Some(r.rect)
                        }
                        _ => None,
                    })
                    .min_by(|a, b| a.area().total_cmp(&b.area()))
                    .expect("card rect enclosing header")
            };
            let m_card = find_card(margins_hdr_rect);
            let a_card = find_card(align_hdr_rect);
            assert!(
                (m_card.bottom() - a_card.bottom()).abs() <= 1.0,
                "Margins card ({m_card:?}) and Alignment card ({a_card:?}) bottom mismatch in {locale:?}"
            );
        }
    }
}
