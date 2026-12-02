//! Full Aegisub 3.5.1 Style Editor UI (`egui 0.37`) backed by [`style_editor::StyleDraft`]
//! and live RGBA preview via [`crate::preview::StylePreviewTarget`].

use crate::preview::{PreviewBackdrop, StylePreviewCache, StylePreviewTarget};
use ass_core::{AssStyle, EditCommand, ScriptFile};
use egui::{
    Color32, ColorImage, CornerRadius, Id, Popup, PopupCloseBehavior, Pos2, Rect, Response,
    RichText, Role, ScrollArea, Sense, Shape, Stroke, StrokeKind, TextureOptions, Ui, Vec2,
    Widget as _, WidgetInfo, pos2, vec2,
};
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

/// Fixed logical dimensions for the exact sRGB colour picker SV square and Hue bar.
const PICKER_SV_SIZE: f32 = 200.0;
const PICKER_HUE_HEIGHT: f32 = 18.0;
/// Gradient texture resolution (`GRADIENT_N + 1` texels per axis; multiple of 6 to hit peak hues).
const GRADIENT_N: u32 = 36;

/// Exact gamma-space sRGB `[u8; 3]` -> HSV `(h, s, v)` in `[0.0, 1.0]` using `f64` precision.
///
/// Paired with [`hsv_to_srgb`], every 24-bit sRGB triple round-trips bit-identically with zero
/// linear/gamma quantization loss.
#[must_use]
pub fn srgb_to_hsv([red, green, blue]: [u8; 3]) -> (f64, f64, f64) {
    let max_u8 = red.max(green).max(blue);
    let min_u8 = red.min(green).min(blue);
    let delta_u8 = max_u8 - min_u8;
    let rf = f64::from(red) / 255.0;
    let gf = f64::from(green) / 255.0;
    let bf = f64::from(blue) / 255.0;
    let max = f64::from(max_u8) / 255.0;
    let delta = f64::from(delta_u8) / 255.0;
    let val = max;
    let sat = if max_u8 == 0 { 0.0 } else { delta / max };
    let hue = if delta_u8 == 0 {
        0.0
    } else if max_u8 == red {
        let mut raw = ((gf - bf) / delta) / 6.0;
        if raw < 0.0 {
            raw += 1.0;
        }
        raw
    } else if max_u8 == green {
        ((bf - rf) / delta + 2.0) / 6.0
    } else {
        ((rf - gf) / delta + 4.0) / 6.0
    };
    (
        hue.clamp(0.0, 1.0),
        sat.clamp(0.0, 1.0),
        val.clamp(0.0, 1.0),
    )
}

/// Exact gamma-space HSV `(h, s, v)` in `[0.0, 1.0]` -> sRGB `[u8; 3]` using `f64` rounding.
#[must_use]
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
pub fn hsv_to_srgb(hue: f64, sat: f64, val: f64) -> [u8; 3] {
    let sat = sat.clamp(0.0, 1.0);
    let val = val.clamp(0.0, 1.0);
    let hue_wrapped = hue.rem_euclid(1.0);
    let hue_six = hue_wrapped * 6.0;
    let sector = (hue_six.floor() as u8) % 6;
    let frac = hue_six - hue_six.floor();
    let low = val * (1.0 - sat);
    let mid_down = val * (1.0 - frac * sat);
    let mid_up = val * (1.0 - (1.0 - frac) * sat);
    let (red, green, blue) = match sector {
        0 => (val, mid_up, low),
        1 => (mid_down, val, low),
        2 => (low, val, mid_up),
        3 => (low, mid_down, val),
        4 => (mid_up, low, val),
        _ => (val, low, mid_down),
    };
    [
        (red * 255.0).round().clamp(0.0, 255.0) as u8,
        (green * 255.0).round().clamp(0.0, 255.0) as u8,
        (blue * 255.0).round().clamp(0.0, 255.0) as u8,
    ]
}

/// Maps a pointer position inside `rect` to `(srgb, s, v)` in a DPI-independent way using `f64`.
#[must_use]
pub fn sv_pointer_to_srgb(h: f64, pos: Pos2, rect: Rect) -> ([u8; 3], f64, f64) {
    let w = f64::from(rect.width()).max(f64::EPSILON);
    let h_px = f64::from(rect.height()).max(f64::EPSILON);
    let s = ((f64::from(pos.x) - f64::from(rect.left())) / w).clamp(0.0, 1.0);
    let v = ((f64::from(rect.bottom()) - f64::from(pos.y)) / h_px).clamp(0.0, 1.0);
    (hsv_to_srgb(h, s, v), s, v)
}

/// Maps a pointer position inside the horizontal Hue bar `rect` to `h` in `[0.0, 1.0]`.
#[must_use]
pub fn hue_pointer_to_h(pos: Pos2, rect: Rect) -> f64 {
    let w = f64::from(rect.width()).max(f64::EPSILON);
    ((f64::from(pos.x) - f64::from(rect.left())) / w).clamp(0.0, 1.0)
}

#[derive(Debug, Clone, Copy)]
struct ExactPickerMemory {
    h: f64,
    s: f64,
    v: f64,
    last_rgb: [u8; 3],
}

fn contrast_for_rgb([r, g, b]: [u8; 3]) -> Color32 {
    let luma = u32::from(r) * 299 + u32::from(g) * 587 + u32::from(b) * 114;
    if luma < 128_000 {
        Color32::WHITE
    } else {
        Color32::BLACK
    }
}

fn paint_picker_gradient(
    ui: &Ui,
    id: Id,
    rect: Rect,
    corner_radius: CornerRadius,
    outline: Stroke,
    image: ColorImage,
) {
    let [width, height] = image.size;
    let texture =
        ui.ctx()
            .load_texture_cached("exact_color_gradient", id, image, TextureOptions::LINEAR);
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

fn parse_hex_rgb(input: &str) -> Option<[u8; 3]> {
    let trimmed = input.trim().strip_prefix('#').unwrap_or(input.trim());
    if trimmed.len() != 6 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let r = u8::from_str_radix(&trimmed[0..2], 16).ok()?;
    let g = u8::from_str_radix(&trimmed[2..4], 16).ok()?;
    let b = u8::from_str_radix(&trimmed[4..6], 16).ok()?;
    Some([r, g, b])
}

/// Exact sRGB `[u8; 3]` colour picker button + popup with zero linear/HSV round-trip loss and
/// DPI-independent pointer mapping across 100% / 125% / 150% / 200% and DPI transitions.
#[allow(clippy::too_many_lines)]
pub fn exact_color_edit_button_srgb(ui: &mut Ui, id_salt: &str, srgb: &mut [u8; 3]) -> Response {
    let popup_id = ui.make_persistent_id(("hlouis_exact_color_picker", id_salt));
    let open = Popup::is_id_open(ui.ctx(), popup_id);

    let size = ui.spacing().interact_size;
    let (rect, mut button_response) = ui.allocate_exact_size(size, Sense::click());
    button_response.widget_info(|| {
        let mut info = WidgetInfo::labeled(Role::ColorWell, ui.is_enabled(), "Color");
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
        button_response = button_response.on_hover_text("Click to edit color");
    }

    Popup::menu(&button_response)
        .id(popup_id)
        .close_behavior(PopupCloseBehavior::CloseOnClickOutside)
        .show(|ui| {
            // Load or synchronize HSV memory without ever overwriting `srgb` unless edited.
            let mut mem = ui
                .ctx()
                .data_mut(|d| d.get_temp::<ExactPickerMemory>(popup_id))
                .unwrap_or_else(|| {
                    let (h, s, v) = srgb_to_hsv(*srgb);
                    ExactPickerMemory {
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

            // 1. Exact numeric R / G / B channels (no HSV round-trip!).
            ui.horizontal(|ui| {
                changed |= egui::DragValue::new(&mut srgb[0])
                    .speed(0.5)
                    .prefix("R ")
                    .ui(ui)
                    .changed();
                changed |= egui::DragValue::new(&mut srgb[1])
                    .speed(0.5)
                    .prefix("G ")
                    .ui(ui)
                    .changed();
                changed |= egui::DragValue::new(&mut srgb[2])
                    .speed(0.5)
                    .prefix("B ")
                    .ui(ui)
                    .changed();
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

            // 2. Direct #RRGGBB hex input.
            let hex_id = popup_id.with("hex_buf");
            let mut hex_str = ui
                .ctx()
                .data_mut(|d| d.get_temp::<String>(hex_id))
                .unwrap_or_else(|| format!("#{:02X}{:02X}{:02X}", srgb[0], srgb[1], srgb[2]));
            let expected_hex = format!("#{:02X}{:02X}{:02X}", srgb[0], srgb[1], srgb[2]);
            let hex_widget_id = popup_id.with("hex_edit");
            let hex_has_focus = ui.ctx().memory(|m| m.has_focus(hex_widget_id));
            if !hex_has_focus && hex_str != expected_hex {
                hex_str = expected_hex;
            }
            ui.horizontal(|ui| {
                ui.label("Hex:");
                let resp = ui.add(
                    egui::TextEdit::singleline(&mut hex_str)
                        .id(hex_widget_id)
                        .desired_width(84.0),
                );
                if resp.changed()
                    && let Some(parsed) = parse_hex_rgb(&hex_str)
                    && parsed != *srgb
                {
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
            });
            ui.ctx().data_mut(|d| d.insert_temp(hex_id, hex_str));

            // 3. Selected colour swatch bar.
            let (bar_rect, _) =
                ui.allocate_exact_size(vec2(PICKER_SV_SIZE, PICKER_HUE_HEIGHT), Sense::hover());
            ui.painter()
                .rect_filled(bar_rect, 2.0, Color32::from_rgb(srgb[0], srgb[1], srgb[2]));

            // 4. 2D Saturation/Value square (exact logical size -> DPI-invariant mapping).
            let (sv_rect, sv_resp) =
                ui.allocate_exact_size(Vec2::splat(PICKER_SV_SIZE), Sense::click_and_drag());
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
                let width = GRADIENT_N as usize + 1;
                let mut pixels = Vec::with_capacity(width * width);
                let inv_n = 1.0 / f64::from(GRADIENT_N);
                for yi in 0..=GRADIENT_N {
                    let vt = 1.0 - f64::from(yi) * inv_n;
                    for xi in 0..=GRADIENT_N {
                        let st = f64::from(xi) * inv_n;
                        let [r, g, b] = hsv_to_srgb(mem.h, st, vt);
                        pixels.push(Color32::from_rgb(r, g, b));
                    }
                }
                let image = ColorImage::new([width, width], pixels);
                paint_picker_gradient(
                    ui,
                    sv_resp.id.with(("sv", mem.h.to_bits())),
                    sv_rect,
                    visuals.corner_radius,
                    visuals.bg_stroke,
                    image,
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

            // 5. 1D Hue slider (exact logical size -> DPI-invariant mapping).
            let (hue_rect, hue_resp) = ui.allocate_exact_size(
                vec2(PICKER_SV_SIZE, PICKER_HUE_HEIGHT),
                Sense::click_and_drag(),
            );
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
                let width = GRADIENT_N as usize + 1;
                let inv_n = 1.0 / f64::from(GRADIENT_N);
                let pixels: Vec<Color32> = (0..=GRADIENT_N)
                    .map(|i| {
                        let [r, g, b] = hsv_to_srgb(f64::from(i) * inv_n, 1.0, 1.0);
                        Color32::from_rgb(r, g, b)
                    })
                    .collect();
                let image = ColorImage::new([width, 1], pixels);
                paint_picker_gradient(
                    ui,
                    hue_resp.id.with("hue"),
                    hue_rect,
                    visuals.corner_radius,
                    visuals.bg_stroke,
                    image,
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
            if changed {
                button_response.mark_changed();
            }
        });

    button_response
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
        ui.label(label);
        let mut rgb = [col.r, col.g, col.b];
        if exact_color_edit_button_srgb(ui, label.trim(), &mut rgb).changed() {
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

#[cfg(test)]
mod tests {
    use super::*;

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
