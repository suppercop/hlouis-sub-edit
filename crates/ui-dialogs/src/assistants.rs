//! Dedicated Find, Replace, Resample Resolution, Styling Assistant, and Translation Assistant
//! dialog views matching Aegisub 3.5.1 layouts cleanly inside `ui-dialogs`.

use crate::hud::{cyber_card_tight, cyber_well};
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
use ui_theme::{eval_popup_open_spring, paint_cyber_elevation_edges, rgba, snap_rect_px};

/// Zero-allocation steady-state galley cache for `ComboBox::selected_text`.
#[derive(Debug, Clone, Default)]
pub(crate) struct CachedComboLabel {
    text: String,
    font_id: egui::FontId,
    color: egui::Color32,
    ppp_bits: u32,
    galley: Option<std::sync::Arc<egui::Galley>>,
}

impl CachedComboLabel {
    pub(crate) fn widget_text(&mut self, ui: &Ui, text: &str) -> egui::WidgetText {
        let font_id = egui::TextStyle::Button.resolve(ui.style());
        let color = ui.visuals().text_color();
        let ppp_bits = ui.ctx().pixels_per_point().to_bits();
        if self.text != text
            || self.font_id != font_id
            || self.color != color
            || self.ppp_bits != ppp_bits
            || self.galley.is_none()
        {
            self.text.clear();
            self.text.push_str(text);
            self.font_id = font_id.clone();
            self.color = color;
            self.ppp_bits = ppp_bits;
            self.galley = Some(
                ui.painter()
                    .layout_no_wrap(self.text.clone(), font_id, color),
            );
        }
        if let Some(ref g) = self.galley {
            egui::WidgetText::Galley(std::sync::Arc::clone(g))
        } else {
            egui::WidgetText::from(text)
        }
    }
}

/// Evidence or an explicit user choice for original display geometry, not the `PlayRes` grid.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum OriginalDisplaySource {
    #[default]
    Header,
    LinkedVideo(u32, u32),
    AwaitingChoice,
    UsePlayRes,
    Entered(u32, u32),
}

impl OriginalDisplaySource {
    /// Returns only a choice made by the user, never a previously linked video's cached size.
    #[must_use]
    pub const fn explicit_choice(self, play: (u32, u32)) -> Option<(u32, u32)> {
        match self {
            Self::UsePlayRes => Some(play),
            Self::Entered(w, h) if w > 0 && h > 0 && w <= 16_384 && h <= 16_384 => Some((w, h)),
            _ => None,
        }
    }

    /// Whether the editor needs an explicit source geometry choice.
    #[must_use]
    pub const fn needs_controls(self) -> bool {
        matches!(
            self,
            Self::AwaitingChoice | Self::UsePlayRes | Self::Entered(..)
        )
    }
}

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
    /// Set only on an ambiguous video mismatch. Never persist or preselect an answer.
    pub needs_aspect_choice: bool,
    pub original_display_source: OriginalDisplaySource,
    /// Document that supplied or received this transient geometry choice.
    pub source_doc_instance: Option<u64>,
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
            needs_aspect_choice: false,
            original_display_source: OriginalDisplaySource::Header,
            source_doc_instance: None,
            manual_ar: false,
            symmetrical: true,
        }
    }
}

impl ResampleExtraState {
    /// A legacy/linked source is already known; otherwise require a deliberate valid choice.
    #[must_use]
    pub const fn can_apply_source_geometry(&self) -> bool {
        !self.original_display_source.needs_controls()
            || self
                .original_display_source
                .explicit_choice((self.script_width, self.script_height))
                .is_some()
    }

    /// Resets transient source-override / manual-AR edits back to the given script metadata.
    pub fn reset_from_script(
        &mut self,
        script_width: u32,
        script_height: u32,
        script_ycbcr_matrix: &str,
        resample: &mut dialogs_model::ResampleDialog,
    ) {
        let sw = script_width.max(1);
        let sh = script_height.max(1);
        let ycbcr = if script_ycbcr_matrix.trim().is_empty() {
            "None"
        } else {
            script_ycbcr_matrix
        };
        self.script_width = sw;
        self.script_height = sh;
        ycbcr.clone_into(&mut self.script_ycbcr_matrix);
        self.source_x = sw;
        self.source_y = sh;
        self.source_override_active = false;
        ycbcr.clone_into(&mut self.source_ycbcr_matrix);
        self.needs_aspect_choice = false;
        self.original_display_source = OriginalDisplaySource::Header;
        self.source_doc_instance = None;
        self.manual_ar = false;

        resample.dest_x = sw;
        resample.dest_y = sh;
        resample.source_override = None;
        resample.margin_left = 0;
        resample.margin_right = 0;
        resample.margin_top = 0;
        resample.margin_bottom = 0;
    }
}

/// Live UI state for `Subtitle -> Styling Assistant...`.
#[derive(Debug, Clone)]
pub struct StylingAssistantState {
    pub line_index: usize,
    pub total_lines: usize,
    pub current_line_text: String,
    pub current_style: String,
    pub available_styles: Vec<String>,
    pub set_style_buf: String,
    pub seek_to_line: bool,
    pub request_focus: bool,
    pub error_message: Option<String>,
    counter_key: Option<(usize, usize, i18n_catalog::Locale)>,
    counter_buf: String,
    hint_buf: String,
}

impl PartialEq for StylingAssistantState {
    fn eq(&self, other: &Self) -> bool {
        self.line_index == other.line_index
            && self.total_lines == other.total_lines
            && self.current_line_text == other.current_line_text
            && self.current_style == other.current_style
            && self.available_styles == other.available_styles
            && self.set_style_buf == other.set_style_buf
            && self.seek_to_line == other.seek_to_line
            && self.request_focus == other.request_focus
            && self.error_message == other.error_message
    }
}

impl Eq for StylingAssistantState {}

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
            error_message: None,
            counter_key: None,
            counter_buf: String::with_capacity(16),
            hint_buf: String::with_capacity(32),
        }
    }
}

/// Live UI state for `Subtitle -> Translation Assistant...`.
#[derive(Debug, Clone)]
pub struct TranslationAssistantState {
    pub line_index: usize,
    pub total_lines: usize,
    pub block_index: usize,
    pub original_text: String,
    pub leading_tags: String,
    pub plain_original: String,
    pub translation_buf: String,
    pub enable_preview: bool,
    pub skip_whitespace: bool,
    pub request_focus: bool,
    counter_key: Option<(usize, usize, i18n_catalog::Locale)>,
    counter_buf: String,
    orig_job_cache: Option<(String, u32, Color32, Color32, LayoutJob)>,
}

impl PartialEq for TranslationAssistantState {
    fn eq(&self, other: &Self) -> bool {
        self.line_index == other.line_index
            && self.total_lines == other.total_lines
            && self.block_index == other.block_index
            && self.original_text == other.original_text
            && self.leading_tags == other.leading_tags
            && self.plain_original == other.plain_original
            && self.translation_buf == other.translation_buf
            && self.enable_preview == other.enable_preview
            && self.skip_whitespace == other.skip_whitespace
            && self.request_focus == other.request_focus
    }
}

impl Eq for TranslationAssistantState {}

impl Default for TranslationAssistantState {
    fn default() -> Self {
        Self {
            line_index: 0,
            total_lines: 1,
            block_index: 0,
            original_text: String::new(),
            leading_tags: String::new(),
            plain_original: String::new(),
            translation_buf: String::new(),
            enable_preview: true,
            skip_whitespace: true,
            request_focus: false,
            counter_key: None,
            counter_buf: String::with_capacity(24),
            orig_job_cache: None,
        }
    }
}

impl TranslationAssistantState {
    /// Loads a subtitle line's `original_text` into the Translation Assistant, automatically
    /// advancing to the first (or last when `from_end == true`) non-whitespace segment when
    /// `self.skip_whitespace == true`.
    pub fn load_line_text_oriented(
        &mut self,
        line_index: usize,
        total_lines: usize,
        original_text: &str,
        from_end: bool,
    ) {
        self.line_index = line_index;
        self.total_lines = total_lines;
        original_text.clone_into(&mut self.original_text);
        self.translation_buf.clear();

        let segments = split_translation_segments(&self.original_text);
        let picked_idx = if self.skip_whitespace {
            if from_end {
                segments
                    .iter()
                    .rposition(|&(_, body)| !body.trim().is_empty())
                    .unwrap_or_else(|| segments.len().saturating_sub(1))
            } else {
                segments
                    .iter()
                    .position(|&(_, body)| !body.trim().is_empty())
                    .unwrap_or(0)
            }
        } else if from_end {
            segments.len().saturating_sub(1)
        } else {
            0
        };
        let (lead, body) = segments.get(picked_idx).copied().unwrap_or(("", ""));
        self.block_index = picked_idx;
        lead.clone_into(&mut self.leading_tags);
        body.clone_into(&mut self.plain_original);
    }

    /// Loads a subtitle line's `original_text` into the Translation Assistant, automatically
    /// advancing to the first non-whitespace segment when `self.skip_whitespace == true`.
    pub fn load_line_text(&mut self, line_index: usize, total_lines: usize, original_text: &str) {
        self.load_line_text_oriented(line_index, total_lines, original_text, false);
    }

    /// Replaces the text segment at `self.block_index` in `raw_text` with `replacement` while
    /// preserving all `{...}` override, karaoke, and comment blocks and updating
    /// `self.original_text`.
    #[must_use]
    pub fn apply_segment_translation(&mut self, raw_text: &str, replacement: &str) -> String {
        let updated = replace_translation_segment(raw_text, self.block_index, replacement);
        updated.clone_into(&mut self.original_text);
        updated
    }

    /// Advances (`forward == true`) or rewinds (`forward == false`) to the next segment within
    /// `self.original_text`, skipping whitespace-only segments when `self.skip_whitespace == true`.
    /// Returns `true` if another segment in the current line was selected, or `false` when at the
    /// line boundary so the caller should step to the adjacent subtitle line.
    pub fn step_segment(&mut self, forward: bool) -> bool {
        let segments = split_translation_segments(&self.original_text);
        let Some(next_idx) = dialogs_model::next_translatable_index(
            segments.len(),
            self.block_index,
            forward,
            self.skip_whitespace,
            |i| segments.get(i).map(|&(_, body)| body),
        ) else {
            return false;
        };
        let (lead, body) = segments[next_idx];
        self.block_index = next_idx;
        lead.clone_into(&mut self.leading_tags);
        body.clone_into(&mut self.plain_original);
        self.translation_buf.clear();
        self.request_focus = true;
        true
    }

    /// Returns `true` when `raw_line` should be skipped during line stepping (`skip_whitespace`
    /// is enabled and there is no non-whitespace text outside `{...}` override blocks).
    #[inline]
    #[must_use]
    pub fn should_skip_line(&self, raw_line: &str) -> bool {
        self.skip_whitespace && dialogs_model::is_whitespace_only_outside_tags(raw_line)
    }

    /// Finds the next (`forward == true`) or previous (`forward == false`) translatable line
    /// index in `0..total_lines`, skipping whitespace-only / tag-only lines when
    /// `self.skip_whitespace == true`.
    pub fn next_translatable_line<'a, F>(
        &self,
        total_lines: usize,
        current_line: usize,
        forward: bool,
        line_text_at: F,
    ) -> Option<usize>
    where
        F: FnMut(usize) -> Option<&'a str>,
    {
        dialogs_model::next_translatable_index(
            total_lines,
            current_line,
            forward,
            self.skip_whitespace,
            line_text_at,
        )
    }
}

fn paint_combo_arrow_cell(
    ui: &Ui,
    arrow_rect: egui::Rect,
    hovered_or_open: bool,
    sep_col: Color32,
    hover_fill: Color32,
    text_col: Color32,
) {
    if !ui.is_rect_visible(arrow_rect) {
        return;
    }
    let sep_x = arrow_rect.left();
    ui.painter().line_segment(
        [
            egui::pos2(sep_x, arrow_rect.top() + 3.0),
            egui::pos2(sep_x, arrow_rect.bottom() - 3.0),
        ],
        egui::Stroke::new(1.0, sep_col),
    );
    if hovered_or_open {
        ui.painter().rect_filled(
            arrow_rect.shrink2(Vec2::new(1.0, 1.0)),
            egui::CornerRadius::same(1),
            hover_fill,
        );
    }
    let c = arrow_rect.center();
    let stroke = egui::Stroke::new(1.3, text_col);
    ui.painter().line_segment(
        [egui::pos2(c.x - 4.0, c.y - 1.5), egui::pos2(c.x, c.y + 2.5)],
        stroke,
    );
    ui.painter().line_segment(
        [egui::pos2(c.x, c.y + 2.5), egui::pos2(c.x + 4.0, c.y - 1.5)],
        stroke,
    );
}

fn show_history_combo_popup(
    arrow_resp: &egui::Response,
    popup_id: egui::Id,
    popup_t: f32,
    total_w: f32,
    text: &mut String,
    history: &[String],
    empty_lbl: &str,
) {
    egui::Popup::menu(arrow_resp)
        .id(popup_id)
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .show(|ui| {
            if popup_t < 0.999 {
                ui.multiply_opacity(0.65 + 0.35 * popup_t);
            }
            ui.set_min_width(total_w);
            if history.is_empty() {
                ui.label(empty_lbl);
            } else {
                for entry in history {
                    if ui.selectable_label(*text == *entry, entry).clicked() {
                        entry.clone_into(text);
                        ui.close();
                    }
                }
            }
        });
}

fn unified_history_combo(
    ui: &mut Ui,
    id_salt: &str,
    text: &mut String,
    history: &[String],
    empty_lbl: &str,
    total_w: f32,
) -> egui::Response {
    let combo_h = 23.0_f32;
    let arrow_w = 22.0_f32;
    let edit_w = (total_w - arrow_w - 8.0).max(60.0);
    let popup_id = ui.make_persistent_id(("find_combo_popup", id_salt));
    let popup_open = egui::Popup::is_id_open(ui.ctx(), popup_id);

    let focus_id = ui.make_persistent_id(("find_combo_focus", id_salt));
    let has_focus = ui.ctx().memory(|m| m.focused() == Some(focus_id));
    let (
        extreme_bg_color,
        hyperlink_color,
        inactive_stroke_col,
        noninteractive_stroke_col,
        hovered_weak_fill,
        text_col,
    ) = {
        let visuals = ui.visuals();
        (
            visuals.extreme_bg_color,
            visuals.hyperlink_color,
            visuals.widgets.inactive.bg_stroke.color,
            visuals.widgets.noninteractive.bg_stroke.color,
            visuals.widgets.hovered.weak_bg_fill,
            visuals.text_color(),
        )
    };
    let border_col = if has_focus || popup_open {
        hyperlink_color
    } else {
        inactive_stroke_col
    };

    let mut te_resp_opt: Option<egui::Response> = None;
    let mut arrow_resp_opt: Option<egui::Response> = None;

    let resp = egui::Frame::NONE
        .fill(extreme_bg_color)
        .stroke(egui::Stroke::new(1.0, border_col))
        .corner_radius(egui::CornerRadius::same(2))
        .inner_margin(egui::Margin::ZERO)
        .show(ui, |ui| {
            ui.set_min_size(Vec2::new(total_w, combo_h));
            ui.set_max_size(Vec2::new(total_w, combo_h));
            ui.spacing_mut().item_spacing.x = 0.0;
            ui.horizontal(|ui| {
                egui::Frame::NONE
                    .inner_margin(egui::Margin::symmetric(4, 3))
                    .show(ui, |ui| {
                        let resp = ui.add_sized(
                            Vec2::new(edit_w, combo_h - 6.0),
                            TextEdit::singleline(text)
                                .id(focus_id)
                                .clip_text(true)
                                .desired_width(edit_w)
                                .frame(egui::Frame::NONE),
                        );
                        te_resp_opt = Some(resp);
                    });

                let (arrow_rect, arrow_resp) =
                    ui.allocate_exact_size(Vec2::new(arrow_w, combo_h), egui::Sense::click());
                paint_combo_arrow_cell(
                    ui,
                    arrow_rect,
                    arrow_resp.hovered() || popup_open,
                    noninteractive_stroke_col,
                    hovered_weak_fill,
                    text_col,
                );
                arrow_resp_opt = Some(arrow_resp);
            });
        });

    let popup_t = eval_popup_open_spring(ui.ctx(), popup_id, popup_open);
    if !(has_focus || popup_open) {
        let ppp = ui.ctx().pixels_per_point();
        let r = snap_rect_px(resp.response.rect, ppp);
        ui.painter().line_segment(
            [
                egui::pos2(r.min.x + 2.0, r.min.y + 1.0),
                egui::pos2(r.max.x - 2.0, r.min.y + 1.0),
            ],
            egui::Stroke::new(1.0 / ppp.clamp(0.5, 16.0), Color32::from_black_alpha(32)),
        );
    }

    if let Some(arrow_resp) = arrow_resp_opt {
        show_history_combo_popup(
            &arrow_resp,
            popup_id,
            popup_t,
            total_w,
            text,
            history,
            empty_lbl,
        );
    }

    te_resp_opt.unwrap_or_else(|| ui.label(""))
}

#[allow(clippy::too_many_lines)]
pub(crate) fn show_find_or_replace_dialog(
    ui: &mut Ui,
    host: &mut DialogHostState,
    palette: &Palette,
    catalog: &Catalog,
    is_replace: bool,
) -> Option<DialogAction> {
    const DLG_CONTENT_W: f32 = 452.0;
    const TOP_LBL_W: f32 = 88.0;
    const TOP_COMBO_W: f32 = 242.0;
    const TOP_LEFT_GAP: f32 = 6.0;
    const TOP_COL_W: f32 = TOP_LBL_W + TOP_LEFT_GAP + TOP_COMBO_W;
    const TOP_COL_GAP: f32 = 8.0;
    const TOP_BTN_W: f32 = 104.0;
    const TOP_BTN_H: f32 = 24.0;
    const BOT_LEFT_W: f32 = 242.0;
    const BOT_GAP_W: f32 = 8.0;
    const BOT_RIGHT_W: f32 = DLG_CONTENT_W - BOT_LEFT_W - BOT_GAP_W;

    let mut out = None;
    let d = &mut host.models.find_replace;
    let active_dlg = if is_replace {
        ActiveDialog::FindReplace
    } else {
        ActiveDialog::Find
    };
    let valid = d.validate().is_ok();
    let empty_lbl = catalog.get("dlg-find-no-history").unwrap_or("(empty)");

    ui.set_min_width(DLG_CONTENT_W);
    ui.set_max_width(DLG_CONTENT_W);

    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        ui.vertical(|ui| {
            ui.set_width(TOP_COL_W);
            ui.set_max_width(TOP_COL_W);

            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = TOP_LEFT_GAP;
                ui.add_sized(
                    Vec2::new(TOP_LBL_W, 23.0),
                    egui::Label::new(catalog.get("dlg-find-what-colon").unwrap_or("Find what:")),
                );
                let resp = unified_history_combo(
                    ui,
                    if is_replace {
                        "replace_find_hist"
                    } else {
                        "find_only_hist"
                    },
                    &mut d.query,
                    &d.search_history,
                    empty_lbl,
                    TOP_COMBO_W,
                );
                if resp.changed() {
                    host.find_status_msg = None;
                }
                focus_first_on_open(ui, active_dlg, &resp);
            });

            if is_replace {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = TOP_LEFT_GAP;
                    ui.add_sized(
                        Vec2::new(TOP_LBL_W, 23.0),
                        egui::Label::new(
                            catalog
                                .get("dlg-find-replace-with-colon")
                                .unwrap_or("Replace with:"),
                        ),
                    );
                    if unified_history_combo(
                        ui,
                        "replace_with_hist",
                        &mut d.replacement,
                        &d.replace_history,
                        empty_lbl,
                        TOP_COMBO_W,
                    )
                    .changed()
                    {
                        host.find_status_msg = None;
                    }
                });
            }

            ui.add_space(4.0);
            let mut flags_changed = false;
            flags_changed |= ui
                .checkbox(
                    &mut d.case_sensitive,
                    catalog.get("dlg-find-match-case").unwrap_or("Match case"),
                )
                .changed();
            flags_changed |= ui
                .checkbox(
                    &mut d.use_regex,
                    catalog
                        .get("dlg-find-regex")
                        .unwrap_or("Use regular expressions"),
                )
                .changed();
            flags_changed |= ui
                .checkbox(
                    &mut host.find_skip_comments,
                    catalog
                        .get("dlg-find-skip-comments")
                        .unwrap_or("Skip Comments"),
                )
                .changed();
            flags_changed |= ui
                .checkbox(
                    &mut d.skip_tags,
                    catalog
                        .get("dlg-find-skip-tags")
                        .unwrap_or("Skip Override Tags"),
                )
                .changed();
            if flags_changed {
                host.find_status_msg = None;
            }
        });

        ui.add_space(TOP_COL_GAP);
        ui.vertical(|ui| {
            ui.set_width(TOP_BTN_W);
            ui.set_max_width(TOP_BTN_W);
            let btn_size = Vec2::new(TOP_BTN_W, TOP_BTN_H);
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
                    .unwrap_or("Replace Next");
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

    ui.add_space(5.0);
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        ui.allocate_ui_with_layout(
            Vec2::new(BOT_LEFT_W, 0.0),
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                ui.set_max_width(BOT_LEFT_W);
                cyber_card_tight(
                    ui,
                    palette,
                    catalog.get("dlg-find-in-field").unwrap_or("In Field"),
                    |ui| {
                        ui.set_min_width((BOT_LEFT_W - 16.0).max(100.0));
                        ui.set_max_width((BOT_LEFT_W - 16.0).max(100.0));
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = 5.0;
                            let mut scope_changed = false;
                            scope_changed |= ui
                                .radio_value(
                                    &mut d.field,
                                    DialogFieldKind::Text,
                                    catalog.get("dlg-field-text").unwrap_or("Text"),
                                )
                                .changed();
                            scope_changed |= ui
                                .radio_value(
                                    &mut d.field,
                                    DialogFieldKind::Style,
                                    catalog.get("dlg-field-style").unwrap_or("Style"),
                                )
                                .changed();
                            scope_changed |= ui
                                .radio_value(
                                    &mut d.field,
                                    DialogFieldKind::Actor,
                                    catalog.get("dlg-field-actor").unwrap_or("Actor"),
                                )
                                .changed();
                            scope_changed |= ui
                                .radio_value(
                                    &mut d.field,
                                    DialogFieldKind::Effect,
                                    catalog.get("dlg-field-effect").unwrap_or("Effect"),
                                )
                                .changed();
                            if scope_changed {
                                host.find_status_msg = None;
                            }
                        });
                    },
                );
            },
        );
        ui.add_space(BOT_GAP_W);
        ui.allocate_ui_with_layout(
            Vec2::new(BOT_RIGHT_W, 0.0),
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                ui.set_max_width(BOT_RIGHT_W);
                cyber_card_tight(
                    ui,
                    palette,
                    catalog.get("dlg-find-limit-to").unwrap_or("Limit to"),
                    |ui| {
                        ui.set_min_width((BOT_RIGHT_W - 16.0).max(100.0));
                        ui.set_max_width((BOT_RIGHT_W - 16.0).max(100.0));
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = 5.0;
                            let mut limit_changed = false;
                            limit_changed |= ui
                                .radio_value(
                                    &mut d.selected_only,
                                    false,
                                    catalog.get("dlg-find-all-rows").unwrap_or("All rows"),
                                )
                                .changed();
                            limit_changed |= ui
                                .radio_value(
                                    &mut d.selected_only,
                                    true,
                                    catalog
                                        .get("dlg-find-selected-rows")
                                        .unwrap_or("Selected rows"),
                                )
                                .changed();
                            if limit_changed {
                                host.find_status_msg = None;
                            }
                        });
                    },
                );
            },
        );
    });

    if !d.query.is_empty()
        && let Err(err) = d.validate()
    {
        let err_text = match err {
            dialogs_model::ValidationError::InvalidRegex => catalog
                .get("dlg-find-invalid-regex")
                .unwrap_or("Invalid regular expression.")
                .to_owned(),
            other => other.to_string(),
        };
        ui.add_space(3.0);
        ui.add(egui::Label::new(RichText::new(err_text).color(rgba(palette.error))).wrap());
    } else if let Some(ref msg) = host.find_status_msg {
        ui.add_space(3.0);
        ui.add(egui::Label::new(RichText::new(msg).color(rgba(palette.text_secondary))).wrap());
    }

    out
}

fn show_original_display_choice(ui: &mut Ui, re: &mut ResampleExtraState, catalog: &Catalog) {
    if !re.original_display_source.needs_controls() {
        return;
    }
    ui.label(
        catalog
            .get("dlg-resample-unknown-source-geometry")
            .unwrap_or("No LayoutRes or confirmed original video. Confirm PlayRes or enter the original display size."),
    );
    ui.horizontal_wrapped(|ui| {
        let use_play = "dlg-resample-use-playres-as-layout";
        if ui
            .radio(
                re.original_display_source == OriginalDisplaySource::UsePlayRes,
                catalog
                    .get(use_play)
                    .unwrap_or("Use PlayRes as original size"),
            )
            .clicked()
        {
            re.original_display_source = OriginalDisplaySource::UsePlayRes;
        }
        ui.label(format!("{} x {}", re.script_width, re.script_height));
        let manual = "dlg-resample-enter-original-size";
        let is_manual = matches!(
            re.original_display_source,
            OriginalDisplaySource::Entered(..)
        );
        if ui
            .radio(
                is_manual,
                catalog.get(manual).unwrap_or("Enter original size"),
            )
            .clicked()
            && !is_manual
        {
            re.original_display_source = OriginalDisplaySource::Entered(0, 0);
        }
    });
    if let OriginalDisplaySource::Entered(w, h) = &mut re.original_display_source {
        ui.horizontal(|ui| {
            let width_label = "dlg-resample-original-width";
            let height_label = "dlg-resample-original-height";
            let width = ui.add(egui::DragValue::new(w).range(0..=16_384));
            width.widget_info(|| {
                labeled_drag_info(
                    ui.is_enabled(),
                    f64::from(*w),
                    catalog.get(width_label).unwrap_or("Original display width"),
                )
            });
            ui.label("x");
            let height = ui.add(egui::DragValue::new(h).range(0..=16_384));
            height.widget_info(|| {
                labeled_drag_info(
                    ui.is_enabled(),
                    f64::from(*h),
                    catalog
                        .get(height_label)
                        .unwrap_or("Original display height"),
                )
            });
        });
    }
    ui.add_space(5.0);
}

fn resample_ycbcr_label<'a>(token: &'a str, none: &'static str) -> &'a str {
    // Translate the display label, never the ASS token read or written by the model.
    if token == "None" { none } else { token }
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
    let [src_ycbcr_cache, dst_ycbcr_cache] = &mut host.resample_ycbcr_caches;
    let none = catalog.get("dlg-resample-ycbcr-none").unwrap_or("None");

    show_original_display_choice(ui, re, catalog);

    ui.columns(2, |cols| {
        cyber_card_tight(
            &mut cols[0],
            palette,
            catalog
                .get("dlg-resample-source-title")
                .unwrap_or("Source Resolution"),
            |ui| {
                ui.horizontal(|ui| {
                    let mut sx = re.source_x;
                    let mut sy = re.source_y;
                    let width_resp = ui.add(egui::DragValue::new(&mut sx).range(1..=16384));
                    let source_width_a11y = catalog
                        .get("dlg-resample-src-w-a11y")
                        .unwrap_or("Source width");
                    width_resp.widget_info(|| {
                        labeled_drag_info(ui.is_enabled(), f64::from(sx), source_width_a11y)
                    });
                    ui.label("×");
                    let height_resp = ui.add(egui::DragValue::new(&mut sy).range(1..=16384));
                    let source_height_a11y = catalog
                        .get("dlg-resample-src-h-a11y")
                        .unwrap_or("Source height");
                    height_resp.widget_info(|| {
                        labeled_drag_info(ui.is_enabled(), f64::from(sy), source_height_a11y)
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
                    let selected = src_ycbcr_cache.widget_text(ui, resample_ycbcr_label(cur, none));
                    let mut next_src: Option<&'static str> = None;
                    egui::ComboBox::from_id_salt("resample_src_ycbcr")
                        .width(96.0)
                        .selected_text(selected)
                        .show_ui(ui, |ui| {
                            for m in YCBCR_MATRICES {
                                if ui
                                    .selectable_label(cur == m, resample_ycbcr_label(m, none))
                                    .clicked()
                                {
                                    next_src = Some(m);
                                }
                            }
                        });
                    if let Some(m) = next_src {
                        re.source_ycbcr_matrix.clear();
                        re.source_ycbcr_matrix.push_str(m);
                    }
                });
            },
        );

        cyber_card_tight(
            &mut cols[1],
            palette,
            catalog
                .get("dlg-resample-dest-title")
                .unwrap_or("Destination Resolution"),
            |ui| {
                ui.horizontal(|ui| {
                    let dx = ui.add(egui::DragValue::new(&mut d.dest_x).range(1..=16384));
                    focus_first_on_open(ui, ActiveDialog::Resample, &dx);
                    let width_lbl = catalog
                        .get("dlg-resample-dst-w-a11y")
                        .unwrap_or("Destination width");
                    dx.widget_info(|| {
                        labeled_drag_info(ui.is_enabled(), f64::from(d.dest_x), width_lbl)
                    });
                    ui.label("×");
                    let dy = ui.add(egui::DragValue::new(&mut d.dest_y).range(1..=16384));
                    let height_lbl = catalog
                        .get("dlg-resample-dst-h-a11y")
                        .unwrap_or("Destination height");
                    dy.widget_info(|| {
                        labeled_drag_info(ui.is_enabled(), f64::from(d.dest_y), height_lbl)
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
                    let cur = d.ycbcr_matrix.as_deref().unwrap_or("None");
                    let selected = dst_ycbcr_cache.widget_text(ui, resample_ycbcr_label(cur, none));
                    let mut next_dst: Option<&'static str> = None;
                    egui::ComboBox::from_id_salt("resample_dst_ycbcr")
                        .width(96.0)
                        .selected_text(selected)
                        .show_ui(ui, |ui| {
                            for m in YCBCR_MATRICES {
                                if ui
                                    .selectable_label(cur == m, resample_ycbcr_label(m, none))
                                    .clicked()
                                {
                                    next_dst = Some(m);
                                }
                            }
                        });
                    if let Some(m) = next_dst {
                        d.ycbcr_matrix = Some(m.to_owned());
                    }
                    if re.video_loaded && re.video_ycbcr_matrix.is_empty() {
                        ui.label(
                            catalog
                                .get("dlg-video-matrix-unknown")
                                .unwrap_or("Video: Unknown"),
                        );
                    }
                });
            },
        );
    });

    ui.add_space(6.0);
    ui.columns(2, |cols| {
        cyber_card_tight(
            &mut cols[0],
            palette,
            catalog
                .get("dlg-resample-ar-title")
                .unwrap_or("Aspect Ratio Handling"),
            |ui| {
                for (mode, label) in [
                    (
                        ArModeKind::Stretch,
                        catalog.get("dlg-resample-ar-stretch").unwrap_or("Stretch"),
                    ),
                    (
                        ArModeKind::AddBorders,
                        catalog
                            .get("dlg-resample-ar-add")
                            .unwrap_or("Fit (add borders)"),
                    ),
                    (
                        ArModeKind::RemoveBorders,
                        catalog
                            .get("dlg-resample-ar-crop")
                            .unwrap_or("Crop (remove borders)"),
                    ),
                ] {
                    let selected = !re.needs_aspect_choice && !re.manual_ar && d.ar_mode == mode;
                    if ui.radio(selected, label).clicked() {
                        re.needs_aspect_choice = false;
                        re.manual_ar = false;
                        d.ar_mode = mode;
                    }
                }
                if ui
                    .radio(
                        re.manual_ar,
                        catalog.get("dlg-resample-ar-manual").unwrap_or("Manual"),
                    )
                    .clicked()
                {
                    re.needs_aspect_choice = false;
                    re.manual_ar = true;
                }
            },
        );

        cyber_card_tight(
            &mut cols[1],
            palette,
            catalog
                .get("dlg-resample-margin-offset")
                .unwrap_or("Margin offset"),
            |ui| {
                ui.add_enabled_ui(re.manual_ar, |ui| {
                    ui.horizontal(|ui| {
                        ui.add_space(46.0);
                        let mt = ui.add(egui::DragValue::new(&mut d.margin_top).prefix("T:"));
                        let mt_lbl = catalog
                            .get("dlg-resample-margin-t-a11y")
                            .unwrap_or("Margin Top");
                        mt.widget_info(|| {
                            labeled_drag_info(ui.is_enabled(), f64::from(d.margin_top), mt_lbl)
                        });
                        if mt.changed() && re.symmetrical {
                            d.margin_bottom = d.margin_top;
                        }
                    });
                    ui.horizontal(|ui| {
                        let ml = ui.add(egui::DragValue::new(&mut d.margin_left).prefix("L:"));
                        let left_label = catalog
                            .get("dlg-resample-margin-l-a11y")
                            .unwrap_or("Margin Left");
                        ml.widget_info(|| {
                            labeled_drag_info(ui.is_enabled(), f64::from(d.margin_left), left_label)
                        });
                        if ml.changed() && re.symmetrical {
                            d.margin_right = d.margin_left;
                        }
                        let mr = ui.add(egui::DragValue::new(&mut d.margin_right).prefix("R:"));
                        let right_label = catalog
                            .get("dlg-resample-margin-r-a11y")
                            .unwrap_or("Margin Right");
                        mr.widget_info(|| {
                            labeled_drag_info(
                                ui.is_enabled(),
                                f64::from(d.margin_right),
                                right_label,
                            )
                        });
                        if mr.changed() && re.symmetrical {
                            d.margin_left = d.margin_right;
                        }
                    });
                    ui.horizontal(|ui| {
                        ui.add_space(46.0);
                        let mb = ui.add(egui::DragValue::new(&mut d.margin_bottom).prefix("B:"));
                        let mb_lbl = catalog
                            .get("dlg-resample-margin-b-a11y")
                            .unwrap_or("Margin Bottom");
                        mb.widget_info(|| {
                            labeled_drag_info(ui.is_enabled(), f64::from(d.margin_bottom), mb_lbl)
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
            },
        );
    });

    let validation = d.validate();
    let valid = !re.needs_aspect_choice && re.can_apply_source_geometry() && validation.is_ok();
    reserved_status_slot(ui, 18.0, |ui| {
        if let Err(err) = validation {
            ui.colored_label(rgba(palette.error), err.to_string());
        } else if re.needs_aspect_choice {
            let (key, fallback) = if re.original_display_source.needs_controls() {
                (
                    "dlg-resample-choose-aspect-unverified",
                    "Choose how to handle the aspect ratio.",
                )
            } else {
                (
                    "dlg-resample-choose-aspect",
                    "Aspect ratio changed. Choose how the video was resized.",
                )
            };
            ui.label(catalog.get(key).unwrap_or(fallback));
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
    let (pre_ctrl_home, pre_ctrl_end, pre_f8, pre_f9) = if ui.is_enabled() {
        ui.input_mut(|i| {
            (
                i.consume_key(Modifiers::CTRL, Key::Home),
                i.consume_key(Modifiers::CTRL, Key::End),
                i.consume_key(Modifiers::NONE, Key::F8),
                i.consume_key(Modifiers::NONE, Key::F9),
            )
        })
    } else {
        (false, false, false, false)
    };

    cyber_card_tight(
        ui,
        palette,
        catalog.get("dlg-sa-current-line").unwrap_or("Current line"),
        |ui| {
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let ckey = (sa.line_index, sa.total_lines, catalog.locale());
                    if sa.counter_key != Some(ckey) {
                        use std::fmt::Write as _;
                        let cur_s = (sa.line_index + 1).to_string();
                        let tot_s = sa.total_lines.max(1).to_string();
                        sa.counter_buf.clear();
                        if !catalog.format_into(
                            "dlg-assistant-line-counter",
                            &[("cur", cur_s.as_str()), ("total", tot_s.as_str())],
                            &mut sa.counter_buf,
                        ) {
                            sa.counter_buf.clear();
                            let _ = write!(sa.counter_buf, "{cur_s}/{tot_s}");
                        }
                        sa.counter_key = Some(ckey);
                    }
                    ui.small(sa.counter_buf.as_str());
                });
            });
            cyber_well(ui, palette, |ui| {
                ScrollArea::vertical()
                    .id_salt("styling_assistant_cur_line")
                    .max_height(50.0)
                    .show(ui, |ui| {
                        ui.add(egui::Label::new(sa.current_line_text.as_str()).wrap());
                    });
            });
        },
    );

    ui.add_space(6.0);
    ui.columns(2, |cols| {
        cyber_card_tight(
            &mut cols[0],
            palette,
            catalog
                .get("dlg-sa-styles-available")
                .unwrap_or("Styles available"),
            |ui| {
                cyber_well(ui, palette, |ui| {
                    ScrollArea::vertical()
                        .id_salt("styling_assistant_list")
                        .max_height(182.0)
                        .show(ui, |ui| {
                            let mut clicked_idx: Option<usize> = None;
                            let mut double_clicked_idx: Option<usize> = None;
                            for (idx, st) in sa.available_styles.iter().enumerate() {
                                let is_cur = sa.set_style_buf.eq_ignore_ascii_case(st);
                                let resp = ui.selectable_label(is_cur, st.as_str());
                                if resp.clicked() {
                                    clicked_idx = Some(idx);
                                }
                                if resp.double_clicked() {
                                    double_clicked_idx = Some(idx);
                                }
                            }
                            if let Some(idx) = double_clicked_idx
                                && let Some(st) = sa.available_styles.get(idx)
                            {
                                sa.set_style_buf.clone_from(st);
                                sa.error_message = None;
                                out = Some(DialogAction::StylingSetStyle(st.clone()));
                            } else if let Some(idx) = clicked_idx
                                && let Some(st) = sa.available_styles.get(idx)
                            {
                                sa.set_style_buf.clone_from(st);
                                sa.error_message = None;
                                sa.request_focus = true;
                            }
                        });
                });
            },
        );

        cols[1].vertical(|ui| {
            cyber_card_tight(
                ui,
                palette,
                catalog.get("dlg-sa-set-style").unwrap_or("Set style"),
                |ui| {
                    let set_id = ui.make_persistent_id("sa_set_style_input");
                    let set_resp = ui.add(
                        TextEdit::singleline(&mut sa.set_style_buf)
                            .id(set_id)
                            .desired_width(ui.available_width()),
                    );
                    if set_resp.changed() {
                        sa.error_message = None;
                    }
                    focus_first_on_open(ui, ActiveDialog::StylingAssistant, &set_resp);
                    if sa.request_focus {
                        set_resp.request_focus();
                        sa.request_focus = false;
                    }
                    if let Some(err) = sa.error_message.as_deref() {
                        ui.add(
                            egui::Label::new(RichText::new(err).small().color(rgba(palette.error)))
                                .wrap(),
                        );
                    } else if let Some(matched) =
                        match_style_completion(&sa.available_styles, &sa.set_style_buf)
                        && !sa.set_style_buf.trim().is_empty()
                        && !matched.eq_ignore_ascii_case(sa.set_style_buf.trim())
                    {
                        sa.hint_buf.clear();
                        sa.hint_buf.push_str("-> ");
                        sa.hint_buf.push_str(matched);
                        ui.colored_label(rgba(palette.text_secondary), sa.hint_buf.as_str());
                    }
                },
            );

            ui.add_space(4.0);
            cyber_card_tight(
                ui,
                palette,
                catalog.get("dlg-assistant-keys").unwrap_or("Keys"),
                |ui| {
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
                },
            );

            ui.add_space(4.0);
            if ui
                .checkbox(
                    &mut sa.seek_to_line,
                    catalog
                        .get("dlg-sa-seek-video")
                        .unwrap_or("Seek video to line start time"),
                )
                .changed()
            {
                ui.ctx()
                    .memory_mut(|m| m.request_focus(ui.make_persistent_id("sa_set_style_input")));
            }

            ui.add_space(4.0);
            cyber_card_tight(
                ui,
                palette,
                catalog.get("dlg-assistant-actions").unwrap_or("Actions"),
                |ui| {
                    ui.horizontal(|ui| {
                        if ui
                            .button(
                                catalog
                                    .get("dlg-assistant-play-audio")
                                    .unwrap_or("Play Audio"),
                            )
                            .clicked()
                        {
                            ui.ctx().memory_mut(|m| {
                                m.request_focus(ui.make_persistent_id("sa_set_style_input"));
                            });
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
                            ui.ctx().memory_mut(|m| {
                                m.request_focus(ui.make_persistent_id("sa_set_style_input"));
                            });
                            out = Some(DialogAction::StylingPlayVideo);
                        }
                    });
                },
            );
        });
    });

    if ui.is_enabled() && out.is_none() {
        let sa_style_id = ui.make_persistent_id("sa_set_style_input");
        let non_text_focused = ui
            .ctx()
            .memory(|m| m.focused().is_some_and(|f| f != sa_style_id));
        let enter =
            !non_text_focused && ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter));
        let pgup = ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::PageUp));
        let pgdn = ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::PageDown));
        let text_focused = ui.ctx().memory(|m| m.has_focus(sa_style_id));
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
        } else if pre_f8 || pre_ctrl_home || home {
            out = Some(DialogAction::StylingPlayVideo);
        } else if pre_f9 || pre_ctrl_end || end {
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

/// Splits an ASS line into `(leading_override_tags, plain_text_segment)` pairs at `{...}`
/// override boundaries. Adjacent `{...}{...}` tag blocks are merged into one prefix preceding
/// the following text segment.
#[must_use]
pub fn split_translation_segments(text: &str) -> Vec<(&str, &str)> {
    if text.is_empty() {
        return vec![("", "")];
    }
    let mut segments = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let tag_start = i;
        while i < bytes.len() && bytes[i] == b'{' {
            if let Some(rel_close) = text[i + 1..].find('}') {
                i = i + 1 + rel_close + 1;
            } else {
                break;
            }
        }
        let tags = &text[tag_start..i];
        let body_start = i;
        while i < bytes.len() {
            if bytes[i] == b'{' && text[i + 1..].contains('}') {
                break;
            }
            i += 1;
        }
        let body = &text[body_start..i];
        segments.push((tags, body));
    }
    if segments.is_empty() {
        segments.push(("", ""));
    }
    segments
}

/// Replaces only segment `block_index` inside `text` with `replacement`, preserving all `{...}`
/// override, karaoke, and comment blocks verbatim.
#[must_use]
pub fn replace_translation_segment(text: &str, block_index: usize, replacement: &str) -> String {
    let segments = split_translation_segments(text);
    let idx = block_index.min(segments.len().saturating_sub(1));
    let cap = text.len().saturating_add(replacement.len());
    let mut out = String::with_capacity(cap);
    for (i, &(tags, body)) in segments.iter().enumerate() {
        out.push_str(tags);
        if i == idx {
            out.push_str(replacement);
        } else {
            out.push_str(body);
        }
    }
    out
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

    cyber_card_tight(
        ui,
        palette,
        catalog.get("dlg-ta-original").unwrap_or("Original"),
        |ui| {
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let ckey = (ta.line_index, ta.total_lines, catalog.locale());
                    if ta.counter_key != Some(ckey) {
                        use std::fmt::Write as _;
                        let cur_s = (ta.line_index + 1).to_string();
                        let tot_s = ta.total_lines.max(1).to_string();
                        ta.counter_buf.clear();
                        if !catalog.format_into(
                            "dlg-ta-current-line-fmt",
                            &[("cur", cur_s.as_str()), ("total", tot_s.as_str())],
                            &mut ta.counter_buf,
                        ) {
                            ta.counter_buf.clear();
                            let _ = write!(ta.counter_buf, "Current line: {cur_s}/{tot_s}");
                        }
                        ta.counter_key = Some(ckey);
                    }
                    ui.small(ta.counter_buf.as_str());
                });
            });
            let avail_w = (ui.available_width() - 22.0).max(80.0);
            let avail_bits = avail_w.to_bits();
            let norm_col = rgba(palette.text_primary);
            let tag_col = rgba(palette.focus_ring);
            let need_rebuild = !matches!(
                &ta.orig_job_cache,
                Some((t, w, nc, tc, _))
                    if *t == ta.original_text && *w == avail_bits && *nc == norm_col && *tc == tag_col
            );
            if need_rebuild {
                let job = build_ass_highlighted_job(&ta.original_text, avail_w, norm_col, tag_col);
                ta.orig_job_cache =
                    Some((ta.original_text.clone(), avail_bits, norm_col, tag_col, job));
            }
            let job_ref = ta
                .orig_job_cache
                .as_ref()
                .map_or_else(LayoutJob::default, |c| c.4.clone());
            cyber_well(ui, palette, |ui| {
                ScrollArea::vertical()
                    .id_salt("ta_original_scroll")
                    .max_height(74.0)
                    .show(ui, |ui| {
                        ui.add(egui::Label::new(job_ref).wrap());
                    });
            });
        },
    );

    ui.add_space(6.0);
    let tr_id = ui.make_persistent_id("ta_translation_multiline");

    // Intercept keyboard shortcuts before TextEdit::multiline consumes Enter / Shift+Enter,
    // unless a non-text button/control currently holds keyboard focus.
    // Disabled assistant widgets still have access to the viewport's raw key events.
    let (
        shift_enter,
        plain_enter,
        insert_key,
        ctrl_delete,
        pgup,
        pgdn,
        f8,
        f9,
        ctrl_home,
        ctrl_end,
    ) = if ui.is_enabled() {
        let non_text_focused = ui.ctx().memory(|m| m.focused().is_some_and(|f| f != tr_id));
        ui.input_mut(|i| {
            (
                i.consume_key(Modifiers::SHIFT, Key::Enter),
                !non_text_focused && i.consume_key(Modifiers::NONE, Key::Enter),
                i.consume_key(Modifiers::NONE, Key::Insert),
                i.consume_key(Modifiers::CTRL, Key::Delete),
                i.consume_key(Modifiers::NONE, Key::PageUp),
                i.consume_key(Modifiers::NONE, Key::PageDown),
                i.consume_key(Modifiers::NONE, Key::F8),
                i.consume_key(Modifiers::NONE, Key::F9),
                i.consume_key(Modifiers::CTRL, Key::Home),
                i.consume_key(Modifiers::CTRL, Key::End),
            )
        })
    } else {
        (
            false, false, false, false, false, false, false, false, false, false,
        )
    };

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

    cyber_card_tight(
        ui,
        palette,
        catalog.get("dlg-ta-translation").unwrap_or("Translation"),
        |ui| {
            let te_out = TextEdit::multiline(&mut ta.translation_buf)
                .id(tr_id)
                .desired_rows(4)
                .desired_width(ui.available_width())
                .show(ui);
            let ppp = ui.ctx().pixels_per_point();
            paint_cyber_elevation_edges(
                ui.painter(),
                snap_rect_px(te_out.response.rect, ppp),
                palette,
                0,
                2.0,
            );
            focus_first_on_open(ui, ActiveDialog::TranslationAssistant, &te_out.response);
            if ta.request_focus {
                te_out.response.request_focus();
                ta.request_focus = false;
            }
        },
    );

    ui.add_space(6.0);
    ui.columns(2, |cols| {
        cyber_card_tight(
            &mut cols[0],
            palette,
            catalog.get("dlg-assistant-keys").unwrap_or("Keys"),
            |ui| {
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
                if ui
                    .checkbox(
                        &mut ta.enable_preview,
                        catalog
                            .get("dlg-ta-enable-preview")
                            .unwrap_or("Enable preview"),
                    )
                    .changed()
                {
                    ui.ctx().memory_mut(|m| m.request_focus(tr_id));
                }
            },
        );

        cyber_card_tight(
            &mut cols[1],
            palette,
            catalog.get("dlg-assistant-actions").unwrap_or("Actions"),
            |ui| {
                if ui
                    .button(
                        catalog
                            .get("dlg-assistant-play-audio")
                            .unwrap_or("Play Audio"),
                    )
                    .clicked()
                {
                    ui.ctx().memory_mut(|m| m.request_focus(tr_id));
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
                    ui.ctx().memory_mut(|m| m.request_focus(tr_id));
                    out = Some(DialogAction::TranslationPlayVideo);
                }
            },
        );
    });

    if ui.is_enabled() && out.is_none() {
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
        } else if f8 || ctrl_home || home {
            out = Some(DialogAction::TranslationPlayVideo);
        } else if f9 || ctrl_end || end {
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
