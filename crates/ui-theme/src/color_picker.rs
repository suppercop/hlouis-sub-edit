//! Exact gamma-space sRGB `[u8; 3]` colour picker with pure `f64` sRGB <-> HSV conversions and
//! DPI-independent pointer mapping across 100% / 125% / 150% / 200% and DPI transitions.

use egui::{
    Color32, ColorImage, CornerRadius, Id, Popup, PopupCloseBehavior, Pos2, Rect, Response, Role,
    Sense, Shape, Stroke, StrokeKind, TextureHandle, TextureOptions, Ui, Vec2, Widget as _,
    WidgetInfo, pos2, vec2,
};
use i18n_catalog::Catalog;
use std::fmt::Write as _;

/// Fixed logical dimensions for the exact sRGB colour picker SV square and Hue bar.
pub const PICKER_SV_SIZE: f32 = 200.0;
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

#[derive(Clone, Default)]
struct ExactPickerHexCache {
    last_rgb: [u8; 3],
    hex: String,
    initialized: bool,
}

#[derive(Clone)]
struct ExactPickerSvCache {
    h_bits: u64,
    texture: TextureHandle,
}

fn paint_picker_texture(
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

fn build_sv_image(h: f64) -> ColorImage {
    let width = GRADIENT_N as usize + 1;
    let mut pixels = Vec::with_capacity(width * width);
    let inv_n = 1.0 / f64::from(GRADIENT_N);
    for yi in 0..=GRADIENT_N {
        let vt = 1.0 - f64::from(yi) * inv_n;
        for xi in 0..=GRADIENT_N {
            let st = f64::from(xi) * inv_n;
            let [r, g, b] = hsv_to_srgb(h, st, vt);
            pixels.push(Color32::from_rgb(r, g, b));
        }
    }
    ColorImage::new([width, width], pixels)
}

fn build_hue_image() -> ColorImage {
    let width = GRADIENT_N as usize + 1;
    let inv_n = 1.0 / f64::from(GRADIENT_N);
    let pixels: Vec<Color32> = (0..=GRADIENT_N)
        .map(|i| {
            let [r, g, b] = hsv_to_srgb(f64::from(i) * inv_n, 1.0, 1.0);
            Color32::from_rgb(r, g, b)
        })
        .collect();
    ColorImage::new([width, 1], pixels)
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

#[inline]
fn labeled_drag_info(enabled: bool, value: f64, label: &str) -> WidgetInfo {
    let mut info = WidgetInfo::drag_value(enabled, value);
    info.label = Some(label.to_owned());
    info
}

/// Exact sRGB `[u8; 3]` colour picker button + popup with zero linear/HSV round-trip loss and
/// DPI-independent pointer mapping across 100% / 125% / 150% / 200% and DPI transitions.
#[allow(clippy::too_many_lines)]
pub fn exact_color_edit_button_srgb(ui: &mut Ui, id_salt: &str, srgb: &mut [u8; 3]) -> Response {
    exact_color_edit_button_srgb_inner(ui, id_salt, srgb, None, None)
}

/// Localized variant of [`exact_color_edit_button_srgb`] pulling labels and AccessKit metadata
/// from `catalog`.
#[allow(clippy::too_many_lines)]
pub fn exact_color_edit_button_srgb_localized(
    ui: &mut Ui,
    id_salt: &str,
    srgb: &mut [u8; 3],
    catalog: &Catalog,
) -> Response {
    exact_color_edit_button_srgb_inner(ui, id_salt, srgb, Some(catalog), None)
}

/// Sized localized variant of [`exact_color_edit_button_srgb_localized`] rendering a custom
/// swatch size (e.g., wide rectangular swatches in Style Editor).
#[allow(clippy::too_many_lines)]
pub fn exact_color_edit_button_srgb_sized_localized(
    ui: &mut Ui,
    id_salt: &str,
    srgb: &mut [u8; 3],
    size: Vec2,
    catalog: &Catalog,
) -> Response {
    exact_color_edit_button_srgb_inner(ui, id_salt, srgb, Some(catalog), Some(size))
}

#[allow(clippy::too_many_lines)]
fn exact_color_edit_button_srgb_inner(
    ui: &mut Ui,
    id_salt: &str,
    srgb: &mut [u8; 3],
    catalog: Option<&Catalog>,
    size_override: Option<Vec2>,
) -> Response {
    let color_lbl = catalog
        .and_then(|c| c.get("color-picker-color"))
        .unwrap_or("Color");
    let hover_lbl = catalog
        .and_then(|c| c.get("color-picker-hover-edit"))
        .unwrap_or("Click to edit color");
    let red_lbl = catalog
        .and_then(|c| c.get("color-picker-red"))
        .unwrap_or("Red");
    let green_lbl = catalog
        .and_then(|c| c.get("color-picker-green"))
        .unwrap_or("Green");
    let blue_lbl = catalog
        .and_then(|c| c.get("color-picker-blue"))
        .unwrap_or("Blue");
    let hex_lbl = catalog
        .and_then(|c| c.get("color-picker-hex"))
        .unwrap_or("Hex:");
    let sv_lbl = catalog
        .and_then(|c| c.get("color-picker-sv"))
        .unwrap_or("Saturation and Value");
    let hue_lbl = catalog
        .and_then(|c| c.get("color-picker-hue"))
        .unwrap_or("Hue");

    let popup_id = ui.make_persistent_id(("hlouis_exact_color_picker", id_salt));
    let open = Popup::is_id_open(ui.ctx(), popup_id);

    let size = size_override.unwrap_or_else(|| ui.spacing().interact_size);
    let (rect, mut button_response) = ui.allocate_exact_size(size, Sense::click());
    button_response.widget_info(|| {
        let mut info = WidgetInfo::labeled(
            Role::ColorWell,
            ui.is_enabled(),
            if id_salt.is_empty() {
                color_lbl
            } else {
                id_salt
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
        button_response = button_response.on_hover_text(hover_lbl);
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
                let r_resp = egui::DragValue::new(&mut srgb[0])
                    .speed(0.5)
                    .prefix("R ")
                    .ui(ui);
                r_resp.widget_info(|| {
                    labeled_drag_info(ui.is_enabled(), f64::from(srgb[0]), red_lbl)
                });
                changed |= r_resp.changed();

                let g_resp = egui::DragValue::new(&mut srgb[1])
                    .speed(0.5)
                    .prefix("G ")
                    .ui(ui);
                g_resp.widget_info(|| {
                    labeled_drag_info(ui.is_enabled(), f64::from(srgb[1]), green_lbl)
                });
                changed |= g_resp.changed();

                let b_resp = egui::DragValue::new(&mut srgb[2])
                    .speed(0.5)
                    .prefix("B ")
                    .ui(ui);
                b_resp.widget_info(|| {
                    labeled_drag_info(ui.is_enabled(), f64::from(srgb[2]), blue_lbl)
                });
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

            // 2. Direct #RRGGBB hex input (zero allocations on steady frames).
            let hex_id = popup_id.with("hex_buf");
            let mut hex_cache = ui
                .ctx()
                .data_mut(|d| d.get_temp::<ExactPickerHexCache>(hex_id))
                .unwrap_or_default();
            let hex_widget_id = popup_id.with("hex_edit");
            let hex_has_focus = ui.ctx().memory(|m| m.has_focus(hex_widget_id));
            if !hex_cache.initialized || (!hex_has_focus && hex_cache.last_rgb != *srgb) {
                hex_cache.hex.clear();
                let _ = write!(
                    &mut hex_cache.hex,
                    "#{:02X}{:02X}{:02X}",
                    srgb[0], srgb[1], srgb[2]
                );
                hex_cache.last_rgb = *srgb;
                hex_cache.initialized = true;
            }
            ui.horizontal(|ui| {
                let lbl = ui.label(hex_lbl);
                let resp = ui
                    .add(
                        egui::TextEdit::singleline(&mut hex_cache.hex)
                            .id(hex_widget_id)
                            .desired_width(84.0),
                    )
                    .labelled_by(lbl.id);
                if resp.changed()
                    && let Some(parsed) = parse_hex_rgb(&hex_cache.hex)
                    && parsed != *srgb
                {
                    *srgb = parsed;
                    hex_cache.last_rgb = parsed;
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
            ui.ctx().data_mut(|d| d.insert_temp(hex_id, hex_cache));

            // 3. Selected colour swatch bar.
            let (bar_rect, _) =
                ui.allocate_exact_size(vec2(PICKER_SV_SIZE, PICKER_HUE_HEIGHT), Sense::hover());
            ui.painter()
                .rect_filled(bar_rect, 2.0, Color32::from_rgb(srgb[0], srgb[1], srgb[2]));

            // 4. 2D Saturation/Value square (exact logical size -> DPI-invariant mapping, texture cached per hue).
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
                let width = GRADIENT_N as usize + 1;
                let h_bits = mem.h.to_bits();
                let sv_cache_id = sv_resp.id.with("sv_tex_cache");
                let mut sv_cache = ui
                    .ctx()
                    .data_mut(|d| d.get_temp::<ExactPickerSvCache>(sv_cache_id));
                let sv_tex = if let Some(entry) = &mut sv_cache {
                    if entry.h_bits != h_bits {
                        entry
                            .texture
                            .set(build_sv_image(mem.h), TextureOptions::LINEAR);
                        entry.h_bits = h_bits;
                    }
                    entry.texture.clone()
                } else {
                    let texture = ui.ctx().load_texture(
                        "exact_color_sv",
                        build_sv_image(mem.h),
                        TextureOptions::LINEAR,
                    );
                    sv_cache = Some(ExactPickerSvCache {
                        h_bits,
                        texture: texture.clone(),
                    });
                    texture
                };
                if let Some(entry) = sv_cache {
                    ui.ctx().data_mut(|d| d.insert_temp(sv_cache_id, entry));
                }
                paint_picker_texture(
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

            // 5. 1D Hue slider (constant 37x1 texture cached once across all frames).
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
                let width = GRADIENT_N as usize + 1;
                let hue_cache_id = Id::unique("exact_color_picker_hue_tex");
                let hue_tex = ui
                    .ctx()
                    .data_mut(|d| d.get_temp::<TextureHandle>(hue_cache_id))
                    .unwrap_or_else(|| {
                        let t = ui.ctx().load_texture(
                            "exact_color_hue",
                            build_hue_image(),
                            TextureOptions::LINEAR,
                        );
                        ui.ctx()
                            .data_mut(|d| d.insert_temp(hue_cache_id, t.clone()));
                        t
                    });
                paint_picker_texture(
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
            if changed {
                button_response.mark_changed();
            }
        });

    button_response
}
