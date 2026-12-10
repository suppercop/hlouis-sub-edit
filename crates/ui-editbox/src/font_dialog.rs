//! Non-overlapping Aegisub 3.5.1 floating `Font` picker dialog for `EditBox` (`fn` / `"edit/font"`).

use crate::{a11y, compute_non_overlapping_pos, is_light_palette};
use ass_core::{AssStyle, EditCommand};
use document::{CommitType, DocumentController};
use edit_box_ops::{TextSelection, effective_state_at, is_r_reset_tag, set_tag_with_styles};
use egui::{CornerRadius, Key, Pos2, Rect, RichText, ScrollArea, Stroke, TextEdit, Vec2};
use i18n_catalog::Catalog;
use std::fmt::Write as _;
use theme::Palette;
use ui_theme::rgba;

/// Fixed logical dimensions of the floating `Font` dialog (`~460 x 410 px`).
pub const FONT_DIALOG_SIZE: Vec2 = Vec2::new(460.0, 410.0);

/// Standard Aegisub/Windows point-size presets displayed in the `Size:` column.
pub const FONT_SIZE_PRESETS: &[u32] =
    &[8, 9, 10, 11, 12, 14, 16, 18, 20, 22, 24, 26, 28, 36, 48, 72];

/// Standard ASS `\fe` encoding presets displayed in the `Script:` dropdown.
pub const FONT_SCRIPT_PRESETS: &[(i32, &str)] = &[
    (0, "0 - ANSI / Western"),
    (1, "1 - Default"),
    (128, "128 - Shift_JIS"),
    (129, "129 - Hangul"),
    (134, "134 - GB2312"),
    (136, "136 - CHINESEBIG5"),
    (163, "163 - Vietnamese"),
    (177, "177 - Hebrew"),
    (178, "178 - Arabic"),
    (186, "186 - Baltic"),
    (204, "204 - Russian"),
    (222, "222 - Thai"),
    (238, "238 - East Europe"),
];

/// Outcome produced by rendering [`FontDialogState`].
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum FontDialogOutcome {
    None,
    Applied {
        line_idx: usize,
        doc_slot: u8,
        new_text: String,
        selection: TextSelection,
    },
    Cancelled,
}

#[derive(Debug, Clone, PartialEq)]
#[allow(clippy::struct_excessive_bools)]
struct FontInitialSnapshot {
    font_name: String,
    font_size: f64,
    bold: bool,
    italic: bool,
    underline: bool,
    strikeout: bool,
    encoding: i32,
}

/// Self-contained state for the floating Aegisub-style `Font` picker window.
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct FontDialogState {
    pub open: bool,
    pub open_gen: u64,
    pub doc_instance_id: u64,
    pub base_commit_id: u64,
    pub line_idx: Option<usize>,
    pub doc_slot: u8,
    pub selection: TextSelection,
    user_dragged: bool,
    drag_pos: Option<Pos2>,
    last_auto_pos: Option<Pos2>,
    pub last_dlg_rect: Option<Rect>,

    families: Vec<String>,
    families_lower: Vec<String>,
    filtered_indices: Vec<usize>,
    font_filter: String,
    cached_filter: String,
    cached_filter_valid: bool,
    filter_lower_buf: String,

    font_name: String,
    font_size: f64,
    size_buf: String,
    bold: bool,
    italic: bool,
    underline: bool,
    strikeout: bool,
    encoding: i32,
    script_label_buf: String,
    script_label_for: Option<i32>,
    initial: Option<FontInitialSnapshot>,
}

impl Default for FontDialogState {
    fn default() -> Self {
        Self {
            open: false,
            open_gen: 0,
            doc_instance_id: 0,
            base_commit_id: 0,
            line_idx: None,
            doc_slot: 0,
            selection: TextSelection::caret(0),
            user_dragged: false,
            drag_pos: None,
            last_auto_pos: None,
            last_dlg_rect: None,
            families: Vec::new(),
            families_lower: Vec::new(),
            filtered_indices: Vec::new(),
            font_filter: String::with_capacity(64),
            cached_filter: String::with_capacity(64),
            cached_filter_valid: false,
            filter_lower_buf: String::with_capacity(64),
            font_name: String::from("Arial"),
            font_size: 20.0,
            size_buf: String::from("20"),
            bold: false,
            italic: false,
            underline: false,
            strikeout: false,
            encoding: 1,
            script_label_buf: String::with_capacity(32),
            script_label_for: None,
            initial: None,
        }
    }
}

/// Scans override blocks strictly before `cursor_byte` in `text` to resolve effective `\fe`
/// encoding (handling `}` / `\r` resets cleanly, falling back to `style_name`'s `AssStyle`).
#[must_use]
pub fn effective_encoding_at(
    text: &str,
    style_name: &str,
    styles: &[AssStyle],
    cursor_byte: usize,
) -> i32 {
    let find_style = |name: &str| -> i32 {
        styles
            .iter()
            .find(|s| s.name().eq_ignore_ascii_case(name))
            .map_or_else(
                || styles.first().map_or(1, AssStyle::encoding),
                AssStyle::encoding,
            )
    };
    let line_base = find_style(style_name);
    let mut current = line_base;
    let mut limit = cursor_byte.min(text.len());
    while limit > 0 && !text.is_char_boundary(limit) {
        limit -= 1;
    }
    let mut pos = 0usize;
    while pos < limit {
        let Some(rel_open) = text[pos..limit].find('{') else {
            break;
        };
        let block_start = pos + rel_open + 1;
        let Some(rel_close) = text[block_start..].find('}') else {
            // Unclosed `{...}` up to `limit`: inspect tags before `limit`.
            let inner = &text[block_start..limit];
            scan_encoding_tags(inner, line_base, styles, &mut current);
            break;
        };
        let block_end = block_start + rel_close;
        if block_end <= limit {
            let inner = &text[block_start..block_end];
            scan_encoding_tags(inner, line_base, styles, &mut current);
            pos = block_end + 1;
        } else {
            // Cursor is inside this `{...}` block: scan only up to cursor.
            let inner = &text[block_start..limit];
            scan_encoding_tags(inner, line_base, styles, &mut current);
            break;
        }
    }
    current
}

fn scan_encoding_tags(block: &str, line_base: i32, styles: &[AssStyle], current: &mut i32) {
    let bytes = block.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    while i < len {
        if bytes[i] != b'\\' {
            i += 1;
            continue;
        }
        i += 1;
        if i >= len {
            break;
        }
        // Skip function arguments in `(...)` or color hex `&...&` cleanly.
        if bytes[i] == b'r' {
            let arg_start = i + 1;
            let mut j = arg_start;
            while j < len && bytes[j] != b'\\' {
                j += 1;
            }
            if is_r_reset_tag(&bytes[i..j], styles) {
                let target = block[arg_start..j].trim();
                *current = if target.is_empty() {
                    line_base
                } else {
                    styles
                        .iter()
                        .find(|s| s.name().eq_ignore_ascii_case(target))
                        .map_or(line_base, AssStyle::encoding)
                };
                i = j;
                continue;
            }
        }
        if i + 1 < len && bytes[i] == b'f' && bytes[i + 1] == b'e' {
            let arg_start = i + 2;
            let mut j = arg_start;
            if j < len && (bytes[j] == b'+' || bytes[j] == b'-') {
                j += 1;
            }
            while j < len && bytes[j].is_ascii_digit() {
                j += 1;
            }
            let digits = &block[arg_start..j];
            if digits.is_empty() || digits == "+" || digits == "-" {
                *current = line_base;
            } else if let Ok(v) = digits.parse::<i32>() {
                *current = v;
            }
            i = j;
            continue;
        }
        // Advance past this tag identifier to next `\` (or skip nested parens).
        let mut depth = 0u32;
        while i < len {
            match bytes[i] {
                b'(' => depth = depth.saturating_add(1),
                b')' => depth = depth.saturating_sub(1),
                b'\\' if depth == 0 => break,
                _ => {}
            }
            i += 1;
        }
    }
}

fn format_font_size_into(sz: f64, out: &mut String) {
    out.clear();
    let rounded = sz.round();
    if (sz - rounded).abs() < 1e-4 {
        #[allow(clippy::cast_possible_truncation)]
        let iv = rounded as i64;
        let _ = write!(out, "{iv}");
    } else {
        let _ = write!(out, "{sz:.2}");
        while out.ends_with('0') {
            out.pop();
        }
        if out.ends_with('.') {
            out.pop();
        }
    }
}

fn format_script_label_into(code: i32, out: &mut String) {
    out.clear();
    for &(preset_code, label) in FONT_SCRIPT_PRESETS {
        if preset_code == code {
            out.push_str(label);
            return;
        }
    }
    let _ = write!(out, "{code}");
}

impl FontDialogState {
    #[allow(clippy::too_many_arguments)]
    pub fn open_for_line(
        &mut self,
        styles: &[AssStyle],
        doc_instance_id: u64,
        base_commit_id: u64,
        line_idx: usize,
        doc_slot: u8,
        text: &str,
        style_name: &str,
        sel: TextSelection,
    ) {
        let clamped_sel = TextSelection::clamped(sel.start, sel.end, text);
        let eff = effective_state_at(text, style_name, styles, clamped_sel.start);
        let eff_enc = effective_encoding_at(text, style_name, styles, clamped_sel.start);

        self.refresh_families();
        self.font_filter.clear();
        self.cached_filter_valid = false;
        self.rebuild_filtered_cache();

        self.font_name.clone_from(&eff.font_name);
        self.font_size = if eff.font_size > 0.0 {
            eff.font_size
        } else {
            20.0
        };
        format_font_size_into(self.font_size, &mut self.size_buf);
        self.bold = eff.bold;
        self.italic = eff.italic;
        self.underline = eff.underline;
        self.strikeout = eff.strikeout;
        self.encoding = eff_enc;
        self.script_label_for = None;

        self.initial = Some(FontInitialSnapshot {
            font_name: eff.font_name,
            font_size: self.font_size,
            bold: eff.bold,
            italic: eff.italic,
            underline: eff.underline,
            strikeout: eff.strikeout,
            encoding: eff_enc,
        });

        self.doc_instance_id = doc_instance_id;
        self.base_commit_id = base_commit_id;
        self.line_idx = Some(line_idx);
        self.doc_slot = doc_slot;
        self.selection = clamped_sel;
        self.open = true;
        self.open_gen = self.open_gen.wrapping_add(1);
        self.user_dragged = false;
        self.drag_pos = None;
        self.last_auto_pos = None;
        self.last_dlg_rect = None;
    }

    pub fn close(&mut self) {
        self.open = false;
        self.initial = None;
        self.doc_instance_id = 0;
        self.base_commit_id = 0;
        self.line_idx = None;
        self.drag_pos = None;
    }

    /// Selected font family name currently active in `Font` dialog.
    #[cfg(test)]
    #[must_use]
    pub fn selected_font_name(&self) -> &str {
        &self.font_name
    }

    /// Sets the selected font family name directly during headless widget tests.
    #[cfg(test)]
    pub fn set_preview_font_for_test(&mut self, face: &str) {
        face.clone_into(&mut self.font_name);
    }

    fn refresh_families(&mut self) {
        self.families = ui_theme::fonts::refresh_installed_system_font_families();
        self.families_lower.clear();
        self.families_lower.reserve(self.families.len());
        for f in &self.families {
            self.families_lower.push(f.to_ascii_lowercase());
        }
    }

    fn rebuild_filtered_cache(&mut self) {
        if self.cached_filter_valid && self.cached_filter == self.font_filter {
            return;
        }
        self.cached_filter.clear();
        self.cached_filter.push_str(&self.font_filter);
        self.cached_filter_valid = true;

        self.filter_lower_buf.clear();
        if self.font_filter.is_ascii() {
            self.filter_lower_buf.push_str(self.font_filter.trim());
            self.filter_lower_buf.make_ascii_lowercase();
        } else {
            for ch in self.font_filter.trim().chars() {
                for lc in ch.to_lowercase() {
                    self.filter_lower_buf.push(lc);
                }
            }
        }
        self.filtered_indices.clear();
        let needle = self.filter_lower_buf.as_str();
        if needle.is_empty() {
            self.filtered_indices.extend(0..self.families.len());
        } else {
            for (idx, lower) in self.families_lower.iter().enumerate() {
                if lower.starts_with(needle) {
                    self.filtered_indices.push(idx);
                }
            }
            for (idx, lower) in self.families_lower.iter().enumerate() {
                if !lower.starts_with(needle) && lower.contains(needle) {
                    self.filtered_indices.push(idx);
                }
            }
        }
    }

    fn style_label(bold: bool, italic: bool, catalog: &Catalog) -> &str {
        match (bold, italic) {
            (false, false) => catalog
                .get("editbox-font-style-regular")
                .unwrap_or("Regular"),
            (false, true) => catalog.get("editbox-font-style-italic").unwrap_or("Italic"),
            (true, false) => catalog.get("editbox-font-style-bold").unwrap_or("Bold"),
            (true, true) => catalog
                .get("editbox-font-style-bold-italic")
                .unwrap_or("Bold Italic"),
        }
    }

    /// Computes changed override tags against `self.initial` and builds `(new_text, new_sel)`
    /// cleanly starting from `(base_text, base_sel)`.
    #[must_use]
    pub fn build_applied_edit(
        &self,
        base_text: &str,
        base_sel: TextSelection,
        styles: &[AssStyle],
    ) -> Option<(String, TextSelection)> {
        let init = self.initial.as_ref()?;
        let mut cur_text = base_text.to_owned();
        let mut cur_sel = TextSelection::clamped(base_sel.start, base_sel.end, &cur_text);

        if self.font_name != init.font_name && !self.font_name.is_empty() {
            let res = set_tag_with_styles(&cur_text, cur_sel, "fn", &self.font_name, styles);
            cur_text = res.text;
            cur_sel = res.selection;
        }
        if (self.font_size - init.font_size).abs() > 1e-4 && self.font_size > 0.0 {
            let mut sz_buf = String::with_capacity(16);
            format_font_size_into(self.font_size, &mut sz_buf);
            let res = set_tag_with_styles(&cur_text, cur_sel, "fs", &sz_buf, styles);
            cur_text = res.text;
            cur_sel = res.selection;
        }
        if self.bold != init.bold {
            let val = if self.bold { "1" } else { "0" };
            let res = set_tag_with_styles(&cur_text, cur_sel, "b", val, styles);
            cur_text = res.text;
            cur_sel = res.selection;
        }
        if self.italic != init.italic {
            let val = if self.italic { "1" } else { "0" };
            let res = set_tag_with_styles(&cur_text, cur_sel, "i", val, styles);
            cur_text = res.text;
            cur_sel = res.selection;
        }
        if self.underline != init.underline {
            let val = if self.underline { "1" } else { "0" };
            let res = set_tag_with_styles(&cur_text, cur_sel, "u", val, styles);
            cur_text = res.text;
            cur_sel = res.selection;
        }
        if self.strikeout != init.strikeout {
            let val = if self.strikeout { "1" } else { "0" };
            let res = set_tag_with_styles(&cur_text, cur_sel, "s", val, styles);
            cur_text = res.text;
            cur_sel = res.selection;
        }
        if self.encoding != init.encoding {
            let mut enc_buf = String::with_capacity(12);
            let _ = write!(enc_buf, "{}", self.encoding);
            let res = set_tag_with_styles(&cur_text, cur_sel, "fe", &enc_buf, styles);
            cur_text = res.text;
            cur_sel = res.selection;
        }
        Some((cur_text, cur_sel))
    }

    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    pub(crate) fn show(
        &mut self,
        ctx: &egui::Context,
        doc: &mut DocumentController,
        styles: &[AssStyle],
        current_text: &str,
        [panel_rect, text_rect]: [Rect; 2],
        (palette, catalog): (&Palette, &Catalog),
        external_help_open: bool,
    ) -> FontDialogOutcome {
        if !self.open {
            return FontDialogOutcome::None;
        }
        let Some(line_idx) = self.line_idx else {
            self.close();
            return FontDialogOutcome::Cancelled;
        };
        if doc.instance_id() != self.doc_instance_id {
            self.close();
            return FontDialogOutcome::Cancelled;
        }

        self.rebuild_filtered_cache();
        if self.script_label_for != Some(self.encoding) {
            format_script_label_into(self.encoding, &mut self.script_label_buf);
            self.script_label_for = Some(self.encoding);
        }

        let viewport = ctx.input(egui::InputState::viewport_rect);
        let auto_pos =
            compute_non_overlapping_pos(viewport, panel_rect, text_rect, FONT_DIALOG_SIZE);
        if !self.user_dragged && self.last_auto_pos != Some(auto_pos) {
            self.last_auto_pos = Some(auto_pos);
            self.drag_pos = None;
        }
        let raw_pos = if self.user_dragged {
            self.drag_pos.unwrap_or(auto_pos)
        } else {
            auto_pos
        };
        let max_x = (viewport.right() - FONT_DIALOG_SIZE.x).max(viewport.left());
        let max_y = (viewport.bottom() - FONT_DIALOG_SIZE.y).max(viewport.top());
        let win_pos = Pos2::new(
            raw_pos.x.clamp(viewport.left(), max_x),
            raw_pos.y.clamp(viewport.top(), max_y),
        );

        let popup_was_open = egui::Popup::is_any_open(ctx);
        let mut accept_ok = false;
        let mut cancel_req = false;
        let mut win_open = true;

        let title = catalog.get("editbox-font-dlg-title").unwrap_or("Font");
        let close_label = catalog.get("dlg-close-window").unwrap_or("Close window");
        let a11y_enabled = ctx.has_accesskit_node(egui::accesskit_root_id());
        let border_col = rgba(palette.border);
        let dark_mode = !is_light_palette(palette);
        let input_bg = rgba(palette.grid_bg);
        let text_col = rgba(palette.text_primary);

        let dlg_id = egui::Id::unique(("editbox_font_dlg", self.doc_slot, self.open_gen));
        let open_t = ui_theme::eval_modal_open_spring(ctx, dlg_id, true);
        let ppp = ctx.pixels_per_point();
        let slide_y = ui_theme::snap_px((1.0 - open_t) * 6.0, ppp);
        let anim_pos = Pos2::new(
            ui_theme::snap_px(win_pos.x, ppp),
            ui_theme::snap_px((win_pos.y + slide_y).clamp(viewport.top(), max_y), ppp),
        );
        let win = egui::Window::new(title)
            .id(dlg_id)
            .title_bar(false)
            .collapsible(false)
            .resizable(false)
            .movable(false)
            .current_pos(anim_pos)
            .default_size(FONT_DIALOG_SIZE)
            .min_size(FONT_DIALOG_SIZE)
            .max_size(FONT_DIALOG_SIZE)
            .constrain_to(viewport)
            .frame(ui_theme::cyber_dialog_frame(palette));

        let win_resp = win.show(ctx, |ui| {
            if open_t < 0.999 {
                ui.set_opacity(0.65 + 0.35 * open_t);
            }
            ui.visuals_mut().extreme_bg_color = input_bg;
            let inner_w = ui.available_width().max(FONT_DIALOG_SIZE.x - 4.0);
            ui.set_max_width(inner_w);
            ui.spacing_mut().item_spacing = Vec2::ZERO;
            let (closed_x, drag_delta) =
                crate::show_floating_caption_bar(ui, dlg_id, title, close_label, inner_w, palette);
            if closed_x {
                win_open = false;
            }
            if drag_delta != Vec2::ZERO {
                self.user_dragged = true;
                self.drag_pos = Some(win_pos + drag_delta);
            }

            egui::Frame::NONE
                .inner_margin(egui::Margin::symmetric(10, 6))
                .show(ui, |ui| {
                    let content_w = inner_w - 20.0;
                    ui.set_width(content_w);
                    ui.set_max_width(content_w);
                    ui.spacing_mut().item_spacing = Vec2::new(6.0, 5.0);

                    // Top 3 Columns: Font | Font style | Size
                    ui.horizontal_top(|ui| {
                        let col_font_w = 190.0;
                        let col_style_w = 132.0;
                        let col_size_w = 88.0;

                        // ── Column 1: Font (live search filter + virtualized list) ──
                        ui.vertical(|ui| {
                            ui.set_width(col_font_w);
                            ui.set_max_width(col_font_w);
                            let font_col_lbl =
                                catalog.get("editbox-font-col-font").unwrap_or("Font:");
                            let lbl_resp = ui.label(font_col_lbl);
                            let filter_hint = catalog
                                .get("editbox-font-filter-hint")
                                .unwrap_or("Filter fonts...");
                            let filter_resp = ui.add_sized(
                                Vec2::new(col_font_w, 22.0),
                                TextEdit::singleline(&mut self.font_filter)
                                    .id_salt("editbox_font_filter")
                                    .desired_width(col_font_w - 6.0)
                                    .hint_text(filter_hint),
                            );
                            let filter_resp = filter_resp.labelled_by(lbl_resp.id);
                            if a11y_enabled {
                                a11y::set_label_and_value(
                                    ui.ctx(),
                                    filter_resp.id,
                                    font_col_lbl,
                                    &self.font_filter,
                                );
                            }
                            if filter_resp.changed() {
                                self.cached_filter_valid = false;
                                self.rebuild_filtered_cache();
                            }

                            let font_list_resp = ui_theme::cyber_well_frame(palette)
                                .inner_margin(egui::Margin::same(3))
                                .show(ui, |ui| {
                                    ui.set_width(col_font_w - 6.0);
                                    ui.spacing_mut().item_spacing.y = 1.0;
                                    let row_h = 18.0;
                                    let count = self.filtered_indices.len();
                                    ScrollArea::vertical()
                                        .id_salt(("editbox_font_fam_scroll", self.open_gen))
                                        .max_height(120.0)
                                        .auto_shrink([false, false])
                                        .show_rows(ui, row_h, count, |ui, range| {
                                            if count == 0 {
                                                ui.weak(
                                                    catalog
                                                        .get("editbox-font-no-matches")
                                                        .unwrap_or("No matching fonts"),
                                                );
                                                return;
                                            }
                                            for pos in range {
                                                if let Some(&fam_idx) =
                                                    self.filtered_indices.get(pos)
                                                    && let Some(fam) = self.families.get(fam_idx)
                                                {
                                                    let selected =
                                                        self.font_name.eq_ignore_ascii_case(fam);
                                                    if ui
                                                        .add_sized(
                                                            Vec2::new(ui.available_width(), row_h),
                                                            egui::Button::selectable(
                                                                selected,
                                                                fam.as_str(),
                                                            ),
                                                        )
                                                        .clicked()
                                                    {
                                                        self.font_name.clone_from(fam);
                                                    }
                                                }
                                            }
                                        });
                                });
                            ui_theme::paint_cyber_elevation_edges(
                                ui.painter(),
                                ui_theme::snap_rect_px(font_list_resp.response.rect, ppp),
                                palette,
                                0,
                                3.0,
                            );
                        });

                        // ── Column 2: Font style (Regular, Italic, Bold, Bold Italic) ──
                        ui.vertical(|ui| {
                            ui.set_width(col_style_w);
                            ui.set_max_width(col_style_w);
                            let style_col_lbl = catalog
                                .get("editbox-font-col-style")
                                .unwrap_or("Font style:");
                            ui.label(style_col_lbl);
                            let active_style_lbl =
                                Self::style_label(self.bold, self.italic, catalog);
                            egui::Frame::new()
                                .fill(input_bg)
                                .stroke(Stroke::new(1.0, border_col))
                                .corner_radius(CornerRadius::same(2))
                                .inner_margin(egui::Margin::symmetric(6, 3))
                                .show(ui, |ui| {
                                    ui.set_width(col_style_w - 12.0);
                                    ui.set_min_height(16.0);
                                    ui.label(RichText::new(active_style_lbl).color(text_col));
                                });
                            let style_list_resp = ui_theme::cyber_well_frame(palette)
                                .inner_margin(egui::Margin::same(3))
                                .show(ui, |ui| {
                                    ui.set_width(col_style_w - 6.0);
                                    ui.spacing_mut().item_spacing.y = 1.0;
                                    let presets = [
                                        (false, false),
                                        (false, true),
                                        (true, false),
                                        (true, true),
                                    ];
                                    ScrollArea::vertical()
                                        .id_salt(("editbox_font_style_scroll", self.open_gen))
                                        .max_height(120.0)
                                        .auto_shrink([false, false])
                                        .show(ui, |ui| {
                                            for (b, it) in presets {
                                                let lbl = Self::style_label(b, it, catalog);
                                                let selected = self.bold == b && self.italic == it;
                                                let mut rt = RichText::new(lbl);
                                                if b {
                                                    rt = rt.strong();
                                                }
                                                if it {
                                                    rt = rt.italics();
                                                }
                                                if ui
                                                    .add_sized(
                                                        Vec2::new(ui.available_width(), 19.0),
                                                        egui::Button::selectable(selected, rt),
                                                    )
                                                    .clicked()
                                                {
                                                    self.bold = b;
                                                    self.italic = it;
                                                }
                                            }
                                        });
                                });
                            ui_theme::paint_cyber_elevation_edges(
                                ui.painter(),
                                ui_theme::snap_rect_px(style_list_resp.response.rect, ppp),
                                palette,
                                0,
                                3.0,
                            );
                        });

                        // ── Column 3: Size (numeric TextEdit + presets 8..72) ──
                        ui.vertical(|ui| {
                            ui.set_width(col_size_w);
                            ui.set_max_width(col_size_w);
                            let size_col_lbl =
                                catalog.get("editbox-font-col-size").unwrap_or("Size:");
                            let size_lbl_resp = ui.label(size_col_lbl);
                            let size_resp = ui.add_sized(
                                Vec2::new(col_size_w, 22.0),
                                TextEdit::singleline(&mut self.size_buf)
                                    .id_salt("editbox_font_size")
                                    .desired_width(col_size_w - 6.0),
                            );
                            let size_resp = size_resp.labelled_by(size_lbl_resp.id);
                            if a11y_enabled {
                                a11y::set_label_and_value(
                                    ui.ctx(),
                                    size_resp.id,
                                    size_col_lbl,
                                    &self.size_buf,
                                );
                            }
                            if size_resp.changed()
                                && let Ok(parsed) = self.size_buf.trim().parse::<f64>()
                                && parsed.is_finite()
                                && parsed > 0.0
                                && parsed <= 999.0
                            {
                                self.font_size = parsed;
                            }
                            if size_resp.lost_focus() {
                                format_font_size_into(self.font_size, &mut self.size_buf);
                            }
                            let size_list_resp = ui_theme::cyber_well_frame(palette)
                                .inner_margin(egui::Margin::same(3))
                                .show(ui, |ui| {
                                    ui.set_width(col_size_w - 6.0);
                                    ui.spacing_mut().item_spacing.y = 1.0;
                                    let mut num_buf = String::with_capacity(8);
                                    ScrollArea::vertical()
                                        .id_salt(("editbox_font_size_scroll", self.open_gen))
                                        .max_height(120.0)
                                        .auto_shrink([false, false])
                                        .show(ui, |ui| {
                                            for &preset in FONT_SIZE_PRESETS {
                                                num_buf.clear();
                                                let _ = write!(num_buf, "{preset}");
                                                let selected = (self.font_size - f64::from(preset))
                                                    .abs()
                                                    < 1e-4;
                                                if ui
                                                    .add_sized(
                                                        Vec2::new(ui.available_width(), 18.0),
                                                        egui::Button::selectable(
                                                            selected,
                                                            num_buf.as_str(),
                                                        ),
                                                    )
                                                    .clicked()
                                                {
                                                    self.font_size = f64::from(preset);
                                                    format_font_size_into(
                                                        self.font_size,
                                                        &mut self.size_buf,
                                                    );
                                                }
                                            }
                                        });
                                });
                            ui_theme::paint_cyber_elevation_edges(
                                ui.painter(),
                                ui_theme::snap_rect_px(size_list_resp.response.rect, ppp),
                                palette,
                                0,
                                3.0,
                            );
                        });
                    });

                    // Bottom Row: Effects (left) + Sample & Script (right)
                    ui.horizontal_top(|ui| {
                        let left_w = 148.0;
                        let right_w = content_w - left_w - 8.0;

                        // Effects group
                        crate::cyber_group_card(
                            ui,
                            palette,
                            catalog
                                .get("editbox-font-effects-group")
                                .unwrap_or("Effects"),
                            left_w - 18.0,
                            |ui| {
                                ui.vertical(|ui| {
                                    ui.set_width(left_w - 18.0);
                                    ui.set_max_width(left_w - 18.0);
                                    ui.set_min_height(72.0);
                                    ui.checkbox(
                                        &mut self.strikeout,
                                        catalog
                                            .get("editbox-font-strikeout")
                                            .unwrap_or("Strikeout"),
                                    );
                                    ui.checkbox(
                                        &mut self.underline,
                                        catalog
                                            .get("editbox-font-underline")
                                            .unwrap_or("Underline"),
                                    );
                                });
                            },
                        );

                        // Sample + Script
                        ui.vertical(|ui| {
                            ui.set_width(right_w);
                            ui.set_max_width(right_w);
                            crate::cyber_group_card(
                                ui,
                                palette,
                                catalog.get("editbox-font-sample-group").unwrap_or("Sample"),
                                right_w - 18.0,
                                |ui| {
                                    ui.set_width(right_w - 18.0);
                                    ui.set_max_width(right_w - 18.0);
                                    let (sample_rect, _) = ui.allocate_exact_size(
                                        Vec2::new(right_w - 20.0, 52.0),
                                        egui::Sense::hover(),
                                    );
                                    let snapped_sample = ui_theme::snap_rect_px(sample_rect, ppp);
                                    ui.painter().rect_filled(snapped_sample, 2.0, input_bg);
                                    ui_theme::paint_cyber_elevation_edges(
                                        ui.painter(),
                                        snapped_sample,
                                        palette,
                                        0,
                                        2.0,
                                    );
                                    ui.painter().rect_stroke(
                                        snapped_sample,
                                        2.0,
                                        Stroke::new(1.0, border_col),
                                        egui::StrokeKind::Inside,
                                    );
                                    #[allow(clippy::cast_possible_truncation)]
                                    let preview_sz = (self.font_size as f32).clamp(10.0, 42.0);
                                    let preview_fam = ui_theme::ensure_preview_font_family(
                                        ui.ctx(),
                                        &self.font_name,
                                        dark_mode,
                                    );
                                    let mut rt =
                                        RichText::new("AaBbYyZz").size(preview_sz).color(text_col);
                                    if let Some(fam) = preview_fam {
                                        rt = rt.family(fam);
                                    }
                                    if self.bold {
                                        rt = rt.strong();
                                    }
                                    if self.italic {
                                        rt = rt.italics();
                                    }
                                    if self.underline {
                                        rt = rt.underline();
                                    }
                                    if self.strikeout {
                                        rt = rt.strikethrough();
                                    }
                                    let mut child = ui.new_child(
                                        egui::UiBuilder::new()
                                            .max_rect(sample_rect.shrink2(Vec2::new(6.0, 2.0))),
                                    );
                                    child.set_clip_rect(sample_rect.shrink(1.0));
                                    child.centered_and_justified(|ui| {
                                        ui.label(rt);
                                    });
                                },
                            );

                            ui.add_space(4.0);
                            ui.label(catalog.get("editbox-font-script-lbl").unwrap_or("Script:"));
                            egui::ComboBox::from_id_salt((
                                "editbox_font_script_combo",
                                self.open_gen,
                            ))
                            .width(right_w - 4.0)
                            .selected_text(self.script_label_buf.as_str())
                            .show_ui(ui, |ui| {
                                for &(code, label) in FONT_SCRIPT_PRESETS {
                                    if ui.selectable_label(self.encoding == code, label).clicked() {
                                        self.encoding = code;
                                        self.script_label_for = None;
                                    }
                                }
                            });
                        });
                    });

                    // Footer: [OK] [Cancel]
                    let ok_lbl = catalog.get("btn-ok").unwrap_or("OK");
                    let cancel_lbl = catalog.get("btn-cancel").unwrap_or("Cancel");
                    let clicked = ui_theme::dialog_footer_buttons(
                        ui,
                        [(ok_lbl, true, true), (cancel_lbl, true, false)],
                    );
                    if clicked[0] {
                        accept_ok = true;
                    }
                    if clicked[1] {
                        cancel_req = true;
                    }
                });
        });

        if let Some(ref inner) = win_resp {
            self.last_dlg_rect = Some(inner.response.rect);
        }

        if !win_open {
            cancel_req = true;
        }
        if !external_help_open && !popup_was_open {
            let (esc, ent) = ctx.input(|i| (i.key_pressed(Key::Escape), i.key_pressed(Key::Enter)));
            if esc {
                cancel_req = true;
            } else if ent && !cancel_req {
                accept_ok = true;
            }
        }

        if cancel_req {
            self.close();
            return FontDialogOutcome::Cancelled;
        }

        if accept_ok {
            let doc_slot = self.doc_slot;
            let _ = doc.flush_amend();
            let base_text = doc.effective_event_text(line_idx).unwrap_or(current_text);
            let applied = self.build_applied_edit(base_text, self.selection, styles);
            self.close();
            if let Some((new_text, selection)) = applied {
                if new_text != base_text {
                    let cmd = EditCommand::ModifyEventText {
                        index: line_idx,
                        before: base_text.to_owned(),
                        after: new_text.clone(),
                    };
                    let _ = doc.commit("font", cmd, CommitType::TEXT);
                }
                return FontDialogOutcome::Applied {
                    line_idx,
                    doc_slot,
                    new_text,
                    selection,
                };
            }
            return FontDialogOutcome::Cancelled;
        }

        FontDialogOutcome::None
    }
}
