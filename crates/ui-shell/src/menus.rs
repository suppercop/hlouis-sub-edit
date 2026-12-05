//! Top-level menu bar with uniform airy Aegisub-style row spacing across all 9 menus,
//! Cyber-HUD vector icons on File / Edit / Subtitle, cached locale titles, and zero per-frame
//! allocations when dropdowns are closed.

use crate::file_menu_state::FileMenuState;
use crate::{AppShell, VideoSplit};
use egui::containers::menu::{MenuState, SubMenu, SubMenuButton};
use egui::{
    Color32, CornerRadius, Galley, Pos2, Rect, Response, Role, Sense, Stroke, TextStyle, TextureId,
    Ui, Vec2, WidgetInfo, WidgetText,
};
use i18n_catalog::{Catalog, Locale};
use settings::{DeinterlaceMode, HdrDisplayMode, ThemeMode};
use std::path::PathBuf;
use std::sync::Arc;
use theme::{BaseTheme, ThemeSpec};
use ui_theme::MenuIcon;

const MENU_KEYS: [(&str, &str); 9] = [
    ("menu-file", "File"),
    ("menu-edit", "Edit"),
    ("menu-subtitle", "Subtitle"),
    ("menu-timing", "Timing"),
    ("menu-video", "Video"),
    ("menu-audio", "Audio"),
    ("menu-automation", "Automation"),
    ("menu-view", "View"),
    ("menu-help", "Help"),
];

/// Uniform Aegisub-style dropdown geometry shared across all 9 menus:
/// 8 px left pad + 16 px icon + 11 px gap = crisp 35 px label alignment gutter.
pub(crate) const MENU_ROW_HEIGHT: f32 = 25.0;
pub(crate) const MENU_LEFT_PAD: f32 = 8.0;
pub(crate) const MENU_ICON_SIZE: f32 = 16.0;
pub(crate) const MENU_ICON_GAP: f32 = 11.0;
pub(crate) const MENU_TEXT_LEFT: f32 = MENU_LEFT_PAD + MENU_ICON_SIZE + MENU_ICON_GAP;
pub(crate) const MENU_SHORTCUT_GAP: f32 = 26.0;
pub(crate) const MENU_RIGHT_PAD: f32 = 10.0;

pub(crate) struct CachedMenuLabels {
    locale: Locale,
    labels: [String; 9],
    galley_epoch: ui_theme::GalleyEpoch,
    galley_key: Option<(Locale, u64, u32, u64)>,
    galleys: [Option<Arc<Galley>>; 9],
}

impl CachedMenuLabels {
    pub(crate) fn from_catalog(catalog: &Catalog) -> Self {
        Self {
            locale: catalog.locale(),
            labels: std::array::from_fn(|i| {
                let (key, fallback) = MENU_KEYS[i];
                catalog.get(key).unwrap_or(fallback).to_owned()
            }),
            galley_epoch: ui_theme::GalleyEpoch::default(),
            galley_key: None,
            galleys: std::array::from_fn(|_| None),
        }
    }

    pub(crate) fn sync(&mut self, catalog: &Catalog) {
        if self.locale != catalog.locale() {
            self.locale = catalog.locale();
            for (i, &(key, fallback)) in MENU_KEYS.iter().enumerate() {
                catalog
                    .get(key)
                    .unwrap_or(fallback)
                    .clone_into(&mut self.labels[i]);
            }
            self.galley_key = None;
        }
    }

    fn ensure_galleys(&mut self, ui: &Ui, theme_rev: u64) {
        let epoch = self.galley_epoch.sync(ui.ctx());
        let ppp_bits = ui.ctx().pixels_per_point().to_bits();
        let key = (self.locale, theme_rev, ppp_bits, epoch);
        if self.galley_key == Some(key) {
            return;
        }
        let font_id = TextStyle::Button.resolve(ui.style());
        let color = ui.visuals().widgets.inactive.text_color();
        ui.fonts_mut(|f| {
            for (i, lbl) in self.labels.iter().enumerate() {
                self.galleys[i] = Some(f.layout_no_wrap(lbl.clone(), font_id.clone(), color));
            }
        });
        self.galley_key = Some(key);
    }

    #[inline]
    fn title(&self, idx: usize) -> WidgetText {
        if let Some(ref g) = self.galleys[idx] {
            WidgetText::from(Arc::clone(g))
        } else {
            WidgetText::from(self.labels[idx].as_str())
        }
    }
}

fn elide_label_to_width(
    painter: &egui::Painter,
    label: &str,
    font_id: &egui::FontId,
    color: Color32,
    max_width: f32,
) -> Arc<Galley> {
    let full = painter.layout_no_wrap(label.to_owned(), font_id.clone(), color);
    if full.size().x <= max_width {
        return full;
    }
    let ellipsis = painter.layout_no_wrap("...".to_owned(), font_id.clone(), color);
    if ellipsis.size().x >= max_width {
        return ellipsis;
    }
    let mut bounds: Vec<usize> = label.char_indices().map(|(i, _)| i).collect();
    bounds.push(label.len());
    let mut lo = 0usize;
    let mut hi = bounds.len().saturating_sub(1);
    let mut best_end = 0usize;
    let mut buf = String::with_capacity(label.len() + 3);
    while lo <= hi {
        let mid = lo.midpoint(hi);
        let end = bounds[mid];
        buf.clear();
        buf.push_str(&label[..end]);
        buf.push_str("...");
        let g = painter.layout_no_wrap(buf.clone(), font_id.clone(), color);
        if g.size().x <= max_width {
            best_end = end;
            lo = mid + 1;
        } else if mid == 0 {
            break;
        } else {
            hi = mid - 1;
        }
    }
    buf.clear();
    buf.push_str(&label[..best_end]);
    buf.push_str("...");
    painter.layout_no_wrap(buf, font_id.clone(), color)
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn paint_menu_row_constrained(
    ui: &mut Ui,
    tex_id: Option<TextureId>,
    icon: Option<MenuIcon>,
    label: &str,
    shortcut: &str,
    enabled: bool,
    checked: Option<bool>,
    is_open: bool,
    is_submenu: bool,
    max_width: Option<f32>,
) -> Response {
    let font_id = TextStyle::Button.resolve(ui.style());
    let text_col = if enabled {
        ui.visuals().widgets.inactive.text_color()
    } else {
        ui.visuals().weak_text_color()
    };
    let shortcut_col = if enabled {
        ui.visuals().weak_text_color()
    } else {
        Color32::from_rgba_unmultiplied(
            ui.visuals().weak_text_color().r(),
            ui.visuals().weak_text_color().g(),
            ui.visuals().weak_text_color().b(),
            128,
        )
    };

    let has_icon = tex_id.is_some() && icon.is_some();
    let inline_checkbox = !has_icon && checked.is_some();
    let text_left = if inline_checkbox {
        MENU_TEXT_LEFT + 21.0
    } else {
        MENU_TEXT_LEFT
    };

    let shortcut_galley = ui.fonts_mut(|f| {
        (!shortcut.is_empty())
            .then(|| f.layout_no_wrap(shortcut.to_owned(), font_id.clone(), shortcut_col))
    });

    let trailing_w = if is_submenu {
        12.0
    } else if let Some(ref sg) = shortcut_galley {
        sg.size().x
    } else if checked.is_some() && has_icon {
        14.0
    } else {
        0.0
    };
    let trailing_gap = if trailing_w > 0.0 {
        MENU_SHORTCUT_GAP
    } else {
        MENU_RIGHT_PAD
    };

    let label_galley = if let Some(cap_w) = max_width {
        let max_lbl_w = (cap_w - text_left - trailing_gap - trailing_w - MENU_RIGHT_PAD).max(16.0);
        elide_label_to_width(ui.painter(), label, &font_id, text_col, max_lbl_w)
    } else {
        ui.painter()
            .layout_no_wrap(label.to_owned(), font_id.clone(), text_col)
    };

    let alloc_w = if let Some(cap_w) = max_width {
        cap_w
    } else {
        let min_row_w =
            text_left + label_galley.size().x + trailing_gap + trailing_w + MENU_RIGHT_PAD;
        min_row_w.max(ui.available_width())
    };
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(alloc_w, MENU_ROW_HEIGHT), sense);
    resp.widget_info(|| {
        if let Some(chk) = checked {
            WidgetInfo::selected(Role::CheckBox, enabled, chk, label)
        } else {
            WidgetInfo::labeled(Role::Button, enabled, label)
        }
    });

    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        if enabled && (resp.hovered() || resp.has_focus() || is_open) {
            let bg = if is_open || resp.is_pointer_button_down_on() {
                ui.visuals().widgets.open.weak_bg_fill
            } else {
                ui.visuals().widgets.hovered.weak_bg_fill
            };
            painter.rect_filled(rect, CornerRadius::same(3), bg);
        }

        let icon_rect = Rect::from_min_size(
            Pos2::new(
                rect.left() + MENU_LEFT_PAD,
                rect.center().y - MENU_ICON_SIZE * 0.5,
            ),
            Vec2::splat(MENU_ICON_SIZE),
        );

        if let (Some(tid), Some(ic)) = (tex_id, icon) {
            if checked == Some(true) {
                let badge = ui.visuals().selection.bg_fill;
                painter.rect_filled(
                    icon_rect.expand(1.5),
                    CornerRadius::same(3),
                    Color32::from_rgba_unmultiplied(badge.r(), badge.g(), badge.b(), 64),
                );
            }
            let tint = if enabled {
                Color32::WHITE
            } else {
                Color32::from_rgba_unmultiplied(255, 255, 255, 105)
            };
            painter.image(tid, icon_rect, FileMenuState::menu_icon_uv(ic), tint);
        } else if let Some(chk) = checked {
            let box_center = Pos2::new(rect.left() + MENU_TEXT_LEFT + 7.0, rect.center().y);
            let box_rect = Rect::from_center_size(box_center, Vec2::splat(14.0));
            let is_light = ui.visuals().window_fill.r() > 128;
            if chk {
                let fill = if is_light {
                    Color32::from_rgb(0, 108, 218)
                } else {
                    Color32::from_rgb(46, 134, 246)
                };
                painter.rect_filled(box_rect, CornerRadius::same(2), fill);
                let tick_stroke = Stroke::new(1.75, Color32::WHITE);
                painter.line_segment(
                    [
                        Pos2::new(box_rect.left() + 3.0, box_rect.center().y + 0.3),
                        Pos2::new(box_rect.center().x - 0.5, box_rect.bottom() - 3.2),
                    ],
                    tick_stroke,
                );
                painter.line_segment(
                    [
                        Pos2::new(box_rect.center().x - 0.5, box_rect.bottom() - 3.2),
                        Pos2::new(box_rect.right() - 2.8, box_rect.top() + 3.2),
                    ],
                    tick_stroke,
                );
            } else {
                let fill = if is_light {
                    Color32::WHITE
                } else {
                    Color32::from_rgb(28, 32, 40)
                };
                let border = if is_light {
                    Color32::from_rgb(85, 96, 112)
                } else {
                    Color32::from_rgb(170, 180, 196)
                };
                painter.rect_filled(box_rect, CornerRadius::same(2), fill);
                painter.rect_stroke(
                    box_rect,
                    CornerRadius::same(2),
                    Stroke::new(1.3, border),
                    egui::StrokeKind::Inside,
                );
            }
        }

        let label_pos = Pos2::new(
            rect.left() + text_left,
            rect.center().y - label_galley.size().y * 0.5,
        );
        painter.galley(label_pos, label_galley, text_col);

        if is_submenu {
            let arrow_rect = Rect::from_center_size(
                Pos2::new(rect.right() - MENU_RIGHT_PAD - 4.0, rect.center().y),
                Vec2::splat(10.0),
            );
            painter.add(SubMenuButton::arrow_shape(arrow_rect, text_col));
        } else if let Some(sg) = shortcut_galley {
            let sx = rect.right() - MENU_RIGHT_PAD - sg.size().x;
            let sy = rect.center().y - sg.size().y * 0.5;
            painter.galley(Pos2::new(sx, sy), sg, shortcut_col);
        } else if checked == Some(true) && has_icon {
            let cx = rect.right() - MENU_RIGHT_PAD - 6.0;
            let cy = rect.center().y;
            let tick_col = ui.visuals().selection.bg_fill;
            painter.line_segment(
                [Pos2::new(cx - 4.0, cy), Pos2::new(cx - 1.2, cy + 3.2)],
                Stroke::new(1.65, tick_col),
            );
            painter.line_segment(
                [Pos2::new(cx - 1.2, cy + 3.2), Pos2::new(cx + 4.2, cy - 3.2)],
                Stroke::new(1.65, tick_col),
            );
        }
    }

    resp
}

#[inline]
fn styled_menu_item(
    ui: &mut Ui,
    tex_id: Option<TextureId>,
    icon: Option<MenuIcon>,
    label: &str,
    shortcut: &str,
    enabled: bool,
) -> Response {
    paint_menu_row_constrained(
        ui, tex_id, icon, label, shortcut, enabled, None, false, false, None,
    )
}

#[inline]
fn styled_menu_item_w(
    ui: &mut Ui,
    tex_id: Option<TextureId>,
    icon: Option<MenuIcon>,
    label: &str,
    shortcut: &str,
    enabled: bool,
    max_width: f32,
) -> Response {
    paint_menu_row_constrained(
        ui,
        tex_id,
        icon,
        label,
        shortcut,
        enabled,
        None,
        false,
        false,
        Some(max_width),
    )
}

fn styled_menu_checkbox_w(
    ui: &mut Ui,
    tex_id: Option<TextureId>,
    icon: Option<MenuIcon>,
    checked: &mut bool,
    label: &str,
    enabled: bool,
    max_width: Option<f32>,
) -> (bool, Response) {
    let resp = paint_menu_row_constrained(
        ui,
        tex_id,
        icon,
        label,
        "",
        enabled,
        Some(*checked),
        false,
        false,
        max_width,
    );
    let changed = if enabled && resp.clicked() {
        *checked = !*checked;
        true
    } else {
        false
    };
    (changed, resp)
}

#[inline]
fn styled_menu_checkbox(
    ui: &mut Ui,
    tex_id: Option<TextureId>,
    icon: Option<MenuIcon>,
    checked: &mut bool,
    label: &str,
    enabled: bool,
) -> (bool, Response) {
    styled_menu_checkbox_w(ui, tex_id, icon, checked, label, enabled, None)
}

fn styled_submenu_button_w(
    ui: &mut Ui,
    tex_id: Option<TextureId>,
    icon: Option<MenuIcon>,
    label: &str,
    enabled: bool,
    max_width: Option<f32>,
    add_contents: impl FnOnce(&mut Ui),
) {
    let next_id = ui.next_auto_id();
    let is_open = enabled
        && MenuState::from_ui(ui, |state, _| {
            state.open_item == Some(SubMenu::id_from_widget_id(next_id))
        });
    let resp = paint_menu_row_constrained(
        ui, tex_id, icon, label, "", enabled, None, is_open, true, max_width,
    );
    if enabled {
        SubMenu::new().show(ui, &resp, add_contents);
    }
}

#[inline]
fn styled_submenu_button(
    ui: &mut Ui,
    tex_id: Option<TextureId>,
    icon: Option<MenuIcon>,
    label: &str,
    enabled: bool,
    add_contents: impl FnOnce(&mut Ui),
) {
    styled_submenu_button_w(ui, tex_id, icon, label, enabled, None, add_contents);
}

#[inline]
fn flush_submenu_inner_w(ui: &Ui, target_right_x: f32, min_outer_w: f32) -> f32 {
    let ml = f32::from(ui.style().spacing.menu_margin.left);
    let mr = f32::from(ui.style().spacing.menu_margin.right);
    let sub_left = ui.available_rect_before_wrap().left() - ml;
    (target_right_x - sub_left - ml - mr).max((min_outer_w - ml - mr).max(120.0))
}

impl AppShell {
    #[allow(clippy::too_many_lines)]
    pub(crate) fn show_menu_bar(&mut self, ui: &mut Ui, theme_rev: u64) {
        self.cached_menu_labels.sync(&self.catalog);
        self.cached_menu_labels.ensure_galleys(ui, theme_rev);

        // Match Aegisub 3.5.1 menu bar horizontal spacing between top-level menu titles.
        ui.spacing_mut().item_spacing.x = 10.0;
        ui.spacing_mut().button_padding = Vec2::new(6.0, 2.0);
        egui::MenuBar::new().ui(ui, |ui| {
            let mut cmd_to_run: Option<&'static str> = None;
            let mut recent_clicked: Option<(PathBuf, bool)> = None;
            let btn_rects = self.menu_bar_btn_rects;
            let popup_margin_h =
                f32::from(ui.style().spacing.menu_margin.left + ui.style().spacing.menu_margin.right);
            let file_btn_left = btn_rects[0].map_or(4.0, |r| r.left());
            let auto_mid_x = btn_rects[6].map_or(file_btn_left + 250.0, |r| r.center().x);
            let file_inner_w = (auto_mid_x - file_btn_left - popup_margin_h).max(180.0);
            let edit_btn_left = btn_rects[1].map_or(42.0, |r| r.left());
            let help_right_x = btn_rects[8].map_or(edit_btn_left + 290.0, |r| r.right());
            let edit_inner_w = (help_right_x - edit_btn_left - popup_margin_h).max(200.0);
            let sub_inner_w = edit_inner_w;

            // 1. FILE MENU (Exact 14 items matching FILE-MENU-SPEC)
            self.menu_bar_btn_rects[0] = Some(
                ui.menu_button(self.cached_menu_labels.title(0), |ui| {
                    ui.set_min_width(file_inner_w);
                    ui.set_max_width(file_inner_w);
                    ui.spacing_mut().item_spacing.y = 1.0;
                    let pal = Arc::clone(&self.cached_palette);
                    let tex_id = Some(self.file_menu.ensure_menu_icon_atlas(ui, theme_rev, &pal));
                    let can_open_from_video = self.can_open_subtitles_from_video();
                    let can_save = self.can_save_subtitles();

                    let lbl_new = self.catalog.get("menu-file-new").unwrap_or("New Subtitles");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::NewSubtitles),
                        lbl_new,
                        "Ctrl+N",
                        true,
                        file_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("subtitle/new");
                        ui.close();
                    }

                    let lbl_open = self
                        .catalog
                        .get("menu-file-open")
                        .unwrap_or("Open Subtitles...");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::OpenSubtitles),
                        lbl_open,
                        "Ctrl+O",
                        true,
                        file_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("subtitle/open");
                        ui.close();
                    }

                    let lbl_charset = self
                        .catalog
                        .get("menu-file-open-charset")
                        .unwrap_or("Open Subtitles with Charset...");
                    let tip_charset = self
                        .catalog
                        .get("menu-file-open-charset-tooltip")
                        .unwrap_or(
                            "Use this when text looks broken or garbled after Open Subtitles \
                             because an older file is not Unicode or was detected wrongly; \
                             pick the right encoding here.",
                        );
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::OpenWithCharset),
                        lbl_charset,
                        "",
                        true,
                        file_inner_w,
                    )
                    .on_hover_text(tip_charset)
                    .clicked()
                    {
                        cmd_to_run = Some("subtitle/open/charset");
                        ui.close();
                    }

                    let lbl_from_video = self
                        .catalog
                        .get("menu-file-open-video")
                        .unwrap_or("Open Subtitles from Video");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        None,
                        lbl_from_video,
                        "",
                        can_open_from_video,
                        file_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("subtitle/open/video");
                        ui.close();
                    }

                    let lbl_autosave = self
                        .catalog
                        .get("menu-file-open-autosave")
                        .unwrap_or("Open Autosaved Subtitles...");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        None,
                        lbl_autosave,
                        "",
                        true,
                        file_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("subtitle/open/autosave");
                        ui.close();
                    }

                    let lbl_save = self.catalog.get("menu-file-save").unwrap_or("Save Subtitles");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::SaveSubtitles),
                        lbl_save,
                        "Ctrl+S",
                        can_save,
                        file_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("subtitle/save");
                        ui.close();
                    }

                    let lbl_save_as = self
                        .catalog
                        .get("menu-file-save-as")
                        .unwrap_or("Save Subtitles as...");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::SaveSubtitlesAs),
                        lbl_save_as,
                        "Ctrl+Shift+S",
                        true,
                        file_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("subtitle/save/as");
                        ui.close();
                    }

                    let lbl_export = self
                        .catalog
                        .get("menu-file-export")
                        .unwrap_or("Export Subtitles...");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::ExportSubtitles),
                        lbl_export,
                        "",
                        true,
                        file_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("subtitle/export");
                        ui.close();
                    }

                    let lbl_recent = self.catalog.get("menu-file-recent").unwrap_or("Recent");
                    styled_submenu_button_w(
                        ui,
                        tex_id,
                        None,
                        lbl_recent,
                        true,
                        Some(file_inner_w),
                        |ui| {
                            let def_right_x = self
                                .default_video_pane_right_x
                                .unwrap_or(auto_mid_x + 220.0);
                            let recent_w = flush_submenu_inner_w(ui, def_right_x, 180.0);
                            ui.set_min_width(recent_w);
                            ui.set_max_width(recent_w);
                            ui.spacing_mut().item_spacing.y = 1.0;
                            let entries = self.file_menu.build_recent_entries();
                            if entries.is_empty() {
                                let empty_lbl = self
                                    .catalog
                                    .get("menu-file-recent-empty")
                                    .unwrap_or("(No recent files)");
                                let _ = styled_menu_item_w(
                                    ui, None, None, empty_lbl, "", false, recent_w,
                                );
                            } else {
                                for entry in entries {
                                    if styled_menu_item_w(
                                        ui,
                                        None,
                                        None,
                                        &entry.label,
                                        "",
                                        entry.exists,
                                        recent_w,
                                    )
                                    .on_hover_text(entry.path.to_string_lossy().as_ref())
                                    .clicked()
                                    {
                                        recent_clicked = Some((entry.path, entry.exists));
                                        ui.close();
                                    }
                                }
                            }
                        },
                    );

                    ui.separator();

                    let lbl_props = self
                        .catalog
                        .get("menu-file-properties")
                        .unwrap_or("Properties...");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::Properties),
                        lbl_props,
                        "",
                        true,
                        file_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("subtitle/properties");
                        ui.close();
                    }

                    let lbl_att = self
                        .catalog
                        .get("menu-file-attachments")
                        .unwrap_or("Attachments...");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::Attachments),
                        lbl_att,
                        "",
                        true,
                        file_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("subtitle/attachment");
                        ui.close();
                    }

                    let lbl_fonts = self
                        .catalog
                        .get("menu-file-fonts-collector")
                        .unwrap_or("Fonts Collector...");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::FontsCollector),
                        lbl_fonts,
                        "",
                        true,
                        file_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("tool/fonts_collector");
                        ui.close();
                    }

                    ui.separator();

                    let lbl_new_win = self
                        .catalog
                        .get("menu-file-new-window")
                        .unwrap_or("New Window");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::NewWindow),
                        lbl_new_win,
                        "",
                        true,
                        file_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("app/new_window");
                        ui.close();
                    }

                    let lbl_exit = self.catalog.get("menu-file-exit").unwrap_or("Exit");
                    if styled_menu_item_w(ui, tex_id, None, lbl_exit, "Ctrl+Q", true, file_inner_w)
                        .clicked()
                    {
                        cmd_to_run = Some("app/exit");
                        ui.close();
                    }
                })
                .response
                .rect,
            );

            // 2. EDIT MENU (Exact 5 groups)
            self.menu_bar_btn_rects[1] = Some(
                ui.menu_button(self.cached_menu_labels.title(1), |ui| {
                    ui.set_min_width(edit_inner_w);
                    ui.set_max_width(edit_inner_w);
                    ui.spacing_mut().item_spacing.y = 1.0;
                    let pal = Arc::clone(&self.cached_palette);
                    let tex_id = Some(self.file_menu.ensure_menu_icon_atlas(ui, theme_rev, &pal));

                    // Group 1: Undo / Redo with dynamic description
                    let can_undo = self.doc.can_undo();
                    let mut undo_buf = String::new();
                    if let Some(desc) = self.doc.undo_description() {
                        if !self.catalog.format_into(
                            "menu-edit-undo-named",
                            &[("action", desc)],
                            &mut undo_buf,
                        ) {
                            undo_buf = format!("Undo {desc}");
                        }
                    } else {
                        self.catalog
                            .get("menu-edit-nothing-undo")
                            .unwrap_or("Nothing to undo")
                            .clone_into(&mut undo_buf);
                    }
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::Undo),
                        &undo_buf,
                        "Ctrl+Z",
                        can_undo,
                        edit_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("edit/undo");
                        ui.close();
                    }

                    let can_redo = self.doc.can_redo();
                    let mut redo_buf = String::new();
                    if let Some(desc) = self.doc.redo_description() {
                        if !self.catalog.format_into(
                            "menu-edit-redo-named",
                            &[("action", desc)],
                            &mut redo_buf,
                        ) {
                            redo_buf = format!("Redo {desc}");
                        }
                    } else {
                        self.catalog
                            .get("menu-edit-nothing-redo")
                            .unwrap_or("Nothing to redo")
                            .clone_into(&mut redo_buf);
                    }
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::Redo),
                        &redo_buf,
                        "Ctrl+Y",
                        can_redo,
                        edit_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("edit/redo");
                        ui.close();
                    }

                    ui.separator();

                    // Group 2: Find / Find Next & Find and Replace...
                    let find_lbl = self
                        .catalog
                        .get("menu-edit-find-next")
                        .unwrap_or("Find / Find Next");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::Find),
                        find_lbl,
                        "Ctrl+F / F3",
                        true,
                        edit_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("edit/find");
                        ui.close();
                    }
                    let replace_lbl = self
                        .catalog
                        .get("menu-edit-find-replace")
                        .unwrap_or("Find and Replace...");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::FindReplace),
                        replace_lbl,
                        "Ctrl+H",
                        true,
                        edit_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("edit/find_replace");
                        ui.close();
                    }

                    ui.separator();

                    // Group 3: Spell Check (iconless checkbox aligned cleanly at gutter) + Tone Marks
                    let spell_lbl = self
                        .catalog
                        .get("menu-edit-spellcheck")
                        .unwrap_or("Spell Check");
                    let _ = styled_menu_checkbox_w(
                        ui,
                        tex_id,
                        None,
                        &mut self.settings.spellcheck.enabled,
                        spell_lbl,
                        true,
                        Some(edit_inner_w),
                    );
                    let norm_all_lbl = self
                        .catalog
                        .get("menu-edit-normalize-tones")
                        .unwrap_or("Normalize tone marks");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::NormalizeToneMarks),
                        norm_all_lbl,
                        "",
                        true,
                        edit_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("edit/normalize_tone_marks");
                        ui.close();
                    }
                    let norm_sel_lbl = self
                        .catalog
                        .get("menu-edit-normalize-tones-sel")
                        .unwrap_or("Normalize tone marks (selected lines)");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::NormalizeToneMarksSelected),
                        norm_sel_lbl,
                        "",
                        true,
                        edit_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("edit/normalize_tone_marks_selection");
                        ui.close();
                    }

                    ui.separator();

                    // Group 4: Select Lines by Style / Quick / Clean Whitespace & Line Break
                    let sel_style_dlg_lbl = self
                        .catalog
                        .get("menu-sub-hlouis-select-dlg")
                        .unwrap_or("Select Lines by Style...");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::SelectByStyle),
                        sel_style_dlg_lbl,
                        "",
                        true,
                        edit_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("hlouis/select_by_style_dialog");
                        ui.close();
                    }
                    let sel_style_quick_lbl = self
                        .catalog
                        .get("menu-sub-hlouis-select-quick")
                        .unwrap_or("Select Lines by Style (Quick)");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::SelectByStyleQuick),
                        sel_style_quick_lbl,
                        "",
                        true,
                        edit_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("hlouis/select_by_style");
                        ui.close();
                    }
                    let clean_ws_lbl = self
                        .catalog
                        .get("menu-sub-hlouis-clean")
                        .unwrap_or("Clean Whitespace & Line Break...");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::CleanWhitespace),
                        clean_ws_lbl,
                        "",
                        true,
                        edit_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("hlouis/clean_whitespace");
                        ui.close();
                    }

                    ui.separator();

                    // Group 5: Auto-Save alone at bottom (iconless checkbox aligned at gutter)
                    let auto_save_lbl = self
                        .catalog
                        .get("menu-file-auto-save")
                        .unwrap_or("Auto-Save");
                    let auto_save_tip = self
                        .catalog
                        .get("menu-file-auto-save-tooltip")
                        .unwrap_or(
                            "Automatically save modified files when closing and mark changes for auto-save.",
                        );
                    let (as_changed, as_resp) = styled_menu_checkbox_w(
                        ui,
                        tex_id,
                        None,
                        &mut self.editbox.auto_save,
                        auto_save_lbl,
                        true,
                        Some(edit_inner_w),
                    );
                    let _ = as_resp.on_hover_text(auto_save_tip);
                    if as_changed {
                        self.settings.general.save_on_close = self.editbox.auto_save;
                        ui.close();
                    }
                })
                .response
                .rect,
            );

            // 3. SUBTITLE MENU (Exact 3 groups; width matches shortened Edit menu)
            self.menu_bar_btn_rects[2] = Some(
                ui.menu_button(self.cached_menu_labels.title(2), |ui| {
                    ui.set_min_width(sub_inner_w);
                    ui.set_max_width(sub_inner_w);
                    ui.spacing_mut().item_spacing.y = 1.0;
                    let pal = Arc::clone(&self.cached_palette);
                    let tex_id = Some(self.file_menu.ensure_menu_icon_atlas(ui, theme_rev, &pal));
                    let can_open_from_video = self.can_open_subtitles_from_video();
                    let can_trans_asst = self.can_open_translation_assistant();

                    // Group 1: Styles Manager, Styling Assistant, Translation Assistant, Resample Resolution
                    let styles_mgr_lbl = self
                        .catalog
                        .get("menu-sub-styles-manager")
                        .unwrap_or("Styles Manager...");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::StylesManager),
                        styles_mgr_lbl,
                        "",
                        true,
                        sub_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("tool/styles_manager");
                        ui.close();
                    }
                    let styling_asst_lbl = self
                        .catalog
                        .get("menu-sub-styling-assistant")
                        .unwrap_or("Styling Assistant...");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::StylingAssistant),
                        styling_asst_lbl,
                        "",
                        true,
                        sub_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("tool/styling_assistant");
                        ui.close();
                    }
                    let trans_asst_lbl = self
                        .catalog
                        .get("menu-sub-translation-assistant")
                        .unwrap_or("Translation Assistant...");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::TranslationAssistant),
                        trans_asst_lbl,
                        "",
                        can_trans_asst,
                        sub_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("tool/translation_assistant");
                        ui.close();
                    }
                    let res_lbl = self
                        .catalog
                        .get("menu-sub-resample")
                        .unwrap_or("Resample Resolution...");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::ResampleResolution),
                        res_lbl,
                        "",
                        true,
                        sub_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("tool/resample");
                        ui.close();
                    }

                    ui.separator();

                    // Group 2: Split Lines (by karaoke), Sort All Lines >, Sort Selected Lines >, Select All
                    let split_kara_lbl = self
                        .catalog
                        .get("menu-sub-split-karaoke")
                        .unwrap_or("Split Lines (by karaoke)");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::SplitKaraoke),
                        split_kara_lbl,
                        "",
                        true,
                        sub_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("edit/line/split/by_karaoke");
                        ui.close();
                    }

                    let sort_all_lbl = self
                        .catalog
                        .get("menu-sub-sort-all")
                        .unwrap_or("Sort All Lines");
                    styled_submenu_button_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::SortAllLines),
                        sort_all_lbl,
                        true,
                        Some(sub_inner_w),
                        |ui| {
                            let def_right_x =
                                self.default_video_pane_right_x.unwrap_or(help_right_x + 180.0);
                            let sub_w = flush_submenu_inner_w(ui, def_right_x, 160.0);
                            ui.set_min_width(sub_w);
                            ui.set_max_width(sub_w);
                            ui.spacing_mut().item_spacing.y = 1.0;
                            for (key, fb, cmd) in [
                                ("menu-sort-start", "Start Time", "subtitle/sort/start"),
                                ("menu-sort-end", "End Time", "subtitle/sort/end"),
                                ("menu-sort-style", "Style Name", "subtitle/sort/style"),
                                ("menu-sort-actor", "Actor Name", "subtitle/sort/actor"),
                                ("menu-sort-effect", "Effect", "subtitle/sort/effect"),
                                ("menu-sort-layer", "Layer", "subtitle/sort/layer"),
                            ] {
                                let lbl = self.catalog.get(key).unwrap_or(fb);
                                if styled_menu_item_w(ui, None, None, lbl, "", true, sub_w)
                                    .clicked()
                                {
                                    cmd_to_run = Some(cmd);
                                    ui.close();
                                }
                            }
                        },
                    );

                    let sort_sel_lbl = self
                        .catalog
                        .get("menu-sub-sort-selected")
                        .unwrap_or("Sort Selected Lines");
                    let has_sel = !self.doc.selection().is_empty();
                    styled_submenu_button_w(
                        ui,
                        tex_id,
                        None,
                        sort_sel_lbl,
                        has_sel,
                        Some(sub_inner_w),
                        |ui| {
                            let def_right_x =
                                self.default_video_pane_right_x.unwrap_or(help_right_x + 180.0);
                            let sub_w = flush_submenu_inner_w(ui, def_right_x, 160.0);
                            ui.set_min_width(sub_w);
                            ui.set_max_width(sub_w);
                            ui.spacing_mut().item_spacing.y = 1.0;
                            for (key, fb, cmd) in [
                                (
                                    "menu-sort-start",
                                    "Start Time",
                                    "subtitle/sort/selected/start",
                                ),
                                ("menu-sort-end", "End Time", "subtitle/sort/selected/end"),
                                (
                                    "menu-sort-style",
                                    "Style Name",
                                    "subtitle/sort/selected/style",
                                ),
                                (
                                    "menu-sort-actor",
                                    "Actor Name",
                                    "subtitle/sort/selected/actor",
                                ),
                                (
                                    "menu-sort-effect",
                                    "Effect",
                                    "subtitle/sort/selected/effect",
                                ),
                                ("menu-sort-layer", "Layer", "subtitle/sort/selected/layer"),
                            ] {
                                let lbl = self.catalog.get(key).unwrap_or(fb);
                                if styled_menu_item_w(ui, None, None, lbl, "", true, sub_w)
                                    .clicked()
                                {
                                    cmd_to_run = Some(cmd);
                                    ui.close();
                                }
                            }
                        },
                    );

                    let select_all_lbl = self
                        .catalog
                        .get("menu-sub-select-all")
                        .unwrap_or("Select All");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::SelectAll),
                        select_all_lbl,
                        "Ctrl+A",
                        true,
                        sub_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("subtitle/select/all");
                        ui.close();
                    }

                    ui.separator();

                    // Group 3: Flattened Second Subtitles items
                    let sec_open_lbl = self
                        .catalog
                        .get("menu-sub-second-open-full")
                        .unwrap_or("Open Second Subtitles...");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::SecondSubOpen),
                        sec_open_lbl,
                        "",
                        true,
                        sub_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("subtitle/second/open");
                        ui.close();
                    }

                    let sec_vid_lbl = self
                        .catalog
                        .get("menu-sub-second-open-video-full")
                        .unwrap_or("Open Second Subtitles from Video...");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        None,
                        sec_vid_lbl,
                        "",
                        can_open_from_video,
                        sub_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("subtitle/second/open_video");
                        ui.close();
                    }

                    let sec_mode_lbl = self
                        .catalog
                        .get("menu-sub-second-mode-full")
                        .unwrap_or("Mode Second Subtitles");
                    styled_submenu_button_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::SecondSubMode),
                        sec_mode_lbl,
                        true,
                        Some(sub_inner_w),
                        |ui| {
                            let def_right_x =
                                self.default_video_pane_right_x.unwrap_or(help_right_x + 180.0);
                            let sub_w = flush_submenu_inner_w(ui, def_right_x, 160.0);
                            ui.set_min_width(sub_w);
                            ui.set_max_width(sub_w);
                            ui.spacing_mut().item_spacing.y = 1.0;
                            let mut ref_checked = !self.second_sub_ui.editable;
                            let second_ref_lbl = self
                                .catalog
                                .get("menu-sub-second-ref")
                                .unwrap_or("Reference only");
                            if styled_menu_checkbox_w(
                                ui,
                                None,
                                None,
                                &mut ref_checked,
                                second_ref_lbl,
                                true,
                                Some(sub_w),
                            )
                            .0
                            {
                                cmd_to_run = Some("subtitle/second/mode_reference");
                                ui.close();
                            }
                            let mut edit_checked = self.second_sub_ui.editable;
                            let edit_lbl = self
                                .catalog
                                .get("menu-sub-second-edit")
                                .unwrap_or("Editable");
                            if styled_menu_checkbox_w(
                                ui,
                                None,
                                None,
                                &mut edit_checked,
                                edit_lbl,
                                true,
                                Some(sub_w),
                            )
                            .0
                            {
                                cmd_to_run = Some("subtitle/second/mode_editable");
                                ui.close();
                            }
                        },
                    );

                    let sec_close_lbl = self
                        .catalog
                        .get("menu-sub-second-close-full")
                        .unwrap_or("Close Second Subtitles");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        None,
                        sec_close_lbl,
                        "",
                        self.second_sub_ui.open,
                        sub_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("subtitle/second/close");
                        ui.close();
                    }
                })
                .response
                .rect,
            );

            // 4. TIMING MENU (Uniform airy spacing)
            self.menu_bar_btn_rects[3] = Some(
                ui.menu_button(self.cached_menu_labels.title(3), |ui| {
                    ui.set_min_width(230.0);
                    ui.spacing_mut().item_spacing.y = 1.0;
                    let shift_lbl = self
                        .catalog
                        .get("menu-time-shift")
                        .unwrap_or("Shift Times...");
                    if styled_menu_item(ui, None, None, shift_lbl, "Ctrl+I", true).clicked() {
                        cmd_to_run = Some("time/shift");
                        ui.close();
                    }
                    let tpp_lbl = self
                        .catalog
                        .get("menu-time-tpp")
                        .unwrap_or("Timing Post-Processor...");
                    if styled_menu_item(ui, None, None, tpp_lbl, "", true).clicked() {
                        cmd_to_run = Some("tool/timing_processor");
                        ui.close();
                    }
                    ui.separator();
                    let jump_lbl = self
                        .catalog
                        .get("menu-time-jump-speech")
                        .unwrap_or("Jump to Next Speech");
                    if styled_menu_item(ui, None, None, jump_lbl, "", true).clicked() {
                        cmd_to_run = Some("timing/jump_to_next_speech");
                        ui.close();
                    }
                })
                .response
                .rect,
            );

            // 5. VIDEO MENU (Uniform airy spacing; Dummy Video, Video Track, HDR Mode, Deinterlace; Zoom <= 100%)
            self.menu_bar_btn_rects[4] = Some(
                ui.menu_button(self.cached_menu_labels.title(4), |ui| {
                    ui.set_min_width(255.0);
                    ui.spacing_mut().item_spacing.y = 1.0;
                    let vopen_lbl = self.catalog.get("menu-vid-open").unwrap_or("Open Video...");
                    if styled_menu_item(ui, None, None, vopen_lbl, "", true).clicked() {
                        cmd_to_run = Some("video/open");
                        ui.close();
                    }
                    let vdummy_lbl = self
                        .catalog
                        .get("menu-vid-dummy")
                        .unwrap_or("Use Dummy Video...");
                    if styled_menu_item(ui, None, None, vdummy_lbl, "", true).clicked() {
                        cmd_to_run = Some("video/open/dummy");
                        ui.close();
                    }
                    let vclose_lbl = self.catalog.get("menu-vid-close").unwrap_or("Close Video");
                    if styled_menu_item(ui, None, None, vclose_lbl, "", true).clicked() {
                        cmd_to_run = Some("video/close");
                        ui.close();
                    }
                    let vtrack_menu_lbl = self
                        .catalog
                        .get("menu-vid-track")
                        .unwrap_or("Video Track");
                    styled_submenu_button(
                        ui,
                        None,
                        None,
                        vtrack_menu_lbl,
                        self.video_tracks.len() > 1,
                        |ui| {
                            ui.set_min_width(260.0);
                            ui.spacing_mut().item_spacing.y = 1.0;
                            for (idx, (stream_idx, label)) in self.video_tracks.iter().enumerate() {
                                let mut checked = self.active_video_track == Some(*stream_idx)
                                    || (self.active_video_track.is_none() && idx == 0);
                                if styled_menu_checkbox(ui, None, None, &mut checked, label, true).0
                                {
                                    self.pending_video_track_select = Some(*stream_idx);
                                    ui.close();
                                }
                            }
                        },
                    );
                    ui.separator();
                    let vjump_lbl = self.catalog.get("menu-vid-jump").unwrap_or("Jump To...");
                    if styled_menu_item(ui, None, None, vjump_lbl, "Ctrl+G", true).clicked() {
                        cmd_to_run = Some("video/jump");
                        ui.close();
                    }
                    let vdet_lbl = self
                        .catalog
                        .get("menu-vid-details")
                        .unwrap_or("Video Details...");
                    if styled_menu_item(ui, None, None, vdet_lbl, "", true).clicked() {
                        cmd_to_run = Some("video/details");
                        ui.close();
                    }
                    let vyc_lbl = self
                        .catalog
                        .get("menu-vid-ycbcr")
                        .unwrap_or("Check YCbCr Matrix...");
                    if styled_menu_item(ui, None, None, vyc_lbl, "", true).clicked() {
                        cmd_to_run = Some("video/ycbcr_check");
                        ui.close();
                    }
                    let detach_lbl = if self.layout_state.detached_video.detached {
                        self.catalog
                            .get("menu-vid-reattach")
                            .unwrap_or("Re-attach Video")
                    } else {
                        self.catalog
                            .get("menu-vid-detach")
                            .unwrap_or("Detach Video")
                    };
                    if styled_menu_item(ui, None, None, detach_lbl, "", true).clicked() {
                        cmd_to_run = Some("video/detach");
                        ui.close();
                    }
                    ui.separator();
                    let hdr_lbl = self
                        .catalog
                        .get("menu-vid-hdr-mode")
                        .unwrap_or("HDR Mode");
                    styled_submenu_button(ui, None, None, hdr_lbl, true, |ui| {
                        ui.set_min_width(195.0);
                        ui.spacing_mut().item_spacing.y = 1.0;
                        for (mode, key, fb, cmd) in [
                            (
                                HdrDisplayMode::Auto,
                                "menu-vid-hdr-auto",
                                "Auto",
                                "video/hdr_mode/auto",
                            ),
                            (
                                HdrDisplayMode::HdrPassthrough,
                                "menu-vid-hdr-passthrough",
                                "HDR Passthrough",
                                "video/hdr_mode/passthrough",
                            ),
                            (
                                HdrDisplayMode::ToneMapSdr,
                                "menu-vid-hdr-tonemap",
                                "Tone-map to SDR",
                                "video/hdr_mode/tone_map",
                            ),
                        ] {
                            let mut checked = self.settings.video.hdr_mode == mode;
                            let lbl = self.catalog.get(key).unwrap_or(fb);
                            if styled_menu_checkbox(ui, None, None, &mut checked, lbl, true).0 {
                                cmd_to_run = Some(cmd);
                                ui.close();
                            }
                        }
                    });
                    let deint_lbl = self
                        .catalog
                        .get("menu-vid-deinterlace")
                        .unwrap_or("Deinterlace");
                    styled_submenu_button(ui, None, None, deint_lbl, true, |ui| {
                        ui.set_min_width(210.0);
                        ui.spacing_mut().item_spacing.y = 1.0;
                        for (mode, key, fb, cmd) in [
                            (
                                DeinterlaceMode::Auto,
                                "menu-vid-deint-auto",
                                "Auto",
                                "video/deinterlace/auto",
                            ),
                            (
                                DeinterlaceMode::TopFieldFirst,
                                "menu-vid-deint-tff",
                                "Top Field First (TFF)",
                                "video/deinterlace/tff",
                            ),
                            (
                                DeinterlaceMode::BottomFieldFirst,
                                "menu-vid-deint-bff",
                                "Bottom Field First (BFF)",
                                "video/deinterlace/bff",
                            ),
                            (
                                DeinterlaceMode::Off,
                                "menu-vid-deint-off",
                                "Off",
                                "video/deinterlace/off",
                            ),
                        ] {
                            let mut checked = self.settings.video.deinterlace_mode == mode;
                            let lbl = self.catalog.get(key).unwrap_or(fb);
                            if styled_menu_checkbox(ui, None, None, &mut checked, lbl, true).0 {
                                cmd_to_run = Some(cmd);
                                ui.close();
                            }
                        }
                    });
                    ui.separator();
                    let kf_open_lbl = self
                        .catalog
                        .get("menu-vid-kf-open")
                        .unwrap_or("Open Keyframes...");
                    if styled_menu_item(ui, None, None, kf_open_lbl, "", true).clicked() {
                        cmd_to_run = Some("video/keyframes/open");
                        ui.close();
                    }
                    let kf_save_lbl = self
                        .catalog
                        .get("menu-vid-kf-save")
                        .unwrap_or("Save Keyframes...");
                    if styled_menu_item(
                        ui,
                        None,
                        None,
                        kf_save_lbl,
                        "",
                        !self.loaded_keyframes.is_empty(),
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("video/keyframes/save");
                        ui.close();
                    }
                    let kf_close_lbl = self
                        .catalog
                        .get("menu-vid-kf-close")
                        .unwrap_or("Close Keyframes");
                    if styled_menu_item(
                        ui,
                        None,
                        None,
                        kf_close_lbl,
                        "",
                        !self.loaded_keyframes.is_empty() || self.keyframes_path.is_some(),
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("video/keyframes/close");
                        ui.close();
                    }
                    ui.separator();
                    let tc_open_lbl = self
                        .catalog
                        .get("menu-vid-tc-open")
                        .unwrap_or("Open Timecodes...");
                    if styled_menu_item(ui, None, None, tc_open_lbl, "", true).clicked() {
                        cmd_to_run = Some("video/timecodes/open");
                        ui.close();
                    }
                    let tc_save_lbl = self
                        .catalog
                        .get("menu-vid-tc-save")
                        .unwrap_or("Save Timecodes...");
                    if styled_menu_item(ui, None, None, tc_save_lbl, "", true).clicked() {
                        cmd_to_run = Some("video/timecodes/save");
                        ui.close();
                    }
                    let tc_close_lbl = self
                        .catalog
                        .get("menu-vid-tc-close")
                        .unwrap_or("Close Timecodes");
                    if styled_menu_item(ui, None, None, tc_close_lbl, "", true).clicked() {
                        cmd_to_run = Some("video/timecodes/close");
                        ui.close();
                    }
                    ui.separator();
                    let zfit_lbl = self.catalog.get("menu-vid-zoom-fit").unwrap_or("Zoom Fit");
                    if styled_menu_item(ui, None, None, zfit_lbl, "", true).clicked() {
                        self.video.zoom_mode = ui_video::ZoomMode::Fit;
                        self.video_split = VideoSplit::Auto;
                        ui.close();
                    }
                    let zoom_pfx = self.catalog.get("menu-vid-zoom-prefix").unwrap_or("Zoom");
                    for (tenths, label) in [
                        (250u16, "25%"),
                        (375, "37.5%"),
                        (500, "50%"),
                        (750, "75%"),
                        (1000, "100%"),
                    ] {
                        let row_lbl = format!("{zoom_pfx} {label}");
                        if styled_menu_item(ui, None, None, &row_lbl, "", true).clicked() {
                            self.video.zoom_tenths = tenths;
                            self.video.zoom_mode = ui_video::ZoomMode::Fixed;
                            self.video_split = VideoSplit::Auto;
                            ui.close();
                        }
                    }
                    ui.separator();
                    let mut sd_enabled = self.settings.video.scene_detection;
                    let sd_lbl = self
                        .catalog
                        .get("menu-vid-scene-detect")
                        .unwrap_or("Background Scene Detection");
                    if styled_menu_checkbox(ui, None, None, &mut sd_enabled, sd_lbl, true).0 {
                        cmd_to_run = Some("video/scene_detection/toggle");
                        ui.close();
                    }
                    let align_lbl = self
                        .catalog
                        .get("menu-vid-align")
                        .unwrap_or("Align Subtitle to Video");
                    if styled_menu_item(ui, None, None, align_lbl, "", true).clicked() {
                        cmd_to_run = Some("video/align");
                        ui.close();
                    }
                })
                .response
                .rect,
            );

            // 6. AUDIO MENU (Uniform airy spacing)
            self.menu_bar_btn_rects[5] = Some(
                ui.menu_button(self.cached_menu_labels.title(5), |ui| {
                ui.set_min_width(235.0);
                ui.spacing_mut().item_spacing.y = 1.0;
                let aopen_lbl = self.catalog.get("menu-aud-open").unwrap_or("Open Audio...");
                if styled_menu_item(ui, None, None, aopen_lbl, "", true).clicked() {
                    cmd_to_run = Some("audio/open");
                    ui.close();
                }
                let aclose_lbl = self.catalog.get("menu-aud-close").unwrap_or("Close Audio");
                if styled_menu_item(ui, None, None, aclose_lbl, "", true).clicked() {
                    cmd_to_run = Some("audio/close");
                    ui.close();
                }
                let track_menu_lbl = self.catalog.get("menu-aud-track").unwrap_or("Audio Track");
                styled_submenu_button(
                    ui,
                    None,
                    None,
                    track_menu_lbl,
                    self.audio_tracks.len() > 1,
                    |ui| {
                        ui.set_min_width(280.0);
                        ui.spacing_mut().item_spacing.y = 1.0;
                        for (idx, (stream_idx, label)) in self.audio_tracks.iter().enumerate() {
                            let mut checked = self.active_audio_track == Some(*stream_idx)
                                || (self.active_audio_track.is_none() && idx == 0);
                            if styled_menu_checkbox(ui, None, None, &mut checked, label, true).0 {
                                self.pending_audio_track_select = Some(*stream_idx);
                                ui.close();
                            }
                        }
                    },
                );
                ui.separator();
                let wf_lbl = self
                    .catalog
                    .get("menu-aud-waveform")
                    .unwrap_or("Waveform Mode");
                if styled_menu_item(ui, None, None, wf_lbl, "", true).clicked() {
                    self.audio.spectrum_mode = false;
                    ui.close();
                }
                let sp_lbl = self
                    .catalog
                    .get("menu-aud-spectrum")
                    .unwrap_or("Spectrum Mode");
                if styled_menu_item(ui, None, None, sp_lbl, "", true).clicked() {
                    self.audio.spectrum_mode = true;
                    ui.close();
                }
                ui.separator();
                let mut kara_checked = self.audio.karaoke_mode;
                let kara_lbl = self
                    .catalog
                    .get("menu-aud-karaoke")
                    .unwrap_or("Toggle Karaoke Mode");
                if styled_menu_checkbox(ui, None, None, &mut kara_checked, kara_lbl, true).0 {
                    self.audio.karaoke_mode = kara_checked;
                    ui.close();
                }
                ui.separator();
                let spd_menu_lbl = self
                    .catalog
                    .get("menu-playback-speed")
                    .unwrap_or("Playback Speed");
                styled_submenu_button(ui, None, None, spd_menu_lbl, true, |ui| {
                    ui.set_min_width(195.0);
                    ui.spacing_mut().item_spacing.y = 1.0;
                    let up_lbl = self
                        .catalog
                        .get("menu-playback-speed-up")
                        .unwrap_or("Speed Up");
                    if styled_menu_item(ui, None, None, up_lbl, "Ctrl+]", true).clicked() {
                        cmd_to_run = Some("playback/speed_up");
                        ui.close();
                    }
                    let dn_lbl = self
                        .catalog
                        .get("menu-playback-speed-down")
                        .unwrap_or("Speed Down");
                    if styled_menu_item(ui, None, None, dn_lbl, "Ctrl+[", true).clicked() {
                        cmd_to_run = Some("playback/speed_down");
                        ui.close();
                    }
                    let rs_lbl = self
                        .catalog
                        .get("menu-playback-speed-reset")
                        .unwrap_or("Reset Speed (1.0x)");
                    if styled_menu_item(ui, None, None, rs_lbl, "Ctrl+0", true).clicked() {
                        cmd_to_run = Some("playback/speed_reset");
                        ui.close();
                    }
                });
                let eq_lbl = self
                    .catalog
                    .get("menu-audio-equalizer")
                    .unwrap_or("Audio Equalizer...");
                if styled_menu_item(ui, None, None, eq_lbl, "", true).clicked() {
                    cmd_to_run = Some("audio/equalizer");
                    ui.close();
                }
            })
            .response
            .rect,
        );

            // 7. AUTOMATION MENU (Uniform airy spacing)
            self.menu_bar_btn_rects[6] = Some(
                ui.menu_button(self.cached_menu_labels.title(6), |ui| {
                ui.set_min_width(240.0);
                ui.spacing_mut().item_spacing.y = 1.0;
                let kt_lbl = self
                    .catalog
                    .get("menu-auto-kara-templater")
                    .unwrap_or("Apply Karaoke Template...");
                if styled_menu_item(ui, None, None, kt_lbl, "", true).clicked() {
                    cmd_to_run = Some("automation/kara_templater");
                    ui.close();
                }
                let td_lbl = self
                    .catalog
                    .get("menu-auto-doctor")
                    .unwrap_or("Template Doctor...");
                if styled_menu_item(ui, None, None, td_lbl, "", true).clicked() {
                    cmd_to_run = Some("automation/template_doctor");
                    ui.close();
                }
            })
            .response
            .rect,
        );

            // 8. VIEW MENU (Uniform airy spacing)
            let mut next_theme: Option<ThemeSpec> = None;
            let mut next_locale: Option<Locale> = None;
            self.menu_bar_btn_rects[7] = Some(
                ui.menu_button(self.cached_menu_labels.title(7), |ui| {
                ui.set_min_width(225.0);
                ui.spacing_mut().item_spacing.y = 1.0;
                let view_full_lbl = self.catalog.get("menu-view-full").unwrap_or("Full View");
                if styled_menu_item(ui, None, None, view_full_lbl, "", true).clicked() {
                    cmd_to_run = Some("app/display/full");
                    ui.close();
                }
                let view_video_subs_lbl = self
                    .catalog
                    .get("menu-view-standard")
                    .unwrap_or("Video & Subs");
                if styled_menu_item(ui, None, None, view_video_subs_lbl, "", true).clicked() {
                    cmd_to_run = Some("app/display/standard");
                    ui.close();
                }
                let view_audio_subs_lbl = self
                    .catalog
                    .get("menu-view-audio-subs")
                    .unwrap_or("Audio & Subs");
                if styled_menu_item(ui, None, None, view_audio_subs_lbl, "", true).clicked() {
                    cmd_to_run = Some("app/display/audio_subs");
                    ui.close();
                }
                let view_subs_only_lbl = self.catalog.get("menu-view-subs").unwrap_or("Subs Only");
                if styled_menu_item(ui, None, None, view_subs_only_lbl, "", true).clicked() {
                    cmd_to_run = Some("app/display/subs");
                    ui.close();
                }
                ui.separator();
                let cur_filter = self.grid.model.line_filter();
                let filter_menu_lbl = self
                    .catalog
                    .get("menu-view-line-filter")
                    .unwrap_or("Line Filter");
                styled_submenu_button(ui, None, None, filter_menu_lbl, true, |ui| {
                    ui.set_min_width(180.0);
                    ui.spacing_mut().item_spacing.y = 1.0;
                    let mut all_chk = cur_filter == ui_grid::LineFilter::All;
                    let all_lbl = self
                        .catalog
                        .get("menu-view-line-filter-all")
                        .unwrap_or("All Lines");
                    if styled_menu_checkbox(ui, None, None, &mut all_chk, all_lbl, true).0 {
                        cmd_to_run = Some("view/filter/all");
                        ui.close();
                    }
                    let mut dlg_chk = cur_filter == ui_grid::LineFilter::Dialogue;
                    let dlg_lbl = self
                        .catalog
                        .get("menu-view-line-filter-dialogue")
                        .unwrap_or("Dialogue Only");
                    if styled_menu_checkbox(ui, None, None, &mut dlg_chk, dlg_lbl, true).0 {
                        cmd_to_run = Some("view/filter/dialogue");
                        ui.close();
                    }
                    let mut kara_chk = cur_filter == ui_grid::LineFilter::Karaoke;
                    let kara_lbl = self
                        .catalog
                        .get("menu-view-line-filter-karaoke")
                        .unwrap_or("Karaoke Only");
                    if styled_menu_checkbox(ui, None, None, &mut kara_chk, kara_lbl, true).0 {
                        cmd_to_run = Some("view/filter/karaoke");
                        ui.close();
                    }
                });
                let presets_lbl = self
                    .catalog
                    .get("menu-view-layout-presets")
                    .unwrap_or("Layout Presets");
                styled_submenu_button(ui, None, None, presets_lbl, true, |ui| {
                    ui.set_min_width(210.0);
                    ui.spacing_mut().item_spacing.y = 1.0;
                    let names: Vec<(String, bool)> = self
                        .layout_presets
                        .presets
                        .iter()
                        .map(|p| (p.name.clone(), p.builtin))
                        .collect();
                    let del_lbl = self.catalog.get("btn-delete").unwrap_or("Delete");
                    for (name, builtin) in names {
                        ui.horizontal(|ui| {
                            let active = self.layout_presets.active_preset == name;
                            if ui.selectable_label(active, &name).clicked() {
                                let _ = self
                                    .layout_presets
                                    .apply_preset(&name, &mut self.layout_state);
                                ui.close();
                            }
                            if !builtin && ui.small_button(del_lbl).clicked() {
                                let _ = self.layout_presets.delete_preset(&name);
                            }
                        });
                    }
                    ui.separator();
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.layout_presets.new_preset_name)
                                .hint_text(
                                    self.catalog
                                        .get("menu-view-preset-hint")
                                        .unwrap_or("Preset name..."),
                                )
                                .desired_width(110.0),
                        );
                        if ui
                            .button(self.catalog.get("btn-save").unwrap_or("Save"))
                            .clicked()
                        {
                            let n = self.layout_presets.new_preset_name.clone();
                            if self.layout_presets.save_preset(&n, self.layout_state) {
                                self.layout_presets.new_preset_name.clear();
                            }
                        }
                    });
                    let rst_lbl = self
                        .catalog
                        .get("menu-view-reset-layout")
                        .unwrap_or("Reset Classic 3.2.2");
                    if styled_menu_item(ui, None, None, rst_lbl, "", true).clicked() {
                        cmd_to_run = Some("app/layout/reset");
                        ui.close();
                    }
                });
                ui.separator();
                let theme_lbl = self.catalog.get("menu-view-theme").unwrap_or("Theme");
                styled_submenu_button(ui, None, None, theme_lbl, true, |ui| {
                    ui.set_min_width(195.0);
                    ui.spacing_mut().item_spacing.y = 1.0;
                    let light_lbl = self.catalog.get("theme-light").unwrap_or("Light");
                    if styled_menu_item(ui, None, None, light_lbl, "", true).clicked() {
                        self.settings.appearance.theme_mode = ThemeMode::Light;
                        next_theme = Some(ThemeSpec::Light);
                        ui.close();
                    }
                    let dark_lbl = self.catalog.get("theme-dark").unwrap_or("Dark");
                    if styled_menu_item(ui, None, None, dark_lbl, "", true).clicked() {
                        self.settings.appearance.theme_mode = ThemeMode::Dark;
                        next_theme = Some(ThemeSpec::Dark);
                        ui.close();
                    }
                    let eye_light_lbl = self
                        .catalog
                        .get("theme-eye-light")
                        .unwrap_or("Eye Comfort Light");
                    if styled_menu_item(ui, None, None, eye_light_lbl, "", true).clicked() {
                        self.settings.appearance.theme_mode = ThemeMode::EyeComfortLight;
                        next_theme = Some(ThemeSpec::EyeComfort {
                            base: BaseTheme::Light,
                            strength: self.settings.appearance.eye_comfort_strength,
                        });
                        ui.close();
                    }
                    let eye_dark_lbl = self
                        .catalog
                        .get("theme-eye-dark")
                        .unwrap_or("Eye Comfort Dark");
                    if styled_menu_item(ui, None, None, eye_dark_lbl, "", true).clicked() {
                        self.settings.appearance.theme_mode = ThemeMode::EyeComfortDark;
                        next_theme = Some(ThemeSpec::EyeComfort {
                            base: BaseTheme::Dark,
                            strength: self.settings.appearance.eye_comfort_strength,
                        });
                        ui.close();
                    }
                    ui.separator();
                    let mut strength = self.settings.appearance.eye_comfort_strength;
                    if ui
                        .add(
                            egui::Slider::new(&mut strength, 0..=100)
                                .text(
                                    self.catalog
                                        .get("theme-eye-comfort")
                                        .unwrap_or("Eye Comfort"),
                                )
                                .suffix("%"),
                        )
                        .changed()
                    {
                        self.settings.appearance.eye_comfort_strength = strength;
                        if let ThemeSpec::EyeComfort { base, .. } = self.theme.spec() {
                            next_theme = Some(ThemeSpec::EyeComfort { base, strength });
                        }
                    }
                });
                let lang_lbl = self.catalog.get("menu-view-language").unwrap_or("Language");
                styled_submenu_button(ui, None, None, lang_lbl, true, |ui| {
                    ui.set_min_width(160.0);
                    ui.spacing_mut().item_spacing.y = 1.0;
                    if styled_menu_item(ui, None, None, "English", "", true).clicked() {
                        next_locale = Some(Locale::En);
                        ui.close();
                    }
                    if styled_menu_item(ui, None, None, "Tiếng Việt", "", true).clicked() {
                        next_locale = Some(Locale::Vi);
                        ui.close();
                    }
                });
                ui.separator();
                let hk_lbl = self
                    .catalog
                    .get("menu-view-hotkeys")
                    .unwrap_or("Hotkeys...");
                if styled_menu_item(ui, None, None, hk_lbl, "", true).clicked() {
                    cmd_to_run = Some("app/hotkeys");
                    ui.close();
                }
                let opt_lbl = self
                    .catalog
                    .get("menu-view-options")
                    .unwrap_or("Preferences...");
                if styled_menu_item(ui, None, None, opt_lbl, "", true).clicked() {
                    cmd_to_run = Some("app/options");
                    ui.close();
                }
            })
            .response
            .rect,
        );

            // 9. HELP MENU (Uniform airy spacing)
            self.menu_bar_btn_rects[8] = Some(
                ui.menu_button(self.cached_menu_labels.title(8), |ui| {
                ui.set_min_width(200.0);
                ui.spacing_mut().item_spacing.y = 1.0;
                let log_lbl = self.catalog.get("log-title").unwrap_or("Event Log");
                if styled_menu_item(ui, None, None, log_lbl, "", true).clicked() {
                    cmd_to_run = Some("app/log");
                    ui.close();
                }
                let about_lbl = self.catalog.get("menu-help-about").unwrap_or("About");
                if styled_menu_item(ui, None, None, about_lbl, "", true).clicked() {
                    cmd_to_run = Some("app/about");
                    ui.close();
                }
            })
            .response
            .rect,
        );

            if let Some(spec) = next_theme {
                self.set_theme(spec);
            }
            if let Some(loc) = next_locale {
                self.set_locale(loc);
            }
            if let Some((path, exists)) = recent_clicked {
                if exists {
                    self.file_menu.pending_recent_open = Some(path);
                    if !self.try_handle_file_menu_command("subtitle/open/recent") {
                        self.pending_commands
                            .push("subtitle/open/recent".to_owned());
                    }
                } else {
                    self.file_menu.remove_recent(&path);
                    let path_str = path.display().to_string();
                    let mut msg = String::new();
                    if !self.catalog.format_into(
                        "menu-file-recent-missing",
                        &[("path", &path_str)],
                        &mut msg,
                    ) {
                        msg = format!("File not found on disk: {path_str}");
                    }
                    self.status_message = msg;
                }
            }
            if let Some(cmd) = cmd_to_run
                && !self.try_handle_file_menu_command(cmd)
            {
                self.execute_command(cmd);
            }
        });
    }
}
