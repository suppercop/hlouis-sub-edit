//! Full Aegisub 3.5.1 Style Editor UI (`egui 0.37`) backed by [`style_editor::StyleDraft`]
//! and live RGBA preview via [`crate::preview::StylePreviewTarget`].

use crate::preview::{PreviewBackdrop, StylePreviewCache, StylePreviewTarget};
use ass_core::{AssStyle, EditCommand, ScriptFile};
use egui::{
    Color32, ColorImage, CornerRadius, Id, Key, Modifiers, Popup, PopupAnchor, PopupCloseBehavior,
    Rect, RectAlign, Response, RichText, Role, ScrollArea, Sense, Shape, Stroke, StrokeKind,
    TextureHandle, TextureOptions, Ui, Vec2, Widget as _, WidgetInfo, pos2, vec2,
};
use i18n_catalog::{Catalog, Locale};
use std::borrow::Cow;
use std::fmt::Write as _;
use style_editor::{
    AssColor, BorderStyle, StyleDraft, StyleEditorError, apply_style_edit, find_style,
    insert_new_style,
};
use theme::Palette;
use ui_theme::color_picker::PICKER_SV_SIZE;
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
const PICKER_HUE_HEIGHT: f32 = 18.0;
const PICKER_GRADIENT_N: u32 = 36;
const FOOTER_RESERVE_H: f32 = 60.0;
const DEFAULT_ESTIMATED_BODY_H: f32 = 334.0;
const DEFAULT_MARGINS_ALIGN_INNER_H: f32 = 78.0;

#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingScriptCommit {
    prev_original_name: String,
    committed_name: String,
    was_new_style: bool,
}

/// Persistent UI state for the full Style Editor dialog.
#[derive(Debug)]
pub struct StyleEditorState {
    pub target: StyleEditTarget,
    pub draft: StyleDraft,
    /// `true` when editing a style not yet present in `script.styles()` (inserted on commit).
    pub is_new_style: bool,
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
    pending_commit: Option<PendingScriptCommit>,
    measured_body_h: Option<f32>,
    margins_align_inner_h: f32,
    colors_card_rect: Option<Rect>,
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
            is_new_style: false,
            font_search: String::new(),
            propagate_rename: true,
            return_to_manager,
            preview_backdrop: PreviewBackdrop::TintedCheckerboard(DEFAULT_PREVIEW_BG_RGB),
            preview_solid_rgb: DEFAULT_PREVIEW_BG_RGB,
            error_message: None,
            preview_cache: StylePreviewCache::default(),
            pending_commit: None,
            measured_body_h: None,
            margins_align_inner_h: DEFAULT_MARGINS_ALIGN_INNER_H,
            colors_card_rect: None,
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
            is_new_style: false,
            font_search: String::new(),
            propagate_rename: false,
            return_to_manager: true,
            preview_backdrop: PreviewBackdrop::TintedCheckerboard(DEFAULT_PREVIEW_BG_RGB),
            preview_solid_rgb: DEFAULT_PREVIEW_BG_RGB,
            error_message: None,
            preview_cache: StylePreviewCache::default(),
            pending_commit: None,
            measured_body_h: None,
            margins_align_inner_h: DEFAULT_MARGINS_ALIGN_INNER_H,
            colors_card_rect: None,
        }
    }

    /// Loads `style_name` from `script` (case-insensitive / `*`-stripped lookup; creates a new
    /// pending style when the requested style or `[V4+ Styles]` section is absent).
    pub fn load_from_script(
        &mut self,
        script: &ScriptFile,
        style_name: Option<&str>,
        return_to_manager: bool,
    ) {
        let req_clean = style_name
            .map(|n| n.trim_start_matches('*').trim())
            .filter(|n| !n.is_empty());

        let (style, is_new_style) = if let Some(req) = req_clean {
            if let Some(existing) = find_style(script, style_name.unwrap_or(req)) {
                (existing.clone(), false)
            } else {
                let mut s = AssStyle::default();
                s.set_name(req.to_owned());
                (s, true)
            }
        } else if let Some(first) = script.styles().next() {
            (first.clone(), false)
        } else {
            (AssStyle::default(), true)
        };

        self.target = StyleEditTarget::Script {
            original_name: style.name().to_owned(),
        };
        self.draft = StyleDraft::from_style(&style);
        self.is_new_style = is_new_style;
        self.font_search.clear();
        self.propagate_rename = true;
        self.return_to_manager = return_to_manager;
        self.error_message = None;
        self.pending_commit = None;
        self.measured_body_h = None;
        self.preview_cache.invalidate();
    }

    /// Marks the last script commit as having succeeded in the host document, updating
    /// `original_name` and clearing `is_new_style`.
    pub fn confirm_commit_succeeded(&mut self, committed_name: &str) {
        if matches!(self.target, StyleEditTarget::Script { .. }) {
            self.target = StyleEditTarget::Script {
                original_name: committed_name.to_owned(),
            };
        }
        self.is_new_style = false;
        self.pending_commit = None;
        self.error_message = None;
    }

    /// Reconciles a prior unconfirmed script commit with `script` when hosted by a caller that
    /// applies commands directly without calling [`Self::confirm_commit_succeeded`].
    fn reconcile_pending_commit(&mut self, script: &ScriptFile) {
        let Some(pending) = self.pending_commit.take() else {
            return;
        };
        if self.error_message.is_some() {
            return;
        }
        let succeeded = if pending.was_new_style {
            find_style(script, &pending.committed_name).is_some()
        } else if pending.committed_name != pending.prev_original_name {
            script.styles().any(|s| s.name() == pending.committed_name)
                && !script
                    .styles()
                    .any(|s| s.name() == pending.prev_original_name)
        } else {
            false
        };
        if succeeded {
            self.confirm_commit_succeeded(&pending.committed_name);
        }
    }

    /// Validates and builds the commit action for the current target.
    pub fn build_commit_action(&mut self, script: &ScriptFile, close: bool) -> StyleEditorAction {
        self.build_commit_action_with_catalog(script, close, None)
    }

    /// Validates and builds the commit action, localizing any validation error via `catalog`.
    pub fn build_commit_action_localized(
        &mut self,
        script: &ScriptFile,
        close: bool,
        catalog: &Catalog,
    ) -> StyleEditorAction {
        self.build_commit_action_with_catalog(script, close, Some(catalog))
    }

    fn build_commit_action_with_catalog(
        &mut self,
        script: &ScriptFile,
        close: bool,
        catalog: Option<&Catalog>,
    ) -> StyleEditorAction {
        if self.error_message.is_none() {
            self.reconcile_pending_commit(script);
        }
        match &self.target {
            StyleEditTarget::Script { original_name } => {
                let orig = original_name.clone();
                let res = if self.is_new_style {
                    insert_new_style(script, &orig, &mut self.draft, self.propagate_rename)
                } else {
                    apply_style_edit(script, &orig, &mut self.draft, self.propagate_rename)
                };
                match res {
                    Ok(command) => {
                        let updated_name = self.draft.name.clone();
                        self.error_message = None;
                        self.pending_commit = Some(PendingScriptCommit {
                            prev_original_name: orig,
                            committed_name: updated_name.clone(),
                            was_new_style: self.is_new_style,
                        });
                        StyleEditorAction::CommitScriptEdit {
                            description: format!("edit style '{updated_name}'"),
                            command,
                            updated_name,
                            close,
                        }
                    }
                    Err(err) => {
                        self.error_message = Some(format_style_editor_error(&err, catalog));
                        StyleEditorAction::None
                    }
                }
            }
            StyleEditTarget::Storage {
                catalog_name,
                index,
            } => {
                if let Err(err) = self.draft.validate_and_clamp() {
                    self.error_message = Some(format_style_editor_error(&err, catalog));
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

fn format_style_editor_error(err: &StyleEditorError, catalog: Option<&Catalog>) -> String {
    let Some(cat) = catalog else {
        return match err {
            StyleEditorError::DuplicateName(name) => format!("Style name already exists: {name}"),
            _ => err.to_string(),
        };
    };
    match err {
        StyleEditorError::DuplicateName(name) => match cat.locale() {
            Locale::Vi => format!("Tên kiểu đã tồn tại: {name}"),
            Locale::En => format!("Style name already exists: {name}"),
        },
        StyleEditorError::EmptyName => cat
            .get("dlg-style-ed-invalid-name")
            .unwrap_or(match cat.locale() {
                Locale::Vi => "Tên kiểu không được để trống hoặc chứa dấu phẩy.",
                Locale::En => "Style name cannot be empty or contain commas.",
            })
            .to_owned(),
        StyleEditorError::MissingStylesSection => match cat.locale() {
            Locale::Vi => "Kịch bản không có phần [V4+ Styles].".to_owned(),
            Locale::En => "Script has no [V4+ Styles] section.".to_owned(),
        },
        StyleEditorError::StyleNotFound(name) => match cat.locale() {
            Locale::Vi => format!("Không tìm thấy kiểu: {name}"),
            Locale::En => format!("Style not found: {name}"),
        },
    }
}

fn localized_alpha_tooltip(catalog: &Catalog) -> &'static str {
    match catalog.locale() {
        Locale::Vi => "Độ trong suốt Alpha (0 = đục, 255 = trong suốt)",
        Locale::En => "Alpha transparency (0 = opaque, 255 = transparent)",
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

#[derive(Debug, Clone, Copy)]
struct InlineColorMem {
    h: f64,
    s: f64,
    v: f64,
    last_rgb: [u8; 3],
}

#[derive(Clone, Default)]
struct InlineHexCache {
    last_rgb: [u8; 3],
    hex: String,
    initialized: bool,
}

#[derive(Clone)]
struct InlineSvCache {
    h_bits: u64,
    texture: TextureHandle,
}

fn parse_hex_rgb_flexible(input: &str) -> Option<[u8; 3]> {
    let trimmed = input.trim();
    let hex = trimmed.strip_prefix('#').unwrap_or(trimmed);
    if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
    let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
    let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
    Some([r, g, b])
}

fn contrast_for_rgb([r, g, b]: [u8; 3]) -> Color32 {
    let luma = u32::from(r) * 299 + u32::from(g) * 587 + u32::from(b) * 114;
    if luma < 128_000 {
        Color32::WHITE
    } else {
        Color32::BLACK
    }
}

fn build_inline_sv_image(h: f64) -> ColorImage {
    let width = PICKER_GRADIENT_N as usize + 1;
    let mut pixels = Vec::with_capacity(width * width);
    let inv_n = 1.0 / f64::from(PICKER_GRADIENT_N);
    for yi in 0..=PICKER_GRADIENT_N {
        let vt = 1.0 - f64::from(yi) * inv_n;
        for xi in 0..=PICKER_GRADIENT_N {
            let st = f64::from(xi) * inv_n;
            let [r, g, b] = hsv_to_srgb(h, st, vt);
            pixels.push(Color32::from_rgb(r, g, b));
        }
    }
    ColorImage::new([width, width], pixels)
}

fn build_inline_hue_image() -> ColorImage {
    let width = PICKER_GRADIENT_N as usize + 1;
    let inv_n = 1.0 / f64::from(PICKER_GRADIENT_N);
    let pixels: Vec<Color32> = (0..=PICKER_GRADIENT_N)
        .map(|i| {
            let [r, g, b] = hsv_to_srgb(f64::from(i) * inv_n, 1.0, 1.0);
            Color32::from_rgb(r, g, b)
        })
        .collect();
    ColorImage::new([width, 1], pixels)
}

fn paint_inline_picker_texture(
    ui: &Ui,
    texture: &TextureHandle,
    dims: [usize; 2],
    rect: Rect,
    corner_radius: CornerRadius,
    outline: Stroke,
) {
    let [width, height] = dims;
    #[allow(clippy::cast_precision_loss)]
    let inset = vec2(0.5 / width as f32, 0.5 / height as f32);
    let uv = Rect::from_min_max(inset.to_pos2(), pos2(1.0 - inset.x, 1.0 - inset.y));
    ui.painter().add(
        egui::epaint::RectShape::filled(rect, corner_radius, Color32::WHITE)
            .with_texture(texture.id(), uv),
    );
    ui.painter()
        .rect_stroke(rect, corner_radius, outline, StrokeKind::Inside);
}

#[allow(clippy::too_many_lines)]
fn show_style_editor_color_popup_contents(
    ui: &mut Ui,
    popup_id: Id,
    srgb: &mut [u8; 3],
    catalog: &Catalog,
) -> bool {
    let red_lbl = catalog.get("color-picker-red").unwrap_or("Red");
    let green_lbl = catalog.get("color-picker-green").unwrap_or("Green");
    let blue_lbl = catalog.get("color-picker-blue").unwrap_or("Blue");
    let hex_lbl = catalog.get("color-picker-hex").unwrap_or("Hex:");
    let sv_lbl = catalog
        .get("color-picker-sv")
        .unwrap_or("Saturation and Value");
    let hue_lbl = catalog.get("color-picker-hue").unwrap_or("Hue");

    let mut mem = ui
        .ctx()
        .data_mut(|d| d.get_temp::<InlineColorMem>(popup_id))
        .unwrap_or_else(|| {
            let (h, s, v) = srgb_to_hsv(*srgb);
            InlineColorMem {
                h,
                s,
                v,
                last_rgb: *srgb,
            }
        });
    if mem.last_rgb != *srgb {
        let (h, s, v) = srgb_to_hsv(*srgb);
        if s > 0.0 && v > 0.0 {
            mem.h = h;
        }
        mem.s = s;
        mem.v = v;
        mem.last_rgb = *srgb;
    }

    let mut changed = false;
    ui.horizontal(|ui| {
        let r_resp = egui::DragValue::new(&mut srgb[0])
            .speed(0.5)
            .prefix("R ")
            .ui(ui);
        r_resp.widget_info(|| labeled_drag_info(ui.is_enabled(), f64::from(srgb[0]), red_lbl));
        changed |= r_resp.changed();

        let g_resp = egui::DragValue::new(&mut srgb[1])
            .speed(0.5)
            .prefix("G ")
            .ui(ui);
        g_resp.widget_info(|| labeled_drag_info(ui.is_enabled(), f64::from(srgb[1]), green_lbl));
        changed |= g_resp.changed();

        let b_resp = egui::DragValue::new(&mut srgb[2])
            .speed(0.5)
            .prefix("B ")
            .ui(ui);
        b_resp.widget_info(|| labeled_drag_info(ui.is_enabled(), f64::from(srgb[2]), blue_lbl));
        changed |= b_resp.changed();
    });
    if changed {
        let (h, s, v) = srgb_to_hsv(*srgb);
        if s > 0.0 && v > 0.0 {
            mem.h = h;
        }
        mem.s = s;
        mem.v = v;
        mem.last_rgb = *srgb;
    }

    let hex_id = popup_id.with("hex_buf");
    let mut hex_cache = ui
        .ctx()
        .data_mut(|d| d.get_temp::<InlineHexCache>(hex_id))
        .unwrap_or_default();
    let hex_widget_id = popup_id.with("hex_edit");
    let hex_had_focus = ui.ctx().memory(|m| m.has_focus(hex_widget_id));
    if !hex_cache.initialized || (!hex_had_focus && hex_cache.last_rgb != *srgb) {
        hex_cache.hex.clear();
        let _ = write!(
            &mut hex_cache.hex,
            "#{:02X}{:02X}{:02X}",
            srgb[0], srgb[1], srgb[2]
        );
        hex_cache.last_rgb = *srgb;
        hex_cache.initialized = true;
    }
    let enter_pressed = ui.input(|i| i.key_pressed(Key::Enter));
    ui.horizontal(|ui| {
        let lbl = ui.label(hex_lbl);
        let resp = ui
            .add(
                egui::TextEdit::singleline(&mut hex_cache.hex)
                    .id(hex_widget_id)
                    .desired_width(84.0),
            )
            .labelled_by(lbl.id);
        let submit_trigger = resp.changed()
            || resp.lost_focus()
            || ((resp.has_focus() || hex_had_focus) && enter_pressed);
        if submit_trigger {
            if let Some(parsed) = parse_hex_rgb_flexible(&hex_cache.hex) {
                if parsed != *srgb {
                    *srgb = parsed;
                    let (h, s, v) = srgb_to_hsv(*srgb);
                    if s > 0.0 && v > 0.0 {
                        mem.h = h;
                    }
                    mem.s = s;
                    mem.v = v;
                    mem.last_rgb = *srgb;
                    changed = true;
                }
                hex_cache.last_rgb = parsed;
                if enter_pressed || resp.lost_focus() {
                    hex_cache.hex.clear();
                    let _ = write!(
                        &mut hex_cache.hex,
                        "#{:02X}{:02X}{:02X}",
                        parsed[0], parsed[1], parsed[2]
                    );
                }
            } else if resp.lost_focus() {
                hex_cache.hex.clear();
                let _ = write!(
                    &mut hex_cache.hex,
                    "#{:02X}{:02X}{:02X}",
                    srgb[0], srgb[1], srgb[2]
                );
                hex_cache.last_rgb = *srgb;
            }
            if enter_pressed && (hex_had_focus || resp.has_focus() || resp.lost_focus()) {
                ui.ctx()
                    .input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter));
                resp.request_focus();
            }
        }
    });
    ui.ctx().data_mut(|d| d.insert_temp(hex_id, hex_cache));

    let (bar_rect, _) =
        ui.allocate_exact_size(vec2(PICKER_SV_SIZE, PICKER_HUE_HEIGHT), Sense::hover());
    ui.painter()
        .rect_filled(bar_rect, 2.0, Color32::from_rgb(srgb[0], srgb[1], srgb[2]));

    let (sv_rect, sv_resp) =
        ui.allocate_exact_size(Vec2::splat(PICKER_SV_SIZE), Sense::click_and_drag());
    sv_resp.widget_info(|| WidgetInfo::labeled(Role::Slider, ui.is_enabled(), sv_lbl));
    if let Some(mpos) = sv_resp.interact_pointer_pos() {
        let (new_rgb, new_s, new_v) = sv_pointer_to_srgb(mem.h, mpos, sv_rect);
        mem.s = new_s;
        mem.v = new_v;
        if new_rgb != *srgb {
            *srgb = new_rgb;
            mem.last_rgb = new_rgb;
            changed = true;
        }
    }
    if ui.is_rect_visible(sv_rect) {
        let visuals = ui.style().interact(&sv_resp);
        let width = PICKER_GRADIENT_N as usize + 1;
        let h_bits = mem.h.to_bits();
        let sv_cache_id = sv_resp.id.with("sv_tex_cache");
        let mut sv_cache = ui
            .ctx()
            .data_mut(|d| d.get_temp::<InlineSvCache>(sv_cache_id));
        let sv_tex = if let Some(entry) = &mut sv_cache {
            if entry.h_bits != h_bits {
                entry
                    .texture
                    .set(build_inline_sv_image(mem.h), TextureOptions::LINEAR);
                entry.h_bits = h_bits;
            }
            entry.texture.clone()
        } else {
            let texture = ui.ctx().load_texture(
                "style_ed_color_sv",
                build_inline_sv_image(mem.h),
                TextureOptions::LINEAR,
            );
            sv_cache = Some(InlineSvCache {
                h_bits,
                texture: texture.clone(),
            });
            texture
        };
        if let Some(entry) = sv_cache {
            ui.ctx().data_mut(|d| d.insert_temp(sv_cache_id, entry));
        }
        paint_inline_picker_texture(
            ui,
            &sv_tex,
            [width, width],
            sv_rect,
            visuals.corner_radius,
            visuals.bg_stroke,
        );
        #[allow(clippy::cast_possible_truncation)]
        let cx = sv_rect.left() + (mem.s as f32) * sv_rect.width();
        #[allow(clippy::cast_possible_truncation)]
        let cy = sv_rect.bottom() - (mem.v as f32) * sv_rect.height();
        let picked = Color32::from_rgb(srgb[0], srgb[1], srgb[2]);
        ui.painter().add(egui::epaint::CircleShape {
            center: pos2(cx, cy),
            radius: 7.0,
            fill: picked,
            stroke: Stroke::new(1.5, contrast_for_rgb(*srgb)),
        });
    }

    let (hue_rect, hue_resp) = ui.allocate_exact_size(
        vec2(PICKER_SV_SIZE, PICKER_HUE_HEIGHT),
        Sense::click_and_drag(),
    );
    hue_resp.widget_info(|| WidgetInfo::labeled(Role::Slider, ui.is_enabled(), hue_lbl));
    if let Some(mpos) = hue_resp.interact_pointer_pos() {
        let new_h = hue_pointer_to_h(mpos, hue_rect);
        mem.h = new_h;
        let new_rgb = hsv_to_srgb(mem.h, mem.s, mem.v);
        if new_rgb != *srgb {
            *srgb = new_rgb;
            mem.last_rgb = new_rgb;
            changed = true;
        }
    }
    if ui.is_rect_visible(hue_rect) {
        let visuals = ui.style().interact(&hue_resp);
        let width = PICKER_GRADIENT_N as usize + 1;
        let hue_cache_id = Id::unique("style_ed_color_hue_tex");
        let hue_tex = ui
            .ctx()
            .data_mut(|d| d.get_temp::<TextureHandle>(hue_cache_id))
            .unwrap_or_else(|| {
                let t = ui.ctx().load_texture(
                    "style_ed_color_hue",
                    build_inline_hue_image(),
                    TextureOptions::LINEAR,
                );
                ui.ctx()
                    .data_mut(|d| d.insert_temp(hue_cache_id, t.clone()));
                t
            });
        paint_inline_picker_texture(
            ui,
            &hue_tex,
            [width, 1],
            hue_rect,
            visuals.corner_radius,
            visuals.bg_stroke,
        );
        #[allow(clippy::cast_possible_truncation)]
        let hx = hue_rect.left() + (mem.h as f32) * hue_rect.width();
        let r = hue_rect.height() / 4.0;
        let hue_rgb = hsv_to_srgb(mem.h, 1.0, 1.0);
        ui.painter().add(Shape::convex_polygon(
            vec![
                pos2(hx, hue_rect.center().y),
                pos2(hx + r, hue_rect.bottom()),
                pos2(hx - r, hue_rect.bottom()),
            ],
            Color32::from_rgb(hue_rgb[0], hue_rgb[1], hue_rgb[2]),
            Stroke::new(1.2, contrast_for_rgb(hue_rgb)),
        ));
    }

    ui.ctx().data_mut(|d| d.insert_temp(popup_id, mem));
    changed
}

#[allow(clippy::too_many_arguments)]
fn style_editor_color_button(
    ui: &mut Ui,
    id_key: &str,
    a11y_label: &str,
    srgb: &mut [u8; 3],
    size: Vec2,
    preferred_align: RectAlign,
    alternatives: &'static [RectAlign],
    anchor_rect_override: Option<Rect>,
    catalog: &Catalog,
) -> Response {
    let popup_id = ui.make_persistent_id(("hlouis_style_ed_color_picker", id_key));
    let open = Popup::is_id_open(ui.ctx(), popup_id);

    let (rect, mut button_response) = ui.allocate_exact_size(size, Sense::click());
    button_response.widget_info(|| {
        let mut info = WidgetInfo::labeled(
            Role::ColorWell,
            ui.is_enabled(),
            if a11y_label.is_empty() {
                catalog.get("color-picker-color").unwrap_or("Color")
            } else {
                a11y_label
            },
        );
        let [r, g, b] = *srgb;
        info.current_text_value = Some(format!("#{r:02x}{g:02x}{b:02x}ff"));
        info
    });

    if ui.is_rect_visible(rect) {
        let visuals = if open {
            &ui.visuals().widgets.open
        } else {
            ui.style().interact(&button_response)
        };
        let draw_rect = rect.expand(visuals.expansion);
        let stroke_width = 1.0;
        let corner_radius = visuals.corner_radius;
        ui.painter().rect_filled(
            draw_rect.shrink(stroke_width),
            corner_radius,
            Color32::from_rgb(srgb[0], srgb[1], srgb[2]),
        );
        ui.painter().rect_stroke(
            draw_rect,
            corner_radius,
            (stroke_width, visuals.bg_fill),
            StrokeKind::Inside,
        );
    }

    if ui.style().explanation_tooltips {
        let hover_lbl = catalog
            .get("color-picker-hover-edit")
            .unwrap_or("Click to edit color");
        button_response = button_response.on_hover_text(hover_lbl);
    }

    if open || button_response.clicked() {
        let mut popup = Popup::from_toggle_button_response(&button_response)
            .id(popup_id)
            .align(preferred_align)
            .align_alternatives(alternatives)
            .gap(6.0)
            .close_behavior(PopupCloseBehavior::CloseOnClickOutside);
        if let Some(anchor_rect) = anchor_rect_override {
            popup = popup.anchor(PopupAnchor::ParentRect(anchor_rect));
        }
        popup.show(|ui| {
            if show_style_editor_color_popup_contents(ui, popup_id, srgb, catalog) {
                button_response.mark_changed();
            }
        });
    }

    button_response
}

const STYLE_COLOR_POPUP_ALIGNS: [RectAlign; 4] = [
    RectAlign::RIGHT_START,
    RectAlign::RIGHT_END,
    RectAlign::LEFT_START,
    RectAlign::TOP_END,
];
const PREVIEW_BG_POPUP_ALIGNS: [RectAlign; 3] = [
    RectAlign::LEFT_END,
    RectAlign::TOP_END,
    RectAlign::LEFT_START,
];

#[allow(clippy::too_many_arguments)]
fn show_color_column(
    ui: &mut Ui,
    id_key: &str,
    title: &str,
    alpha_a11y_suffix: &str,
    alpha_tooltip: &str,
    col: &mut AssColor,
    swatch_w: f32,
    colors_card_rect: Option<Rect>,
    catalog: &Catalog,
) {
    ui.vertical_centered(|ui| {
        ui.spacing_mut().item_spacing.y = 2.0;
        // W22: a header never breaks mid-word ("Secondar/y"); the column budget fits it.
        ui.add(egui::Label::new(title).wrap_mode(egui::TextWrapMode::Extend));
        let mut rgb = [col.r, col.g, col.b];
        if style_editor_color_button(
            ui,
            id_key,
            title,
            &mut rgb,
            Vec2::new(swatch_w, 20.0),
            RectAlign::RIGHT_START,
            &STYLE_COLOR_POPUP_ALIGNS,
            colors_card_rect,
            catalog,
        )
        .changed()
        {
            col.r = rgb[0];
            col.g = rgb[1];
            col.b = rgb[2];
        }
        let alpha_resp = ui
            .add_sized(
                Vec2::new(swatch_w, 19.0),
                egui::DragValue::new(&mut col.alpha).range(0..=255),
            )
            .on_hover_text(alpha_tooltip);
        alpha_resp.widget_info(|| {
            let mut info = WidgetInfo::drag_value(ui.is_enabled(), f64::from(col.alpha));
            let clean_title = title.trim_end_matches(':').trim();
            info.label = Some(format!("{clean_title}: {alpha_a11y_suffix}"));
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
        let name_resp = ui
            .add(egui::TextEdit::singleline(&mut state.draft.name).desired_width(f32::INFINITY))
            .labelled_by(name_lbl.id);
        if name_resp.changed() {
            state.error_message = None;
        }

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
                let sz_a11y = catalog
                    .get("dlg-style-ed-size")
                    .unwrap_or("Size:")
                    .trim_end_matches(':')
                    .trim();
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
    let colors_card_rect = state.colors_card_rect;
    let ((), rect) = crate::hud::cyber_card_compact_min_h(
        ui,
        palette,
        catalog
            .get("dlg-style-ed-colors-section")
            .unwrap_or("Colors"),
        0.0,
        |ui, _| {
            let alpha_a11y = catalog.get("dlg-style-ed-alpha-a11y").unwrap_or("Alpha");
            let alpha_tooltip = localized_alpha_tooltip(catalog);
            let primary_lbl = catalog.get("dlg-style-ed-hdr-primary").unwrap_or("Primary");
            let secondary_lbl = catalog
                .get("dlg-style-ed-hdr-secondary")
                .unwrap_or("Secondary");
            let outline_col_lbl = catalog.get("dlg-style-ed-hdr-outline").unwrap_or("Outline");
            let shadow_col_lbl = catalog.get("dlg-style-ed-hdr-shadow").unwrap_or("Shadow");
            ui.columns(4, |cols| {
                let swatch_w = (cols[0].available_width() - 2.0).clamp(42.0, 66.0);
                show_color_column(
                    &mut cols[0],
                    "primary",
                    primary_lbl,
                    alpha_a11y,
                    alpha_tooltip,
                    &mut state.draft.primary_color,
                    swatch_w,
                    colors_card_rect,
                    catalog,
                );
                show_color_column(
                    &mut cols[1],
                    "secondary",
                    secondary_lbl,
                    alpha_a11y,
                    alpha_tooltip,
                    &mut state.draft.secondary_color,
                    swatch_w,
                    colors_card_rect,
                    catalog,
                );
                show_color_column(
                    &mut cols[2],
                    "outline",
                    outline_col_lbl,
                    alpha_a11y,
                    alpha_tooltip,
                    &mut state.draft.outline_color,
                    swatch_w,
                    colors_card_rect,
                    catalog,
                );
                show_color_column(
                    &mut cols[3],
                    "shadow",
                    shadow_col_lbl,
                    alpha_a11y,
                    alpha_tooltip,
                    &mut state.draft.back_color,
                    swatch_w,
                    colors_card_rect,
                    catalog,
                );
            });
        },
    );
    state.colors_card_rect = Some(rect);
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
    min_inner_h: f32,
) -> Rect {
    crate::hud::cyber_card_compact_min_h(
        ui,
        palette,
        catalog
            .get("dlg-style-ed-margins-group")
            .unwrap_or("Margins"),
        min_inner_h,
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
                let box_w = (mcols[0].available_width() - 2.0).clamp(30.0, 56.0);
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
    )
    .1
}

fn show_alignment_group(
    ui: &mut Ui,
    state: &mut StyleEditorState,
    palette: &Palette,
    catalog: &Catalog,
    min_inner_h: f32,
) -> Rect {
    crate::hud::cyber_card_compact_min_h(
        ui,
        palette,
        catalog
            .get("dlg-style-ed-align-group")
            .unwrap_or("Alignment"),
        min_inner_h,
        |ui, _| {
            ui.spacing_mut().item_spacing.y = 2.0;
            ui.spacing_mut().interact_size.y = 18.0;
            let radio_gap = if ui.available_width() < 102.0 {
                3.0
            } else {
                6.0
            };
            for row in ALIGNMENT_GRID {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = radio_gap;
                    for (an, label) in row {
                        ui.radio_value(&mut state.draft.alignment, an, label);
                    }
                });
            }
        },
    )
    .1
}

fn show_margins_and_alignment_row(
    ui: &mut Ui,
    state: &mut StyleEditorState,
    palette: &Palette,
    catalog: &Catalog,
) {
    let sub_gap = 6.0;
    let total_sub_w = ui.available_width();
    let margins_w = ((total_sub_w - sub_gap) * 0.56).max(122.0);
    let align_w = (total_sub_w - sub_gap - margins_w).max(96.0);
    let min_inner_h = state.margins_align_inner_h;
    let mut m_rect = Rect::NOTHING;
    let mut a_rect = Rect::NOTHING;
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = sub_gap;
        ui.allocate_ui_with_layout(
            Vec2::new(margins_w, 0.0),
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                ui.set_max_width(margins_w);
                m_rect = show_margins_group(ui, state, palette, catalog, min_inner_h);
            },
        );
        ui.allocate_ui_with_layout(
            Vec2::new(align_w, 0.0),
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                ui.set_max_width(align_w);
                a_rect = show_alignment_group(ui, state, palette, catalog, min_inner_h);
            },
        );
    });
    let actual_inner_h = (m_rect.height().max(a_rect.height()) - 8.0).max(76.0);
    if (actual_inner_h - state.margins_align_inner_h).abs() > 0.5 {
        state.margins_align_inner_h = actual_inner_h;
        ui.ctx().request_repaint();
    }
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
    drag_w: f32,
    drag: egui::DragValue<'_>,
) {
    let lbl = ui.label(label_text);
    let resp = ui.add_sized(Vec2::new(drag_w, 22.0), drag);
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
            let drag_w = if ui.available_width() < 285.0 {
                54.0
            } else {
                76.0
            };
            egui::Grid::new("style_ed_misc_grid")
                .num_columns(4)
                .spacing(Vec2::new(if drag_w < 60.0 { 6.0 } else { 8.0 }, 5.0))
                .show(ui, |ui| {
                    show_misc_drag_cell(
                        ui,
                        catalog.get("dlg-style-ed-scale-x").unwrap_or("Scale X%:"),
                        catalog
                            .get("dlg-style-ed-scale-x-a11y")
                            .unwrap_or("Scale X percent"),
                        state.draft.scale_x,
                        drag_w,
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
                        drag_w,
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
                        drag_w,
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
                        drag_w,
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
            let display_w = (col_w - 22.0).max(200.0);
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
                if style_editor_color_button(
                    ui,
                    "preview_bg",
                    bg_a11y,
                    &mut state.preview_solid_rgb,
                    Vec2::new(swatch_w, 22.0),
                    RectAlign::LEFT_END,
                    &PREVIEW_BG_POPUP_ALIGNS,
                    None,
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
const MODAL_CHROME_H: f32 = 52.0;

struct EditorLayoutGeometry {
    body_max_h: f32,
    needs_scroll: bool,
    bounded_w: f32,
    left_w: f32,
    right_w: f32,
}

fn compute_editor_layout_geometry(ui: &Ui, state: &StyleEditorState) -> EditorLayoutGeometry {
    let max_win = ui_theme::modal::clamped_modal_max_size(ui_theme::modal::client_rect(ui.ctx()));
    let viewport_inner_h = (max_win.y - MODAL_CHROME_H).max(90.0);
    let avail_h = ui.available_height();
    let height_budget = if avail_h.is_finite() {
        viewport_inner_h.max(avail_h)
    } else {
        viewport_inner_h
    };
    let est_body_h = state.measured_body_h.unwrap_or(DEFAULT_ESTIMATED_BODY_H);
    let needs_scroll = height_budget < est_body_h + FOOTER_RESERVE_H;
    let body_max_h = (viewport_inner_h - FOOTER_RESERVE_H - 4.0).max(90.0);
    let scroll_gutter = if needs_scroll {
        ui.spacing().scroll.allocated_width().max(14.0)
    } else {
        0.0
    };
    // W22 D5: budget the cards' overrun; the width comes from the widest the dialog may be.
    let max_inner_w = max_win.x - MODAL_CHROME_W;
    let bounded_w = if ui.available_width().is_finite() {
        (max_inner_w.min(ui.available_width()) - 1.0).max(200.0)
    } else {
        max_inner_w
    };
    let col_gap = 10.0;
    let (left_w, right_w) = if needs_scroll {
        let aw = (bounded_w - CARD_OVERRUN - scroll_gutter - 4.0).clamp(440.0, 720.0);
        let lw = ((aw - col_gap) * 0.45).clamp(218.0, 320.0);
        let rw = (aw - col_gap - lw).clamp(212.0, 400.0);
        (lw, rw)
    } else {
        let aw = (max_inner_w - CARD_OVERRUN).clamp(536.0, 720.0);
        // W22: 45 % keeps the four colour columns wide enough for their headers at 725 lp.
        let lw = ((aw - col_gap) * 0.45).clamp(250.0, 320.0);
        let rw = (aw - col_gap - lw).clamp(276.0, 400.0);
        (lw, rw)
    };
    EditorLayoutGeometry {
        body_max_h,
        needs_scroll,
        bounded_w,
        left_w,
        right_w,
    }
}

/// Renders the full Aegisub-style 2-column Style Editor dialog contents into `ui`, falling
/// back to a vertical `ScrollArea` when the viewport is too compact so `[OK] [Cancel] [Apply] [Help]`
/// stay pinned and reachable.
pub fn show_style_editor(
    ui: &mut Ui,
    state: &mut StyleEditorState,
    script: &ScriptFile,
    available_fonts: &[String],
    preview_target: Option<&dyn StylePreviewTarget>,
    palette: &Palette,
    catalog: &Catalog,
) -> StyleEditorAction {
    state.reconcile_pending_commit(script);
    let popup_was_open = egui::Popup::is_any_open(ui.ctx());
    let trimmed_name = state.draft.name.trim();
    let name_valid = !trimmed_name.is_empty() && !trimmed_name.contains(',');
    let geom = compute_editor_layout_geometry(ui, state);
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
        warning_color: rgba(palette.warning),
        error_color: rgba(palette.error),
        border: rgba(palette.border),
    };
    let draw_body = |ui: &mut Ui, state: &mut StyleEditorState| {
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = 10.0;
            ui.allocate_ui_with_layout(
                Vec2::new(geom.left_w, 0.0),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.set_max_width(geom.left_w);
                    show_left_column(ui, state, col_ctx, available_fonts, name_valid);
                },
            );
            ui.allocate_ui_with_layout(
                Vec2::new(geom.right_w, 0.0),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.set_max_width(geom.right_w);
                    show_right_column(
                        ui,
                        state,
                        col_ctx,
                        StylePreviewParams {
                            col_w: geom.right_w,
                            script_play_res_y,
                            preview_target,
                        },
                    );
                },
            );
        })
        .response
        .rect
        .height()
    };

    if geom.needs_scroll {
        ui.allocate_ui_with_layout(
            Vec2::new(geom.bounded_w, geom.body_max_h),
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                let scroll_out = ScrollArea::both()
                    .id_salt("style_ed_compact_scroll")
                    .max_width(geom.bounded_w)
                    .max_height(geom.body_max_h)
                    .auto_shrink([false, false])
                    .show(ui, |ui| draw_body(ui, state));
                state.measured_body_h = Some(scroll_out.content_size.y);
            },
        );
    } else {
        state.measured_body_h = Some(draw_body(ui, state));
    }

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
        state.build_commit_action_localized(script, true, catalog)
    } else if cancel_c || ui_theme::modal::consume_dialog_key(ui, popup_was_open, Key::Escape) {
        StyleEditorAction::Cancel
    } else if apply_c {
        state.build_commit_action_localized(script, false, catalog)
    } else if help_c {
        StyleEditorAction::OpenHelp
    } else {
        StyleEditorAction::None
    }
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

    fn assert_compact_footer_in_panel(script: &ScriptFile, locale: i18n_catalog::Locale) {
        use egui_kittest::Harness;
        use egui_kittest::kittest::Queryable as _;
        use theme::ThemeSpec;

        let pal = theme::palette(ThemeSpec::Dark);
        let cat = Catalog::for_locale(locale);
        let ok_lbl = cat.get("btn-ok").unwrap_or("OK");
        let mut init_st = StyleEditorState::default();
        init_st.load_from_script(script, Some("Default"), false);
        let st_rc = std::rc::Rc::new(std::cell::RefCell::new(init_st));
        let last_act = std::rc::Rc::new(std::cell::RefCell::new(None::<StyleEditorAction>));
        let scroll_geom = std::rc::Rc::new(std::cell::Cell::new((false, 0.0_f32)));
        let st_ui = std::rc::Rc::clone(&st_rc);
        let act_ui = std::rc::Rc::clone(&last_act);
        let geom_ui = std::rc::Rc::clone(&scroll_geom);
        let script_c = script.clone();
        let cat_ui = cat.clone();
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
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
                let geom = compute_editor_layout_geometry(ui, &st);
                geom_ui.set((geom.needs_scroll, geom.body_max_h));
                let a = show_style_editor(ui, &mut st, &script_c, &[], None, &pal, &cat_ui);
                if !matches!(a, StyleEditorAction::None) {
                    *act_ui.borrow_mut() = Some(a);
                }
            });
        harness.run();
        let (compact_scroll, compact_scroll_h) = scroll_geom.get();
        assert!(
            compact_scroll && compact_scroll_h >= 190.0,
            "compact 600x380 panel scroll_h={compact_scroll_h} must be >= 190.0 (needs_scroll={compact_scroll})"
        );
        for key in ["btn-ok", "btn-cancel", "btn-apply", "btn-help"] {
            let lbl = cat.get(key).unwrap_or(key);
            let rect = harness.get_by_label(lbl).rect();
            assert!(
                rect.is_positive() && rect.bottom() <= 380.0 && rect.right() <= 600.0,
                "compact 600x380 footer button {lbl:?} clipped: rect={rect:?} ({locale:?})"
            );
        }
        harness.get_by_label(ok_lbl).click();
        harness.run();
        assert!(matches!(
            *last_act.borrow(),
            Some(StyleEditorAction::CommitScriptEdit { close: true, .. })
        ));
    }

    fn assert_compact_footer_in_modal(script: &ScriptFile, locale: i18n_catalog::Locale) {
        use egui_kittest::Harness;
        use egui_kittest::kittest::Queryable as _;
        use theme::ThemeSpec;

        let pal_m = theme::palette(ThemeSpec::Dark);
        let cat = Catalog::for_locale(locale);
        let ok_lbl = cat.get("btn-ok").unwrap_or("OK");
        let mut modal_st = StyleEditorState::default();
        modal_st.load_from_script(script, Some("Default"), false);
        let st_rc_m = std::rc::Rc::new(std::cell::RefCell::new(modal_st));
        let last_act_m = std::rc::Rc::new(std::cell::RefCell::new(None::<StyleEditorAction>));
        let scroll_geom_m = std::rc::Rc::new(std::cell::Cell::new((false, 0.0_f32)));
        let st_ui_m = std::rc::Rc::clone(&st_rc_m);
        let act_ui_m = std::rc::Rc::clone(&last_act_m);
        let geom_ui_m = std::rc::Rc::clone(&scroll_geom_m);
        let script_m = script.clone();
        let cat_m = cat.clone();
        let fonts_m = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
        let mut inited_m = false;
        let mut harness_m = Harness::builder()
            .with_size(Vec2::new(600.0, 380.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let modal_id = ui.scope_id().with("w24_h5_compact_modal");
                let ctx = ui.ctx();
                if !inited_m {
                    ctx.set_fonts(fonts_m.clone());
                    inited_m = true;
                }
                let (inner, _) = ui_theme::show_modal_dialog_window_with_min(
                    ctx,
                    modal_id,
                    "Style Editor",
                    "Close",
                    Vec2::new(720.0, 405.0),
                    Vec2::new(600.0, 360.0),
                    false,
                    &pal_m,
                    |ui| {
                        let mut st = st_ui_m.borrow_mut();
                        let geom = compute_editor_layout_geometry(ui, &st);
                        geom_ui_m.set((geom.needs_scroll, geom.body_max_h));
                        show_style_editor(ui, &mut st, &script_m, &[], None, &pal_m, &cat_m)
                    },
                );
                if let Some(a) = inner
                    && !matches!(a, StyleEditorAction::None)
                {
                    *act_ui_m.borrow_mut() = Some(a);
                }
            });
        harness_m.run();
        let (compact_scroll_m, compact_scroll_h_m) = scroll_geom_m.get();
        assert!(
            compact_scroll_m && compact_scroll_h_m >= 190.0,
            "compact 600x380 modal scroll_h={compact_scroll_h_m} must be >= 190.0 (needs_scroll={compact_scroll_m})"
        );
        for key in ["btn-ok", "btn-cancel", "btn-apply", "btn-help"] {
            let lbl = cat.get(key).unwrap_or(key);
            let rect = harness_m.get_by_label(lbl).rect();
            assert!(
                rect.is_positive() && rect.bottom() <= 380.0 && rect.right() <= 600.0,
                "compact 600x380 modal footer {lbl:?} clipped: rect={rect:?} ({locale:?})"
            );
        }
        harness_m.get_by_label(ok_lbl).click();
        harness_m.run();
        assert!(matches!(
            *last_act_m.borrow(),
            Some(StyleEditorAction::CommitScriptEdit { close: true, .. })
        ));
    }

    #[test]
    fn w24_h5_star_ci_missing_style_no_premature_mutate_and_compact_footer() {
        use i18n_catalog::Locale;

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
        // Once host commit succeeds, confirm_commit_succeeded updates original_name and clears state.
        rename_state.confirm_commit_succeeded("DefaultRenamed");
        assert_eq!(
            rename_state.target,
            StyleEditTarget::Script {
                original_name: "DefaultRenamed".to_owned(),
            }
        );
        assert!(!rename_state.is_new_style);
        assert!(rename_state.pending_commit.is_none());
        assert!(rename_state.error_message.is_none());

        // 4. Compact window (1200x760 @ 2x DPI = 600x380 logical): footer [OK] [Cancel] [Apply] [Help] stays pinned & reachable.
        for locale in [Locale::En, Locale::Vi] {
            assert_compact_footer_in_panel(&script, locale);
            assert_compact_footer_in_modal(&script, locale);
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

    fn collect_text_pos(shape: &Shape, needle: &str) -> Option<Pos2> {
        match shape {
            Shape::Text(t) if t.galley.text() == needle => Some(t.pos),
            Shape::Vec(v) => v.iter().find_map(|s| collect_text_pos(s, needle)),
            _ => None,
        }
    }

    fn collect_rects(shape: &Shape, out_rects: &mut Vec<Rect>) {
        match shape {
            Shape::Rect(r) => out_rects.push(r.rect),
            Shape::Vec(v) => {
                for s in v {
                    collect_rects(s, out_rects);
                }
            }
            _ => {}
        }
    }

    fn assert_vi_dup_error_and_clear_on_edit(script: &ScriptFile) {
        use egui_kittest::Harness;
        use egui_kittest::kittest::Queryable as _;
        use i18n_catalog::Locale;
        use theme::ThemeSpec;

        let pal = theme::palette(ThemeSpec::Dark);
        let cat_vi = Catalog::for_locale(Locale::Vi);
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
        let mut init_st = StyleEditorState::default();
        init_st.load_from_script(script, Some("Sign"), false);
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
        harness.get_by_label("Tên kiểu:").click();
        harness.run();
        harness.get_by_label("Tên kiểu:").type_text("1");
        harness.run();
        assert!(st_rc.borrow().error_message.is_none());
    }

    fn assert_inline_color_popup_hex_enter(
        script: &ScriptFile,
        locale: i18n_catalog::Locale,
        in_modal: bool,
        primary_lbl: &str,
        alpha_lbl: &str,
        align_lbl: &str,
    ) {
        use egui_kittest::Harness;
        use egui_kittest::kittest::Queryable as _;
        use theme::ThemeSpec;

        let pal = theme::palette(ThemeSpec::Light);
        let cat = Catalog::for_locale(locale);
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
        let mut init_st = StyleEditorState::default();
        init_st.load_from_script(script, Some("Default"), false);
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
                if in_modal {
                    let modal_id = ui.scope_id().with("w24_s10_color_popup_modal");
                    let _ = ui_theme::show_modal_dialog_window_with_min(
                        ui.ctx(),
                        modal_id,
                        "Style Editor",
                        "Close",
                        Vec2::new(740.0, 440.0),
                        Vec2::new(560.0, 320.0),
                        false,
                        &pal,
                        |ui| {
                            let mut st = st_ui.borrow_mut();
                            let _ =
                                show_style_editor(ui, &mut st, &script_c, &[], None, &pal, &cat);
                        },
                    );
                } else {
                    let mut st = st_ui.borrow_mut();
                    let _ = show_style_editor(ui, &mut st, &script_c, &[], None, &pal, &cat);
                }
            });
        harness.run();

        let alpha_rect = harness.get_by_label(alpha_lbl).rect();
        let align_rect = harness.get_by_label(align_lbl).rect();
        harness
            .get_by_role_and_label(egui::accesskit::Role::ColorWell, primary_lbl)
            .click();
        harness.run();

        let hex_rect = harness.get_by_label("Hex:").rect();
        assert!(
            !hex_rect.intersects(alpha_rect) && !hex_rect.intersects(align_rect),
            "color popup Hex ({hex_rect:?}) overlapped {alpha_lbl} ({alpha_rect:?}) or {align_lbl} ({align_rect:?}) in {locale:?}"
        );

        harness.get_by_label("Hex:").click();
        harness.run();
        harness.key_combination_modifiers(egui::Modifiers::COMMAND, &[egui::Key::A]);
        harness.run();
        harness.get_by_label("Hex:").type_text("#22CC44");
        harness.key_press(egui::Key::Enter);
        harness.run();

        let col = st_rc.borrow().draft.primary_color;
        assert_eq!((col.r, col.g, col.b), (0x22, 0xCC, 0x44));
    }

    fn assert_margins_align_cards_even(
        script: &ScriptFile,
        locale: i18n_catalog::Locale,
        margins_lbl: &str,
        align_lbl: &str,
    ) {
        use theme::ThemeSpec;

        let pal = theme::palette(ThemeSpec::Light);
        let cat = Catalog::for_locale(locale);
        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        let mut st = StyleEditorState::default();
        st.load_from_script(script, Some("Default"), false);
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
                        let _ = show_style_editor(ui, &mut st, script, &[], None, &pal, &cat);
                        let _ = ui.ctx().accesskit_node_builder(egui::Id::NULL, |_| {});
                    });
                },
            );
            out.textures_delta.clear();
        }
        let m_pos = out
            .shapes
            .iter()
            .find_map(|cs| collect_text_pos(&cs.shape, margins_lbl))
            .expect("margins header pos");
        let a_pos = out
            .shapes
            .iter()
            .find_map(|cs| collect_text_pos(&cs.shape, align_lbl))
            .expect("alignment header pos");
        let mut all_rects = Vec::new();
        for cs in &out.shapes {
            collect_rects(&cs.shape, &mut all_rects);
        }
        let margins_hdr_rect = Rect::from_min_size(m_pos, Vec2::splat(10.0));
        let align_hdr_rect = Rect::from_min_size(a_pos, Vec2::splat(10.0));
        let find_card = |inner: Rect| -> Rect {
            all_rects
                .iter()
                .copied()
                .filter(|r| {
                    r.contains(inner.center())
                        && r.width() > 90.0
                        && r.width() < 260.0
                        && r.height() > 50.0
                        && r.height() < 160.0
                })
                .min_by(|a, b| a.area().total_cmp(&b.area()))
                .expect("card rect enclosing header")
        };
        let m_card = find_card(margins_hdr_rect);
        let a_card = find_card(align_hdr_rect);
        assert!(
            (m_card.bottom() - a_card.bottom()).abs() <= 1.0,
            "Margins ({m_card:?}) and Alignment ({a_card:?}) bottom mismatch in {locale:?}"
        );
    }

    #[test]
    fn w24_s6_s10_localized_dup_clear_on_edit_color_hex_enter_non_overlap_and_even_margins_align() {
        use i18n_catalog::Locale;

        let script = ass_core::parse_ass(
            "[Script Info]\nScriptType: v4.00+\n\n\
             [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
             Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\
             Style: Sign,Arial,36,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,8,10,10,10,1\n",
        )
        .value;
        assert_vi_dup_error_and_clear_on_edit(&script);
        assert_inline_color_popup_hex_enter(
            &script,
            Locale::En,
            false,
            "Primary",
            "Primary: Alpha",
            "Alignment (\\an)",
        );
        assert_inline_color_popup_hex_enter(
            &script,
            Locale::En,
            true,
            "Primary",
            "Primary: Alpha",
            "Alignment (\\an)",
        );
        assert_inline_color_popup_hex_enter(
            &script,
            Locale::Vi,
            true,
            "Chính",
            "Chính: Độ trong suốt Alpha",
            "Căn lề (\\an)",
        );
        assert_margins_align_cards_even(&script, Locale::En, "Margins", "Alignment (\\an)");
        assert_margins_align_cards_even(&script, Locale::Vi, "Lề", "Căn lề (\\an)");
    }

    fn assert_modal_1440x900_no_clip_for_locale(
        script: &ScriptFile,
        locale: i18n_catalog::Locale,
        preview_lbl: &str,
    ) {
        use egui::accesskit::Role;
        use egui_kittest::Harness;
        use egui_kittest::kittest::Queryable as _;
        use theme::ThemeSpec;

        let pal = theme::palette(ThemeSpec::Dark);
        let cat = Catalog::for_locale(locale);
        let mut init_st = StyleEditorState::default();
        init_st.load_from_script(script, Some("Default"), false);
        init_st.draft.name = "DefaultEdited".to_owned();
        init_st.error_message = Some(match locale {
            i18n_catalog::Locale::Vi => "Tên kiểu đã tồn tại: Sign".to_owned(),
            i18n_catalog::Locale::En => "Style name already exists: Sign".to_owned(),
        });
        let st_rc = std::rc::Rc::new(std::cell::RefCell::new(init_st));
        let needs_scroll_seen = std::rc::Rc::new(std::cell::Cell::new(false));
        let st_ui = std::rc::Rc::clone(&st_rc);
        let ns_ui = std::rc::Rc::clone(&needs_scroll_seen);
        let script_c = script.clone();
        let cat_ui = cat.clone();
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
        let mut inited = false;
        let mut harness = Harness::builder()
            .with_size(Vec2::new(1440.0, 900.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let modal_id = ui.scope_id().with("w24_fix1_1440x900_modal");
                let ctx = ui.ctx();
                if !inited {
                    ctx.set_fonts(fonts.clone());
                    inited = true;
                }
                let _ = ui_theme::show_modal_dialog_window_with_min(
                    ctx,
                    modal_id,
                    "Style Editor",
                    "Close",
                    Vec2::new(720.0, 405.0),
                    Vec2::new(600.0, 360.0),
                    false,
                    &pal,
                    |ui| {
                        let mut st = st_ui.borrow_mut();
                        let geom = compute_editor_layout_geometry(ui, &st);
                        ns_ui.set(geom.needs_scroll);
                        let _ = show_style_editor(ui, &mut st, &script_c, &[], None, &pal, &cat_ui);
                    },
                );
            });
        harness.run();

        assert!(
            !needs_scroll_seen.get(),
            "Style Editor must NOT enable compact ScrollArea on 1440x900 screen ({locale:?})"
        );
        let ok_rect = harness
            .get_by_label(cat.get("btn-ok").unwrap_or("OK"))
            .rect();
        for key in ["btn-ok", "btn-cancel", "btn-apply", "btn-help"] {
            let btn_rect = harness.get_by_label(cat.get(key).unwrap_or(key)).rect();
            assert!(btn_rect.is_positive() && btn_rect.bottom() <= 900.0);
        }
        for radio in ["1", "2", "3"] {
            let r_rect = harness
                .get_by_role_and_label(Role::RadioButton, radio)
                .rect();
            assert!(
                r_rect.is_positive()
                    && r_rect.bottom() < ok_rect.top()
                    && !r_rect.intersects(ok_rect),
                "Alignment radio {radio:?} clipped or overlapping footer: r_rect={r_rect:?} ok={ok_rect:?} ({locale:?})"
            );
        }
        let preview_input = harness
            .get_by_role_and_label(Role::TextInput, preview_lbl)
            .rect();
        assert!(
            preview_input.is_positive()
                && preview_input.bottom() < ok_rect.top()
                && !preview_input.intersects(ok_rect),
            "Preview text input clipped or overlapping footer: preview={preview_input:?} ok={ok_rect:?} ({locale:?})"
        );
    }

    #[test]
    fn w24_fix1_modal_1440x900_no_scroll_clipping() {
        use i18n_catalog::Locale;

        let script = ass_core::parse_ass(
            "[Script Info]\nScriptType: v4.00+\n\n\
             [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
             Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\
             Style: Sign,Arial,36,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,8,10,10,10,1\n",
        )
        .value;
        assert_modal_1440x900_no_clip_for_locale(&script, Locale::En, "Preview");
        assert_modal_1440x900_no_clip_for_locale(&script, Locale::Vi, "Xem trước");
    }

    #[test]
    fn w24_fix1_reconcile_case_only_rename() {
        let mut script = ass_core::parse_ass(
            "[Script Info]\nScriptType: v4.00+\n\n\
             [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
             Style: default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n",
        )
        .value;
        let mut state = StyleEditorState::default();
        state.load_from_script(&script, Some("default"), false);
        assert_eq!(
            state.target,
            StyleEditTarget::Script {
                original_name: "default".to_owned(),
            }
        );
        state.draft.name = "Default".to_owned();
        let StyleEditorAction::CommitScriptEdit { command, .. } =
            state.build_commit_action(&script, false)
        else {
            panic!("expected CommitScriptEdit, err={:?}", state.error_message);
        };
        command
            .apply(&mut script)
            .expect("apply case-only rename command");
        state.reconcile_pending_commit(&script);
        assert_eq!(
            state.target,
            StyleEditTarget::Script {
                original_name: "Default".to_owned(),
            },
            "reconcile_pending_commit must detect case-only rename default -> Default"
        );
    }
}
