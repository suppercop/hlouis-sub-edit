//! Virtualised rendering for [`SubtitleGridState`].

use super::{
    Align, Arc, CELL_LEFT_PAD, CachedGridRowGalleys, CachedHeaderGalley, CachedRow,
    CachedSecondRowGalley, Catalog, ClippedCellGalley, Color32, CutGalley, FontId, GridAction,
    GridColumn, GridDisplayConfig, HiddenTagMarker, Key, KeyNav, Layout, LineFilter, MenuIcon,
    Palette, Popup, PopupAnchor, PopupKind, Pos2, Rect, ScriptFile, ScrollArea, Sense,
    SetOpenCommand, Shape, Stroke, SubtitleGridState, Ui, Vec2, a11y,
    fast_ascii::is_printable_ascii, fill_spell_underlines, format_ass_time_bytes, format_i32_bytes,
    format_u32_bytes, is_light_color32, is_light_palette, marker_advance, marker_diameter,
    marker_text_job, one_px_stroke, populate_marker_xs, push_tag_marker_shapes, rgba, snap_px,
    snap_rect_px,
};
use egui::containers::menu::{MenuConfig, MenuState, SubMenu, SubMenuButton};
use egui::{
    CornerRadius, FocusDirection, Frame, PointerButton, PopupCloseBehavior, RectAlign, Response,
    Role, TextStyle, TextureId, UiKind, UiStackInfo, WidgetInfo,
};

/// Returns `src` (a one-line Style / Actor / Effect name) cut to `max_w` on a whole glyph with a
/// trailing "…" (W22 D19). Cached per (`src`, width): a miss lays out once, a hit is a pointer
/// compare, so the grid frame pays nothing per cell after the first frame.
fn cut_name_galley(
    ctx: &egui::Context,
    cache: &mut Vec<CutGalley>,
    src: &Arc<egui::Galley>,
    max_w: f32,
) -> Arc<egui::Galley> {
    let width_bits = max_w.to_bits();
    if let Some(e) = cache
        .iter()
        .find(|e| e.width_bits == width_bits && Arc::ptr_eq(&e.src, src))
    {
        return Arc::clone(&e.cut);
    }
    let mut job = (*src.job).clone();
    job.wrap = egui::text::TextWrapping {
        max_width: max_w.max(0.0),
        max_rows: 1,
        break_anywhere: true,
        overflow_character: Some('\u{2026}'),
    };
    let cut = ctx.fonts_mut(|f| f.layout_job(job));
    if cache.len() >= 128 {
        cache.clear();
    }
    cache.push(CutGalley {
        src: Arc::clone(src),
        width_bits,
        cut: Arc::clone(&cut),
    });
    cut
}

/// Blends an alpha-pre-specified palette tint over opaque `bg` (`0` allocations).
#[inline]
#[must_use]
fn blend_tint_over(bg: Color32, tint: theme::Rgba8) -> Color32 {
    let a = u16::from(tint.a);
    let inv = 255 - a;
    #[allow(clippy::cast_possible_truncation)]
    Color32::from_rgb(
        ((u16::from(bg.r()) * inv + u16::from(tint.r) * a + 127) / 255) as u8,
        ((u16::from(bg.g()) * inv + u16::from(tint.g) * a + 127) / 255) as u8,
        ((u16::from(bg.b()) * inv + u16::from(tint.b) * a + 127) / 255) as u8,
    )
}

const GRID_CTX_ROW_HEIGHT: f32 = 23.0;
const GRID_CTX_LEFT_PAD: f32 = 8.0;
const GRID_CTX_ICON_SIZE: f32 = 16.0;
const GRID_CTX_ICON_GAP: f32 = 11.0;
const GRID_CTX_TEXT_LEFT: f32 = GRID_CTX_LEFT_PAD + GRID_CTX_ICON_SIZE + GRID_CTX_ICON_GAP;
const GRID_CTX_SHORTCUT_GAP: f32 = 12.0;
const GRID_CTX_RIGHT_PAD: f32 = 8.0;
const GRID_CTX_MAIN_ROW_COUNT: usize = 21;
const GRID_CTX_MAIN_SEP_COUNT: usize = 6;
const GRID_CTX_SEP_HEIGHT: f32 = 6.0;
const MENU_ICON_PAD_PX: usize = 2;

#[cold]
#[inline(never)]
fn build_fold_tri_mesh(
    mx: f32,
    my: f32,
    collapsed: bool,
    color: Color32,
    ppp: f32,
    feathering: bool,
) -> Arc<egui::Mesh> {
    let pts = if collapsed {
        vec![
            Pos2::new(mx - 2.5, my - 3.5),
            Pos2::new(mx + 3.0, my),
            Pos2::new(mx - 2.5, my + 3.5),
        ]
    } else {
        vec![
            Pos2::new(mx - 3.5, my - 2.0),
            Pos2::new(mx + 3.5, my - 2.0),
            Pos2::new(mx, my + 3.0),
        ]
    };
    let opts = egui::epaint::TessellationOptions {
        feathering,
        ..Default::default()
    };
    let mut tess = egui::epaint::Tessellator::new(ppp, opts, [1, 1], Vec::new());
    let mut clipped = Vec::new();
    tess.tessellate_clipped_shape(
        egui::epaint::ClippedShape::new(
            Rect::EVERYTHING,
            Shape::convex_polygon(pts, color, Stroke::NONE),
        ),
        &mut clipped,
    );
    let mut mesh = egui::Mesh::default();
    for prim in clipped {
        if let egui::epaint::Primitive::Mesh(m) = prim.primitive {
            mesh.append(m);
        }
    }
    Arc::new(mesh)
}

#[inline]
fn grid_menu_icon_uv(icon: MenuIcon, ppp: f32) -> Rect {
    let safe_ppp = if ppp.is_finite() {
        ppp.clamp(0.5, 8.0)
    } else {
        1.0
    };
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let inner_px = ((18.0 * safe_ppp).round() as usize).clamp(18, 56);
    icon.uv_inset(inner_px + MENU_ICON_PAD_PX * 2)
}

#[allow(clippy::too_many_arguments)]
fn paint_grid_ctx_row(
    ui: &mut Ui,
    tex_id: Option<TextureId>,
    icon: Option<MenuIcon>,
    label: &str,
    shortcut: &str,
    enabled: bool,
    is_open: bool,
    is_submenu: bool,
    fixed_w: f32,
) -> Response {
    let ppp = ui.ctx().pixels_per_point();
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
    let label_galley =
        ui.fonts_mut(|f| f.layout_no_wrap(label.to_owned(), font_id.clone(), text_col));
    let shortcut_galley = if shortcut.is_empty() {
        None
    } else {
        Some(ui.fonts_mut(|f| f.layout_no_wrap(shortcut.to_owned(), font_id.clone(), shortcut_col)))
    };

    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (raw_rect, resp) = ui.allocate_exact_size(Vec2::new(fixed_w, GRID_CTX_ROW_HEIGHT), sense);
    resp.widget_info(|| WidgetInfo::labeled(Role::Button, enabled, label));

    if ui.is_rect_visible(raw_rect) {
        let rect = snap_rect_px(raw_rect, ppp);
        let painter = ui.painter();
        if enabled && (resp.hovered() || resp.has_focus() || is_open) {
            let bg = if is_open || resp.is_pointer_button_down_on() {
                ui.visuals().widgets.open.weak_bg_fill
            } else {
                ui.visuals().widgets.hovered.weak_bg_fill
            };
            painter.rect_filled(rect, CornerRadius::same(3), bg);
        }
        let icon_rect = snap_rect_px(
            Rect::from_min_size(
                Pos2::new(
                    rect.left() + GRID_CTX_LEFT_PAD,
                    rect.center().y - GRID_CTX_ICON_SIZE * 0.5,
                ),
                Vec2::splat(GRID_CTX_ICON_SIZE),
            ),
            ppp,
        );
        if let (Some(tid), Some(ic)) = (tex_id, icon) {
            let tint = if enabled {
                Color32::WHITE
            } else {
                Color32::from_rgba_unmultiplied(255, 255, 255, 105)
            };
            painter.image(tid, icon_rect, grid_menu_icon_uv(ic, ppp), tint);
        }

        let trailing_w = if is_submenu {
            12.0
        } else if let Some(ref sg) = shortcut_galley {
            sg.size().x
        } else {
            0.0
        };
        let trailing_gap = if trailing_w > 0.0 {
            GRID_CTX_SHORTCUT_GAP
        } else {
            0.0
        };
        let label_max_x = (rect.right() - GRID_CTX_RIGHT_PAD - trailing_w - trailing_gap)
            .max(rect.left() + GRID_CTX_TEXT_LEFT + 16.0);
        let label_clip = Rect::from_min_max(
            Pos2::new(rect.left() + GRID_CTX_TEXT_LEFT, rect.top()),
            Pos2::new(label_max_x, rect.bottom()),
        );
        let label_pos = Pos2::new(
            snap_px(rect.left() + GRID_CTX_TEXT_LEFT, ppp),
            snap_px(rect.center().y - label_galley.size().y * 0.5, ppp),
        );
        painter
            .with_clip_rect(painter.clip_rect().intersect(label_clip))
            .galley(label_pos, label_galley, text_col);

        if is_submenu {
            let arrow_rect = Rect::from_center_size(
                Pos2::new(rect.right() - GRID_CTX_RIGHT_PAD - 4.0, rect.center().y),
                Vec2::splat(10.0),
            );
            painter.add(SubMenuButton::arrow_shape(arrow_rect, text_col));
        } else if let Some(sg) = shortcut_galley {
            let sx = snap_px(rect.right() - GRID_CTX_RIGHT_PAD - sg.size().x, ppp);
            let sy = snap_px(rect.center().y - sg.size().y * 0.5, ppp);
            painter.galley(Pos2::new(sx, sy), sg, shortcut_col);
        }
    }
    resp
}

fn submenu_alignment(
    ui: &Ui,
    response: &egui::Response,
    gap: f32,
    fallback_sub_w: f32,
) -> (RectAlign, &'static [RectAlign]) {
    let content_rect = ui.ctx().content_rect();
    let btn_global = ui
        .ctx()
        .layer_transform_to_global(response.layer_id)
        .map_or(response.interact_rect, |t| t * response.interact_rect);
    let est_sub_w = Popup::from_response(response)
        .id(SubMenu::id_from_widget_id(response.id))
        .get_expected_size()
        .map_or(fallback_sub_w, |sz| sz.x);
    let right_space = content_rect.right() - btn_global.right() - gap;
    let left_space = btn_global.left() - content_rect.left() - gap;
    if right_space >= est_sub_w || right_space >= left_space {
        (
            RectAlign::RIGHT_START,
            &[
                RectAlign::LEFT_START,
                RectAlign::RIGHT_END,
                RectAlign::LEFT_END,
            ],
        )
    } else {
        (
            RectAlign::LEFT_START,
            &[
                RectAlign::RIGHT_START,
                RectAlign::LEFT_END,
                RectAlign::RIGHT_END,
            ],
        )
    }
}

#[allow(clippy::too_many_arguments)]
fn compute_submenu_open_state(
    ui: &mut Ui,
    btn_resp: &egui::Response,
    menu_id: egui::Id,
    sub_id: egui::Id,
    open_item: Option<egui::Id>,
    is_hovered: bool,
) -> (bool, Option<bool>) {
    let is_any_open = open_item.is_some();
    let mut is_open = open_item == Some(sub_id);
    let was_open = is_open;
    let mut set_open = None;

    let clicked = btn_resp.clicked();
    let clicked_by_pointer = btn_resp.clicked_by(PointerButton::Primary);
    let clicked_by_kbd = clicked && !clicked_by_pointer;
    let focused = btn_resp.enabled() && btn_resp.has_focus();
    let arrow_right = focused && ui.input(|i| i.key_pressed(Key::ArrowRight));
    if arrow_right {
        ui.memory_mut(|mem| mem.move_focus(FocusDirection::None));
    }
    let enter = arrow_right || (focused && clicked_by_kbd);
    if is_open && clicked_by_kbd && !enter {
        set_open = Some(false);
        is_open = false;
    }
    if btn_resp.enabled() && (enter || (!was_open && clicked) || (is_hovered && !is_any_open)) {
        set_open = Some(true);
        is_open = true;
        MenuState::from_id(ui.ctx(), menu_id, |state| {
            state.open_item = None;
        });
    }
    (is_open, set_open)
}

#[allow(clippy::struct_excessive_bools)]
#[derive(Clone, Copy)]
struct SubmenuPopupFlags {
    btn_clicked: bool,
    is_hovered: bool,
    is_hovering_menu: bool,
    is_open: bool,
}

#[allow(clippy::too_many_arguments)]
fn handle_submenu_popup_events(
    ui: &mut Ui,
    sub_id: egui::Id,
    flags: SubmenuPopupFlags,
    menu_config: &MenuConfig,
    menu_root_response: &egui::Response,
    popup_response: &egui::InnerResponse<()>,
    set_open: &mut Option<bool>,
) {
    let is_deepest_submenu = MenuState::is_deepest_open_sub_menu(ui.ctx(), sub_id);
    let clicked_outside = is_deepest_submenu
        && popup_response.response.clicked_elsewhere()
        && menu_root_response.clicked_elsewhere();
    let hover_pos = ui.ctx().pointer_hover_pos();
    let clicked_inside = is_deepest_submenu
        && !flags.btn_clicked
        && ui.ctx().input(|i| i.pointer.any_click())
        && hover_pos.is_some_and(|pos| popup_response.response.interact_rect.contains(pos));

    let click_close = match menu_config.close_behavior {
        PopupCloseBehavior::CloseOnClick => clicked_outside || clicked_inside,
        PopupCloseBehavior::CloseOnClickOutside => clicked_outside,
        PopupCloseBehavior::IgnoreClicks => false,
    };
    if click_close {
        *set_open = Some(false);
        ui.close();
    }
    let is_moving_towards_rect = ui.input(|i| {
        i.pointer
            .is_moving_towards_rect(&popup_response.response.rect)
    });
    if is_moving_towards_rect {
        ui.request_repaint();
    }
    let hovering_other = flags.is_open
        && !flags.is_hovered
        && !popup_response.response.contains_pointer()
        && !is_moving_towards_rect
        && flags.is_hovering_menu;
    if popup_response.response.should_close() {
        ui.close();
    }
    if hovering_other {
        *set_open = Some(false);
    }
    if ui.will_parent_close() {
        ui.data_mut(egui::util::IdTypeMap::remove_by_type::<MenuState>);
    }
}

#[allow(clippy::too_many_arguments)]
fn show_grid_ctx_submenu(
    ui: &mut Ui,
    tex_id: Option<TextureId>,
    icon: Option<MenuIcon>,
    label: &str,
    fixed_w: f32,
    fallback_sub_w: f32,
    submenu_contains_ptr: &mut bool,
    content: impl FnOnce(&mut Ui),
) {
    let next_id = ui.next_auto_id();
    let is_open_now = MenuState::from_ui(ui, |state, _| {
        state.open_item == Some(SubMenu::id_from_widget_id(next_id))
    });
    let btn_resp = paint_grid_ctx_row(
        ui,
        tex_id,
        icon,
        label,
        "",
        true,
        is_open_now,
        true,
        fixed_w,
    );

    let measurement_frame = Frame::menu(ui.style());
    let id = SubMenu::id_from_widget_id(btn_resp.id);
    let (open_item, menu_id) =
        MenuState::from_ui(ui, |state, stack| (state.open_item, stack.unique_id));
    MenuState::mark_shown(ui.ctx(), menu_id);

    let parent_config = MenuConfig::find(ui);
    let menu_config = MenuConfig::new()
        .close_behavior(parent_config.close_behavior)
        .style(parent_config.style)
        .submenu_gap(parent_config.submenu_gap);

    let Some(menu_root_response) = ui.ctx().read_response(menu_id) else {
        return;
    };
    let hover_pos = ui.ctx().pointer_hover_pos();
    let menu_rect = menu_root_response.rect - measurement_frame.total_margin();
    let is_hovering_menu = hover_pos.is_some_and(|pos| {
        ui.ctx().layer_id_at(pos) == Some(menu_root_response.layer_id) && menu_rect.contains(pos)
    });
    let button_rect = btn_resp.rect.expand2(ui.style().spacing.item_spacing / 2.0);
    let is_hovered = hover_pos.is_some_and(|pos| button_rect.contains(pos));

    let (is_open, mut set_open) =
        compute_submenu_open_state(ui, &btn_resp, menu_id, id, open_item, is_hovered);

    let gap = measurement_frame.total_margin().sum().x * 0.5 + menu_config.submenu_gap;
    let mut response = btn_resp.clone();
    response.interact_rect = response.interact_rect.expand2(Vec2::new(
        0.0,
        measurement_frame.total_margin().sum().y * 0.5,
    ));

    let (primary_align, horiz_alts) = submenu_alignment(ui, &response, gap, fallback_sub_w);
    let popup_response = Popup::from_response(&response)
        .id(id)
        .kind(PopupKind::Menu)
        .open(is_open)
        .align(primary_align)
        .align_alternatives(horiz_alts)
        .layout(Layout::top_down_justified(Align::Min))
        .gap(gap)
        .style(menu_config.style.clone())
        .close_behavior(PopupCloseBehavior::IgnoreClicks)
        .info(
            UiStackInfo::new(UiKind::Menu)
                .with_tag_value(MenuConfig::MENU_CONFIG_TAG, menu_config.clone()),
        )
        .show(|ui| {
            MenuState::mark_shown(ui.ctx(), id);
            if btn_resp.clicked() || btn_resp.is_pointer_button_down_on() {
                ui.ctx().move_to_top(ui.layer_id());
            }
            content(ui);
        });

    if let Some(popup_response) = &popup_response {
        if let Some(pos) = ui.ctx().input(|i| {
            i.pointer
                .press_origin()
                .or_else(|| i.pointer.interact_pos())
                .or_else(|| i.pointer.latest_pos())
        }) && popup_response.response.interact_rect.contains(pos)
        {
            *submenu_contains_ptr = true;
        }
        handle_submenu_popup_events(
            ui,
            id,
            SubmenuPopupFlags {
                btn_clicked: btn_resp.clicked(),
                is_hovered,
                is_hovering_menu,
                is_open,
            },
            &menu_config,
            &menu_root_response,
            popup_response,
            &mut set_open,
        );
    }
    if let Some(set_open) = set_open {
        MenuState::from_id(ui.ctx(), menu_id, |state| {
            state.open_item = set_open.then_some(id);
        });
    }
}

/// Half-width (px) of the hit zone around a column header edge for drag-resize / auto-fit.
const RESIZE_HIT_HALF_PX: f32 = 5.0;

/// Strengthens the vertical column divider stroke by ~+2% contrast relative to `grid_bg` (`W17-07`).
#[inline]
#[must_use]
fn col_divider_stroke(border: theme::Rgba8, grid_bg: theme::Rgba8, base_width: f32) -> Stroke {
    const DELTA: u8 = 6; // ~2.3% RGB step away from grid_bg
    let col = if is_light_color32(rgba(grid_bg)) {
        Color32::from_rgba_unmultiplied(
            border.r.saturating_sub(DELTA),
            border.g.saturating_sub(DELTA),
            border.b.saturating_sub(DELTA),
            border.a,
        )
    } else {
        Color32::from_rgba_unmultiplied(
            border.r.saturating_add(DELTA),
            border.g.saturating_add(DELTA),
            border.b.saturating_add(DELTA),
            border.a,
        )
    };
    Stroke::new(base_width, col)
}

/// Subtle palette-derived in-frame background tint when `highlight_visible_subtitles` is on
/// (replaces the old 2.5 px `#` bar without sacrificing text contrast).
#[inline]
#[must_use]
fn inframe_tint_bg(palette: &Palette, is_zebra: bool) -> Color32 {
    let base = if is_zebra {
        palette.grid_zebra_bg
    } else {
        palette.grid_bg
    };
    let accent = palette.focus_ring;
    #[allow(clippy::cast_possible_truncation)]
    let mix = |a: u8, b: u8| -> u8 { ((u16::from(a) * 92 + u16::from(b) * 8 + 50) / 100) as u8 };
    Color32::from_rgb(
        mix(base.r, accent.r),
        mix(base.g, accent.g),
        mix(base.b, accent.b),
    )
}

/// Comment text ink for selected/active comment rows in non-classic palettes, keeping high WCAG
/// contrast while visually distinguishing comment lines from dialogue lines.
#[inline]
#[must_use]
fn selected_comment_ink_color(palette: &Palette, bg: Color32) -> Color32 {
    let dark_ink = dark_comment_text_color(palette);
    let bg_rgba = theme::Rgba8::rgb(bg.r(), bg.g(), bg.b());
    if !is_light_color32(bg) {
        let dark_rgba = theme::Rgba8::rgb(dark_ink.r(), dark_ink.g(), dark_ink.b());
        if theme::contrast(bg_rgba, dark_rgba) >= 6.5 {
            return dark_ink;
        }
        return crate::contrast_ink_for_fill(bg, palette);
    }
    #[allow(clippy::cast_possible_truncation)]
    let blend = |a: u8, b: u8| -> u8 { ((u16::from(a) * 76 + u16::from(b) * 24 + 50) / 100) as u8 };
    let cool = Color32::from_rgb(
        blend(palette.text_primary.r, palette.syntax_tag_name.r),
        blend(palette.text_primary.g, palette.syntax_tag_name.g),
        blend(palette.text_primary.b, palette.syntax_tag_name.b),
    );
    let cool_rgba = theme::Rgba8::rgb(cool.r(), cool.g(), cool.b());
    if theme::contrast(bg_rgba, cool_rgba) >= 6.5 {
        cool
    } else {
        crate::contrast_ink_for_fill(bg, palette)
    }
}

/// Computes readable, subtly cool-tinted comment text foreground (`82%` `text_primary` + `18%`
/// `syntax_tag_name`) for Dark / `EyeComfort` Dark grids so Comment rows stay high-contrast yet
/// visually distinct from Dialogue rows.
#[inline]
#[must_use]
pub(crate) fn dark_comment_text_color(palette: &Palette) -> Color32 {
    #[allow(clippy::cast_possible_truncation)]
    let blend = |a: u8, b: u8| -> u8 { ((u16::from(a) * 82 + u16::from(b) * 18 + 50) / 100) as u8 };
    let fg = palette.text_primary;
    let accent = palette.syntax_tag_name;
    Color32::from_rgb(
        blend(fg.r, accent.r),
        blend(fg.g, accent.g),
        blend(fg.b, accent.b),
    )
}

const IDLE_NUMERIC_SHAPE_BUDGET: usize = 10;

#[inline]
const fn is_numeric_grid_col(col: GridColumn) -> bool {
    matches!(
        col,
        GridColumn::LineNumber
            | GridColumn::Layer
            | GridColumn::Cps
            | GridColumn::Start
            | GridColumn::End
            | GridColumn::MarginL
            | GridColumn::MarginR
            | GridColumn::MarginV
    )
}

#[inline]
fn format_numeric_grid_cell<'a>(
    col: GridColumn,
    row_idx: usize,
    row: &CachedRow,
    buf: &'a mut [u8; 16],
) -> &'a str {
    let bytes: &[u8] = match col {
        GridColumn::LineNumber =>
        {
            #[allow(clippy::cast_possible_truncation)]
            format_u32_bytes((row_idx + 1) as u32, buf)
        }
        GridColumn::Layer => format_i32_bytes(row.layer, buf),
        GridColumn::Cps => format_u32_bytes(row.cps, buf),
        GridColumn::Start => format_ass_time_bytes(row.start_cs, buf),
        GridColumn::End => format_ass_time_bytes(row.end_cs, buf),
        GridColumn::MarginL => format_i32_bytes(row.margin_l, buf),
        GridColumn::MarginR => format_i32_bytes(row.margin_r, buf),
        GridColumn::MarginV => format_i32_bytes(row.margin_v, buf),
        _ => b"",
    };
    std::str::from_utf8(bytes).unwrap_or("")
}

/// Applies primary-click fold toggling or row selection with Aegisub `MakeRowVisible` scrolling.
#[allow(clippy::too_many_arguments)]
fn apply_row_primary_click(
    ui: &Ui,
    state: &mut SubtitleGridState,
    row_idx: usize,
    row_rect: Rect,
    pointer_pos: Option<Pos2>,
    text_col_bounds: Option<(f32, f32)>,
    ppp: f32,
    shift_down: bool,
    ctrl_down: bool,
    action: &mut Option<GridAction>,
) {
    let fold_hdr = state.model.fold_header_at(row_idx);
    let clicked_gutter =
        fold_hdr.is_some() && pointer_pos.is_some_and(|p| p.x <= row_rect.left() + 14.0);
    let clicked_pill = if let (Some((true, total_cnt)), Some(p), Some((col_cx, col_w))) =
        (fold_hdr, pointer_pos, text_col_bounds)
    {
        state
            .ascii_galleys
            .fold_badge_x_range(total_cnt.saturating_sub(1), col_cx, col_w, ppp)
            .is_some_and(|(left, right)| p.x >= left && p.x <= right)
    } else {
        false
    };
    if clicked_gutter || clicked_pill {
        if state.model.toggle_fold_at(row_idx) {
            *action = Some(GridAction::FoldChanged);
        }
        return;
    }
    if shift_down {
        state.model.shift_click(row_idx);
    } else if ctrl_down {
        state.model.ctrl_click(row_idx);
    } else {
        state.model.click(row_idx);
    }
    // Aegisub MakeRowVisible: if the clicked row is partly clipped at the top or
    // bottom of the viewport, scroll by the minimum amount to show it fully.
    let clip = ui.clip_rect();
    if row_rect.top() < clip.top() - 0.5 || row_rect.bottom() > clip.bottom() + 0.5 {
        state.scroll_to_active_requested = true;
        ui.ctx().request_repaint();
    }
    *action = Some(GridAction::SelectionChanged {
        active: state.model.active_row(),
    });
}

fn apply_row_secondary_click(
    state: &mut SubtitleGridState,
    row_idx: usize,
    action: &mut Option<GridAction>,
    ctx_menu_opened: &mut bool,
    ctx_menu_opened_row: &mut Option<usize>,
) {
    // Audit #3: right-clicking an unselected row selects it and notifies the host so
    // EditBox state syncs cleanly; already-selected multi-selections are preserved untouched.
    if !state.model.is_selected(row_idx) {
        state.model.click(row_idx);
        *action = Some(GridAction::SelectionChanged {
            active: state.model.active_row(),
        });
    }
    *ctx_menu_opened = true;
    *ctx_menu_opened_row = Some(row_idx);
}

#[derive(Clone, Copy)]
struct GridViewportCfg {
    row_height: f32,
    total_rows: usize,
    visible_full_rows: usize,
    max_scroll_y: f32,
    content_w: f32,
    enable_horiz_scroll: bool,
    drawn_scroll_x: f32,
    empty_clicked: bool,
    empty_secondary_clicked: bool,
}

#[inline]
fn grid_content_width(active_cols: &[(GridColumn, usize, f32, f32)]) -> f32 {
    active_cols.last().map_or(0.0, |c| c.2 + c.3)
}

struct GridHeaderDrawCtx<'a> {
    ctx: &'a egui::Context,
    header_rect: Rect,
    scrolled_left: f32,
    palette: &'a Palette,
    catalog: &'a Catalog,
    font_body: &'a FontId,
    font_bits: u32,
    generation: u64,
    use_classic_light: bool,
    ppp: f32,
    border_stroke: Stroke,
    divider_col_stroke: Stroke,
}

#[inline]
fn resolve_header_galley(
    slot: &mut Option<CachedHeaderGalley>,
    col: GridColumn,
    header_text_col: Color32,
    cfg: &GridHeaderDrawCtx<'_>,
) -> Arc<egui::Galley> {
    let catalog_locale = cfg.catalog.locale();
    match slot {
        Some(c)
            if c.generation == cfg.generation
                && c.font_bits == cfg.font_bits
                && c.color == header_text_col
                && c.locale == catalog_locale =>
        {
            Arc::clone(&c.galley)
        }
        entry => {
            let fallback = if col == GridColumn::Second {
                "Second"
            } else {
                "?"
            };
            let label = cfg
                .catalog
                .get(SubtitleGridState::column_header_key(col))
                .unwrap_or(fallback);
            let built = cfg.ctx.fonts_mut(|f| {
                f.layout_no_wrap(label.to_owned(), cfg.font_body.clone(), header_text_col)
            });
            *entry = Some(CachedHeaderGalley {
                locale: catalog_locale,
                font_bits: cfg.font_bits,
                color: header_text_col,
                generation: cfg.generation,
                galley: Arc::clone(&built),
            });
            built
        }
    }
}

fn paint_grid_header(
    ui: &Ui,
    state: &mut SubtitleGridState,
    active_cols: &[(GridColumn, usize, f32, f32)],
    cfg: &GridHeaderDrawCtx<'_>,
) {
    let header_rect = cfg.header_rect;
    let painter = ui.painter_at(header_rect);
    let header_bg = state
        .header_bg_override
        .unwrap_or(if cfg.use_classic_light {
            Color32::from_rgb(165, 207, 231)
        } else {
            rgba(cfg.palette.elevated_card_bg)
        });
    let header_text_col = if state.header_bg_override.is_some() {
        crate::contrast_ink_for_fill(header_bg, cfg.palette)
    } else if cfg.use_classic_light {
        Color32::from_rgb(20, 24, 30)
    } else {
        rgba(cfg.palette.text_secondary)
    };
    let mut header_shapes = std::mem::take(&mut state.paint_scratch);
    header_shapes.clear();
    header_shapes.push(Shape::rect_filled(header_rect, 0.0, header_bg));
    if !cfg.use_classic_light && state.header_bg_override.is_none() {
        let hi_y = snap_px(header_rect.top() + cfg.border_stroke.width * 1.5, cfg.ppp);
        if hi_y < header_rect.bottom() - cfg.border_stroke.width {
            let stroke = Stroke::new(
                cfg.border_stroke.width,
                rgba(cfg.palette.elevated_top_highlight),
            );
            header_shapes.push(Shape::line_segment(
                [
                    Pos2::new(header_rect.left(), hi_y),
                    Pos2::new(header_rect.right(), hi_y),
                ],
                stroke,
            ));
        }
    }
    let y_bot = snap_px(header_rect.bottom(), cfg.ppp);
    header_shapes.push(Shape::line_segment(
        [
            Pos2::new(header_rect.left(), y_bot),
            Pos2::new(header_rect.right(), y_bot),
        ],
        cfg.border_stroke,
    ));

    for (vis_pos, &(col, col_idx, x_rel, col_w)) in active_cols.iter().enumerate() {
        let hx = cfg.scrolled_left + x_rel;
        let header_slot = if col == GridColumn::Second {
            &mut state.second_header_galley
        } else {
            &mut state.header_galleys[col_idx]
        };
        let hgalley = resolve_header_galley(header_slot, col, header_text_col, cfg);
        let label_x = match col {
            GridColumn::Start
            | GridColumn::End
            | GridColumn::MarginL
            | GridColumn::MarginR
            | GridColumn::MarginV => hx + ((col_w - hgalley.size().x) * 0.5).max(1.0),
            _ => hx + CELL_LEFT_PAD,
        };
        let gh = hgalley.size().y;
        header_shapes.push(Shape::galley(
            Pos2::new(label_x, header_rect.center().y - gh * 0.5),
            hgalley,
            header_text_col,
        ));
        if vis_pos + 1 < active_cols.len() {
            let sx = snap_px(hx + col_w, cfg.ppp);
            header_shapes.push(Shape::line_segment(
                [
                    Pos2::new(sx, header_rect.top()),
                    Pos2::new(sx, header_rect.bottom()),
                ],
                cfg.divider_col_stroke,
            ));
        }
    }
    painter.extend(header_shapes.drain(..));
    state.paint_scratch = header_shapes;
}

/// Renders the virtualised subtitle grid into `ui`, returning any user-triggered [`GridAction`].
pub fn show_subtitle_grid(
    ui: &mut Ui,
    script: &ScriptFile,
    state: &mut SubtitleGridState,
    video_time_cs: Option<u32>,
    palette: &Palette,
    catalog: &Catalog,
) -> Option<GridAction> {
    show_subtitle_grid_with_second_sub(ui, script, state, video_time_cs, None, palette, catalog)
}

/// Renders the virtualised subtitle grid into `ui` with an optional second subtitle controller
/// backing the toggleable [`GridColumn::Second`] column.
#[allow(clippy::too_many_lines)]
pub fn show_subtitle_grid_with_second_sub(
    ui: &mut Ui,
    script: &ScriptFile,
    state: &mut SubtitleGridState,
    video_time_cs: Option<u32>,
    second_sub: Option<&second_sub::SecondSubController>,
    palette: &Palette,
    catalog: &Catalog,
) -> Option<GridAction> {
    let mut action: Option<GridAction> = None;
    let ppp = ui.ctx().pixels_per_point();
    if state.filter.open {
        let mut changed = false;
        let id_style = ui.make_persistent_id("grid_qf_style");
        let id_actor = ui.make_persistent_id("grid_qf_actor");
        let id_effect = ui.make_persistent_id("grid_qf_effect");
        let id_text = ui.make_persistent_id("grid_qf_text");
        let prev_focused = ui.ctx().memory(egui::Memory::focused);
        let prev_filter_focus = prev_focused
            .is_some_and(|f| f == id_style || f == id_actor || f == id_effect || f == id_text);
        let mut esc_closed = false;
        let mut step_dir: Option<isize> = None;
        if ui.is_enabled() && prev_filter_focus {
            if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
                esc_closed = true;
            } else if ui.input_mut(|i| i.consume_key(egui::Modifiers::SHIFT, egui::Key::Enter)) {
                step_dir = Some(-1);
            } else if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Enter)) {
                step_dir = Some(1);
            }
        }
        if esc_closed {
            let was_active = state.filter.is_active();
            state.filter.clear();
            state.filter.open = false;
            if let Some(f) = prev_focused {
                ui.ctx().memory_mut(|m| m.surrender_focus(f));
            }
            if was_active {
                state.apply_quick_filter(script);
                action = Some(GridAction::SelectionChanged {
                    active: state.model.active_row(),
                });
            }
        } else {
            let mut any_filter_focus = false;
            let qf_resp = ui_theme::cyber_well_frame(palette)
                .inner_margin(egui::Margin::symmetric(6, 2))
                .show(ui, |ui| {
                    ui.visuals_mut().extreme_bg_color = rgba(palette.panel_bg);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        let filter_lbl = ui.label(
                            egui::RichText::new(
                                catalog.get("grid-filter-label").unwrap_or("Filter:"),
                            )
                            .small()
                            .strong(),
                        );
                        let r_style = ui
                            .add(
                                egui::TextEdit::singleline(&mut state.filter.style)
                                    .id(id_style)
                                    .desired_width(72.0)
                                    .hint_text(catalog.get("grid-col-style").unwrap_or("Style")),
                            )
                            .labelled_by(filter_lbl.id);
                        let r_actor = ui.add(
                            egui::TextEdit::singleline(&mut state.filter.actor)
                                .id(id_actor)
                                .desired_width(72.0)
                                .hint_text(catalog.get("grid-col-actor").unwrap_or("Actor")),
                        );
                        let r_effect = ui.add(
                            egui::TextEdit::singleline(&mut state.filter.effect)
                                .id(id_effect)
                                .desired_width(72.0)
                                .hint_text(catalog.get("grid-col-effect").unwrap_or("Effect")),
                        );
                        let r_text = ui.add(
                            egui::TextEdit::singleline(&mut state.filter.text)
                                .id(id_text)
                                .desired_width(130.0)
                                .hint_text(catalog.get("grid-col-text").unwrap_or("Text")),
                        );
                        any_filter_focus = r_style.has_focus()
                            || r_actor.has_focus()
                            || r_effect.has_focus()
                            || r_text.has_focus();
                        changed |= r_style.changed()
                            || r_actor.changed()
                            || r_effect.changed()
                            || r_text.changed();
                        if ui
                            .selectable_label(
                                state.filter.overlaps_only,
                                catalog.get("grid-filter-overlaps").unwrap_or("Overlaps"),
                            )
                            .on_hover_text(
                                catalog
                                    .get("grid-filter-overlaps-tip")
                                    .unwrap_or("Show only overlapping lines"),
                            )
                            .clicked()
                        {
                            state.filter.overlaps_only = !state.filter.overlaps_only;
                            changed = true;
                        }
                        if ui
                            .add_enabled(
                                state.filter.is_active(),
                                egui::Button::new(
                                    catalog.get("grid-filter-clear").unwrap_or("Clear"),
                                )
                                .small(),
                            )
                            .clicked()
                        {
                            state.filter.clear();
                            changed = true;
                        }
                        if state.filter.is_active() || state.model.is_filtered() {
                            ui.label(
                                egui::RichText::new(format!(
                                    "{}/{}",
                                    state.model.visible_row_count(),
                                    state.model.row_count()
                                ))
                                .small()
                                .weak(),
                            );
                        }
                        if ui
                            .small_button("×")
                            .on_hover_text(
                                catalog
                                    .get("grid-filter-close-tip")
                                    .unwrap_or("Close filter bar"),
                            )
                            .clicked()
                        {
                            state.filter.open = false;
                        }
                    });
                });
            ui_theme::paint_cyber_elevation_edges(
                ui.painter(),
                snap_rect_px(qf_resp.response.rect, ppp),
                palette,
                0,
                3.0,
            );
            if ui.is_enabled()
                && (any_filter_focus || !ui.ctx().egui_wants_keyboard_input())
                && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
            {
                let was_active = state.filter.is_active();
                state.filter.clear();
                state.filter.open = false;
                if was_active {
                    changed = true;
                }
            }
            if changed {
                state.apply_quick_filter(script);
                action = Some(GridAction::SelectionChanged {
                    active: state.model.active_row(),
                });
            } else if let Some(dir) = step_dir {
                let vis_len = state.model.visible_row_count();
                if vis_len > 0 {
                    let cur_vis = state
                        .model
                        .active_row()
                        .and_then(|r| state.model.visible_index_of(r));
                    let next_vis = match (cur_vis, dir >= 0) {
                        (Some(v), true) => (v + 1) % vis_len,
                        (Some(v), false) => {
                            if v == 0 {
                                vis_len - 1
                            } else {
                                v - 1
                            }
                        }
                        (None, true) => 0,
                        (None, false) => vis_len - 1,
                    };
                    if let Some(target_row) = state.model.logical_row_at_visible(next_vis) {
                        state.model.click(target_row);
                        state.scroll_to_active_requested = true;
                        action = Some(GridAction::SelectionChanged {
                            active: state.model.active_row(),
                        });
                    }
                }
                if let Some(f) = prev_focused {
                    ui.ctx().memory_mut(|m| m.request_focus(f));
                }
            }
        }
    }
    if state.model.line_filter() != LineFilter::All && state.model.is_line_class_dirty() {
        state.ensure_line_class_fresh(script);
    }
    let total_rows = state.model.visible_row_count();
    let ctx = ui.ctx().clone();
    let border_stroke = one_px_stroke(palette.border, ppp);
    let divider_col_stroke =
        col_divider_stroke(palette.border, palette.grid_bg, border_stroke.width);
    // Cached galleys are only reused while egui has not invalidated its layouts (atlas reset,
    // new fonts / pixels-per-point); see `GalleyEpoch`.
    let generation = state.galley_epoch.sync(&ctx);
    if state.cut_galley_gen != generation {
        state.cut_galley_cache.clear();
        state.cut_galley_gen = generation;
    }
    let use_custom_grid_font = if let Some((g, avail)) = state.custom_font_avail_cache
        && g == generation
    {
        avail
    } else {
        let avail = ctx.fonts_mut(|f| {
            f.definitions()
                .families
                .contains_key(&state.grid_font_family)
        });
        state.custom_font_avail_cache = Some((generation, avail));
        avail
    };
    let grid_font_size = ui_theme::grid_font_size(ui);
    if (grid_font_size - state.last_grid_font_size).abs() > 0.01 {
        let scaled_auto_h = (20.85 * (grid_font_size / 12.0)).clamp(16.0, 120.0);
        if (state.row_height - state.last_auto_row_height).abs() < 0.05 {
            state.row_height = scaled_auto_h;
        }
        state.last_auto_row_height = scaled_auto_h;
        state.last_grid_font_size = grid_font_size;
    }
    // Aegisub 3.5.1 uses ~12 pt proportional UI font with ~21 px row height by default.
    let font_body = if use_custom_grid_font {
        FontId::new(grid_font_size, state.grid_font_family.clone())
    } else {
        FontId::proportional(grid_font_size)
    };
    let use_classic_light = state.classic_light_colors && is_light_palette(palette);

    // 1. Read keyboard modifiers, navigation, wheel/pointer flags in a single `input` lock acquisition.
    let keyboard_enabled = ui.is_enabled() && !ctx.egui_wants_keyboard_input();
    let (shift_down, ctrl_down, nav, has_wheel_event, pointer_down) = ui.input(|i| {
        let shift = i.modifiers.shift;
        let ctrl = i.modifiers.command || i.modifiers.ctrl;
        let nav = if !keyboard_enabled
            || total_rows == 0
            || i.modifiers.ctrl
            || i.modifiers.alt
            || i.modifiers.command
        {
            None
        } else if i.key_pressed(Key::ArrowUp) {
            Some(KeyNav::Up)
        } else if i.key_pressed(Key::ArrowDown) {
            Some(KeyNav::Down)
        } else if i.key_pressed(Key::PageUp) {
            Some(KeyNav::PageUp)
        } else if i.key_pressed(Key::PageDown) {
            Some(KeyNav::PageDown)
        } else if i.key_pressed(Key::Home) {
            Some(KeyNav::Home)
        } else if i.key_pressed(Key::End) {
            Some(KeyNav::End)
        } else {
            None
        };
        let wheel = i.events.iter().any(|e| {
            matches!(
                e,
                egui::Event::MouseWheel { delta: d, .. } if d.x != 0.0 || d.y != 0.0
            )
        });
        (shift, ctrl, nav, wheel, i.pointer.any_down())
    });
    // Hoist visible column layout once per frame into a stack array BEFORE nav so horizontal
    // scrollbar reservation (when needed) accurately informs PageDown / PageUp page size.
    let avail_w = ui.available_width().max(100.0);
    let show_second_col = second_sub.is_some() && state.is_column_shown(GridColumn::Second);
    let second_sub_active = if show_second_col { second_sub } else { None };
    if show_second_col && state.second_row_galley_cache.len() < 256 {
        state
            .second_row_galley_cache
            .resize_with(256, CachedSecondRowGalley::default);
    }
    let mut vis_cols = [(GridColumn::LineNumber, 0usize, 0.0_f32, 0.0_f32); 13];
    let mut vis_col_count = compute_vis_cols(state, avail_w, show_second_col, &mut vis_cols);
    let mut content_w = grid_content_width(&vis_cols[..vis_col_count]);
    let mut enable_horiz_scroll = content_w > avail_w + 0.5;
    let hscroll_reserved_h = if enable_horiz_scroll && !ui.spacing().scroll.floating {
        ui.spacing().scroll.bar_inner_margin
            + ui.spacing().scroll.bar_width
            + ui.spacing().scroll.bar_outer_margin
    } else {
        0.0
    };

    let mut page_scroll_rows = 0isize;
    if let Some(dir) = nav {
        let row_stride = state.row_height;
        let body_h =
            (ui.available_height() - state.row_height - hscroll_reserved_h).max(row_stride);
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let visible_rows = ((body_h / row_stride).floor().max(1.0)) as usize;
        let page = visible_rows.saturating_sub(1).max(1);
        page_scroll_rows = match dir {
            KeyNav::PageDown => page.cast_signed(),
            KeyNav::PageUp => -(page.cast_signed()),
            _ => 0,
        };
        state.model.key_move(dir, shift_down, page);
        state.scroll_to_active_requested = true;
        action = Some(GridAction::SelectionChanged {
            active: state.model.active_row(),
        });
    }

    // Zero vertical item spacing BEFORE allocating header_rect so row 1 meets the header divider
    // with 0.0 px gap.
    ui.spacing_mut().item_spacing.y = 0.0;

    // 2. Column header row (light blue in classic Light mode, matching Aegisub).
    let header_h = state.row_height;
    let (header_rect, header_resp) =
        ui.allocate_exact_size(Vec2::new(avail_w, header_h), Sense::click_and_drag());

    // Column edge drag-resize & double-click auto-fit (zero heap allocations on steady frames).
    let header_hit_origin_x = header_rect.left()
        - if enable_horiz_scroll {
            state.scroll_x.clamp(0.0, (content_w - avail_w).max(0.0))
        } else {
            0.0
        };
    let mut width_changed = false;
    if header_resp.drag_started_by(egui::PointerButton::Primary) {
        let press_x = ui
            .input(|i| i.pointer.press_origin())
            .or_else(|| header_resp.interact_pointer_pos())
            .map(|p| p.x);
        if let Some(px) = press_x
            && let Some((_, col_idx)) = hit_test_column_edge(
                &vis_cols[..vis_col_count],
                header_hit_origin_x,
                px,
                RESIZE_HIT_HALF_PX,
            )
        {
            state.resizing_col = Some(col_idx);
        }
    }
    if header_resp.dragged_by(egui::PointerButton::Primary)
        && let Some(col_idx) = state.resizing_col
    {
        let dx = header_resp.drag_delta().x;
        if dx != 0.0 {
            state.column_widths[col_idx] = (state.column_widths[col_idx] + dx).clamp(18.0, 2000.0);
            width_changed = true;
        }
    }
    if header_resp.drag_stopped() || !header_resp.dragged() {
        state.resizing_col = None;
    }
    if header_resp.double_clicked_by(egui::PointerButton::Primary)
        && let Some(pos) = header_resp.interact_pointer_pos()
        && let Some((col, col_idx)) = hit_test_column_edge(
            &vis_cols[..vis_col_count],
            header_hit_origin_x,
            pos.x,
            RESIZE_HIT_HALF_PX,
        )
    {
        let fit_w = auto_fit_column_width(&ctx, &font_body, catalog, script, state, col);
        state.column_widths[col_idx] = fit_w.clamp(18.0, 2000.0);
        width_changed = true;
    }
    if state.resizing_col.is_some()
        || header_resp.hover_pos().is_some_and(|p| {
            hit_test_column_edge(
                &vis_cols[..vis_col_count],
                header_hit_origin_x,
                p.x,
                RESIZE_HIT_HALF_PX,
            )
            .is_some()
        })
    {
        ctx.set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
    }
    if width_changed {
        vis_col_count = compute_vis_cols(state, avail_w, show_second_col, &mut vis_cols);
        content_w = grid_content_width(&vis_cols[..vis_col_count]);
        enable_horiz_scroll = content_w > avail_w + 0.5;
    }
    let active_cols = &vis_cols[..vis_col_count];
    let font_bits = font_body.size.to_bits();

    if header_resp.secondary_clicked()
        || Popup::is_id_open(&ctx, Popup::default_response_id(&header_resp))
    {
        header_resp.context_menu(|ui| {
            if ui
                .checkbox(
                    &mut state.model.columns.layer,
                    catalog.get("grid-col-layer").unwrap_or("Layer"),
                )
                .changed()
            {
                state.col_visibility_changed_by_user = true;
                let v = state.model.columns.layer;
                state.set_user_col_override(GridColumn::Layer, v);
            }
            if ui
                .checkbox(
                    &mut state.model.columns.cps,
                    catalog.get("grid-col-cps").unwrap_or("CPS"),
                )
                .changed()
            {
                state.col_visibility_changed_by_user = true;
            }
            if ui
                .checkbox(
                    &mut state.model.columns.style,
                    catalog.get("grid-col-style").unwrap_or("Style"),
                )
                .changed()
            {
                state.col_visibility_changed_by_user = true;
            }
            if ui
                .checkbox(
                    &mut state.model.columns.actor,
                    catalog.get("grid-col-actor").unwrap_or("Actor"),
                )
                .changed()
            {
                state.col_visibility_changed_by_user = true;
                let v = state.model.columns.actor;
                state.set_user_col_override(GridColumn::Actor, v);
            }
            if ui
                .checkbox(
                    &mut state.model.columns.effect,
                    catalog.get("grid-col-effect").unwrap_or("Effect"),
                )
                .changed()
            {
                state.col_visibility_changed_by_user = true;
                let v = state.model.columns.effect;
                state.set_user_col_override(GridColumn::Effect, v);
            }
            if ui
                .checkbox(
                    &mut state.model.columns.margin_l,
                    catalog.get("grid-col-margin-l").unwrap_or("L"),
                )
                .changed()
            {
                state.col_visibility_changed_by_user = true;
                let v = state.model.columns.margin_l;
                state.set_user_col_override(GridColumn::MarginL, v);
            }
            if ui
                .checkbox(
                    &mut state.model.columns.margin_r,
                    catalog.get("grid-col-margin-r").unwrap_or("R"),
                )
                .changed()
            {
                state.col_visibility_changed_by_user = true;
                let v = state.model.columns.margin_r;
                state.set_user_col_override(GridColumn::MarginR, v);
            }
            if ui
                .checkbox(
                    &mut state.model.columns.margin_v,
                    catalog.get("grid-col-margin-v").unwrap_or("V"),
                )
                .changed()
            {
                state.col_visibility_changed_by_user = true;
                let v = state.model.columns.margin_v;
                state.set_user_col_override(GridColumn::MarginV, v);
            }
            if second_sub.is_some()
                && ui
                    .checkbox(
                        &mut state.model.columns.second,
                        catalog.get("grid-col-second").unwrap_or("Second"),
                    )
                    .changed()
            {
                state.col_visibility_changed_by_user = true;
            }
        });
    }

    // 3. Virtualised scrollable row area (zero vertical row gap set above before header_rect).
    let row_height = state.row_height.max(1.0);
    let row_stride = row_height;
    let body_h = (ui.available_height() - hscroll_reserved_h).max(row_stride);
    let body_alloc_w = if enable_horiz_scroll {
        content_w
    } else {
        avail_w
    };
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let visible_full_rows = (body_h / row_height).floor().max(1.0) as usize;
    let max_top_row = total_rows.saturating_sub(visible_full_rows);
    #[allow(clippy::cast_precision_loss)]
    let max_scroll_y = (max_top_row as f32) * row_height;
    let snap_scroll_y = |y: f32| -> f32 {
        if max_top_row == 0 || !y.is_finite() {
            return 0.0;
        }
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let top_row =
            ((y.clamp(0.0, max_scroll_y) / row_height).round().max(0.0) as usize).min(max_top_row);
        #[allow(clippy::cast_precision_loss)]
        {
            (top_row as f32) * row_height
        }
    };
    let mut prev_scroll_y = snap_scroll_y(state.model.scroll_y);
    let prev_scroll_x = if enable_horiz_scroll {
        state.scroll_x.clamp(0.0, (content_w - avail_w).max(0.0))
    } else {
        0.0
    };
    let mut scroll_area = if enable_horiz_scroll {
        ScrollArea::both()
    } else {
        ScrollArea::vertical()
    }
    .id_salt("hlouis_subtitle_grid_scroll")
    .animated(false)
    .auto_shrink([false, false]);
    if state.scroll_to_active_requested
        && let Some(active) = state.model.active_row()
        && let Some(vis_active) = state.model.visible_index_of(active)
    {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let base_top_row =
            ((prev_scroll_y / row_height).round().max(0.0) as usize).min(max_top_row);
        let cur_top_row = match page_scroll_rows.cmp(&0) {
            std::cmp::Ordering::Greater => base_top_row
                .saturating_add(page_scroll_rows.cast_unsigned())
                .min(max_top_row),
            std::cmp::Ordering::Less => {
                base_top_row.saturating_sub(page_scroll_rows.unsigned_abs())
            }
            std::cmp::Ordering::Equal => base_top_row,
        };
        let new_top_row = if vis_active < cur_top_row {
            vis_active
        } else if vis_active >= cur_top_row + visible_full_rows {
            (vis_active + 1).saturating_sub(visible_full_rows)
        } else {
            cur_top_row
        };
        #[allow(clippy::cast_precision_loss)]
        {
            prev_scroll_y = (new_top_row.min(max_top_row) as f32) * row_height;
        }
        state.scroll_to_active_requested = false;
    } else {
        state.scroll_to_active_requested = false;
    }
    scroll_area = scroll_area.vertical_scroll_offset(prev_scroll_y);
    if enable_horiz_scroll {
        scroll_area = scroll_area.horizontal_scroll_offset(prev_scroll_x);
    }

    state
        .ascii_galleys
        .ensure_ready(&ctx, &font_body, font_bits, generation);

    if total_rows == 0 {
        state.spell.last_visible_range = 0..0;
        state.spell.visible_rows.clear();
    }

    let marker_d = marker_diameter(font_body.size);
    let marker_adv = marker_advance(font_body.size);
    let marker_alpha = if state.tag_marker == HiddenTagMarker::AegisubCircle {
        178
    } else {
        115
    };
    let soft_col = rgba(palette.warning);
    let spell_err_col = rgba(palette.error);
    let second_matched_col = rgba(palette.text_secondary);
    let second_unmatched_col = rgba(palette.text_disabled);
    let active_stroke = Stroke::new(border_stroke.width, rgba(palette.focus_ring));

    let a11y_enabled = ctx.has_accesskit_node(egui::accesskit_root_id());
    let mut a11y_grid_id: Option<egui::Id> = None;
    let mut a11y_active_node: Option<egui::accesskit::NodeId> = None;

    let mut ctx_menu_opened = false;
    let mut ctx_menu_opened_row: Option<usize> = None;
    let mut ctx_menu_close = false;

    #[allow(clippy::items_after_statements)]
    fn show_snapped_rows<R>(
        scroll_area: ScrollArea,
        ui: &mut Ui,
        vp: &mut GridViewportCfg,
        add_contents: impl FnOnce(&mut Ui, std::ops::Range<usize>) -> R,
    ) -> egui::scroll_area::ScrollAreaOutput<R> {
        let row_height = vp.row_height;
        let total_rows = vp.total_rows;
        let visible_full_rows = vp.visible_full_rows;
        let max_scroll_y = vp.max_scroll_y;
        let content_w = vp.content_w;
        let enable_horiz_scroll = vp.enable_horiz_scroll;
        scroll_area.show_viewport(ui, |ui, viewport| {
            vp.drawn_scroll_x = if enable_horiz_scroll {
                viewport.min.x.max(0.0)
            } else {
                0.0
            };
            if enable_horiz_scroll {
                ui.set_width(content_w);
            }
            #[allow(clippy::cast_precision_loss)]
            let content_h = if total_rows == 0 {
                0.0
            } else if total_rows <= visible_full_rows {
                (total_rows as f32) * row_height
            } else {
                let mut h = max_scroll_y + viewport.height();
                while h.is_finite() && (h - viewport.height()) < max_scroll_y {
                    h = f32::from_bits(h.to_bits() + 1);
                }
                h
            };
            ui.set_height(content_h);

            let top_f = (viewport.min.y / row_height).max(0.0);
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let min_row = if (top_f - top_f.round()).abs() < 0.05 {
                (top_f.round() as usize).min(total_rows)
            } else {
                (top_f.floor() as usize).min(total_rows)
            };
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let max_row = ((viewport.max.y / row_height).ceil().max(0.0) as usize).min(total_rows);

            #[allow(clippy::cast_precision_loss)]
            let y_min = ui.max_rect().top() + (min_row as f32) * row_height;
            #[allow(clippy::cast_precision_loss)]
            let y_max = ui.max_rect().top() + (max_row as f32) * row_height;
            let x_min = ui.max_rect().left();
            let span_w = if enable_horiz_scroll {
                content_w
            } else {
                ui.max_rect().width()
            };
            let rect = Rect::from_x_y_ranges(x_min..=(x_min + span_w), y_min..=y_max);
            let inner = ui
                .scope_builder(egui::UiBuilder::new().max_rect(rect), |viewport_ui| {
                    viewport_ui.skip_ahead_auto_ids(min_row);
                    add_contents(viewport_ui, min_row..max_row)
                })
                .inner;

            // Audit #4: when rendered rows leave empty viewport space below (or 0 visible rows),
            // expose an empty-space click target so secondary-click opens the grid context menu.
            let viewport_top_screen = ui.max_rect().top() + viewport.min.y;
            let viewport_bottom_screen = viewport_top_screen + viewport.height();
            if viewport_bottom_screen - y_max >= 1.0 {
                let empty_rect =
                    Rect::from_x_y_ranges(ui.clip_rect().x_range(), y_max..=viewport_bottom_screen);
                let empty_resp = ui.interact(
                    empty_rect,
                    ui.scope_id().with("hlouis_grid_empty_body"),
                    Sense::click(),
                );
                if empty_resp.clicked() {
                    vp.empty_clicked = true;
                }
                if empty_resp.secondary_clicked() {
                    vp.empty_secondary_clicked = true;
                }
            }
            inner
        })
    }

    let mut vp = GridViewportCfg {
        row_height,
        total_rows,
        visible_full_rows,
        max_scroll_y,
        content_w,
        enable_horiz_scroll,
        drawn_scroll_x: 0.0,
        empty_clicked: false,
        empty_secondary_clicked: false,
    };
    let out_scroll = show_snapped_rows(scroll_area, ui, &mut vp, |ui, vis_range| {
        let viewport_scrolled =
            state.last_vis_start != usize::MAX && vis_range.start != state.last_vis_start;
        state.last_vis_start = vis_range.start;

        if a11y_enabled {
            let gid = ui.unique_id();
            a11y_grid_id = Some(gid);
            let grid_label = catalog.get("grid-a11y-label").unwrap_or("Subtitle Grid");
            a11y::emit_grid_container(
                &ctx,
                gid,
                grid_label,
                total_rows,
                prev_scroll_y,
                max_scroll_y,
                ui.clip_rect(),
            );
        }

        // Derive `spell.last_visible_range` and exact `spell.visible_rows` directly from
        // `vis_range` (zero 1-frame lag, avoiding hidden folded/filtered gaps).
        state.spell.visible_rows.clear();
        if vis_range.is_empty() {
            state.spell.last_visible_range = 0..0;
        } else {
            let first_l = state.model.logical_row_at_visible(vis_range.start);
            let last_l = state.model.logical_row_at_visible(vis_range.end - 1);
            state.spell.last_visible_range = first_l.zip(last_l).map_or(0..0, |(f, l)| f..(l + 1));
        }

        // Collect `(vis_idx, row_idx)` pairs into a stack array (spill only if > 64 visible rows).
        // Indexing the 256-slot row caches by `vis_idx & 255` prevents collisions when filtered or
        // folded logical row indices are sparse (e.g. multiples of 256).
        let mut vis_rows_stack = [(0usize, 0usize); 64];
        let mut vis_rows_spill: Vec<(usize, usize)> = Vec::new();
        let mut vis_len = 0usize;
        for vis_idx in vis_range {
            if let Some(row_idx) = state.model.logical_row_at_visible(vis_idx) {
                state.spell.visible_rows.push(row_idx);
                let pair = (vis_idx, row_idx);
                if vis_len < 64 {
                    vis_rows_stack[vis_len] = pair;
                } else {
                    if vis_len == 64 {
                        vis_rows_spill.reserve(96);
                        vis_rows_spill.extend_from_slice(&vis_rows_stack);
                    }
                    vis_rows_spill.push(pair);
                }
                vis_len += 1;
            }
        }
        let vis_rows: &[(usize, usize)] = if vis_len <= 64 {
            &vis_rows_stack[..vis_len]
        } else {
            &vis_rows_spill
        };
        let needed_slots = vis_rows.len().next_power_of_two().max(256);
        if state.row_galley_cache.len() < needed_slots {
            state
                .row_galley_cache
                .resize_with(needed_slots, CachedGridRowGalleys::default);
        }
        if show_second_col && state.second_row_galley_cache.len() < needed_slots {
            state
                .second_row_galley_cache
                .resize_with(needed_slots, CachedSecondRowGalley::default);
        }
        let cache_mask = state.row_galley_cache.len() - 1;

        // Pass 1: Lazy-hydrate unhydrated visible rows in a single pass per row, validate galley
        // cache entries, and determine whether any missing galleys require a `fonts_mut` batch.
        let events_sec = script.events_section();
        let mut needs_shaping = false;
        let has_spell_rows = state.spell.enabled && !state.spell.rows.is_empty();

        let rev = state.grid_rev;
        let mut active_cols_mask: u16 = 0;
        for &(col, col_idx, _, _) in active_cols {
            if col != GridColumn::Second {
                active_cols_mask |= 1u16 << col_idx;
            }
        }
        for &(vis_idx, row_idx) in vis_rows {
            if state.row_cache_idx.get(row_idx).copied() == Some(u32::MAX)
                && let Some(ev) = events_sec.and_then(|s| s.get_event(row_idx))
            {
                state.hydrate_row_from_event(row_idx, ev, rev);
            }
            let Some(&row_slot_u32) = state.row_cache_idx.get(row_idx) else {
                continue;
            };
            if row_slot_u32 == u32::MAX {
                continue;
            }
            let Some(row) = state.hydrated_rows.get(row_slot_u32 as usize) else {
                continue;
            };
            let slot_idx = vis_idx & cache_mask;
            let cache_slot = &mut state.row_galley_cache[slot_idx];
            if cache_slot.row_idx != row_idx
                || cache_slot.meta_rev != row.meta_rev
                || cache_slot.font_bits != font_bits
                || cache_slot.generation != generation
            {
                cache_slot.row_idx = row_idx;
                cache_slot.meta_rev = row.meta_rev;
                cache_slot.cps_rev = row.cps_rev;
                cache_slot.text_rev = row.text_rev;
                cache_slot.font_bits = font_bits;
                cache_slot.generation = generation;
                cache_slot.warm = false;
                cache_slot.ready_mask = 0;
                cache_slot.marker_xs.clear();
                cache_slot.text_x_offset = 0.0;
                for c in &mut cache_slot.cols {
                    *c = None;
                }
            } else {
                cache_slot.warm = true;
                if cache_slot.cps_rev != row.cps_rev {
                    cache_slot.cps_rev = row.cps_rev;
                    let cps_idx = SubtitleGridState::column_index(GridColumn::Cps);
                    cache_slot.cols[cps_idx] = None;
                    cache_slot.ready_mask &= !(1u16 << cps_idx);
                }
                if cache_slot.text_rev != row.text_rev {
                    cache_slot.text_rev = row.text_rev;
                    let text_idx = SubtitleGridState::column_index(GridColumn::Text);
                    cache_slot.cols[text_idx] = None;
                    cache_slot.ready_mask &= !(1u16 << text_idx);
                    cache_slot.marker_xs.clear();
                    cache_slot.text_x_offset = 0.0;
                }
                if (cache_slot.ready_mask & active_cols_mask) == active_cols_mask
                    && second_sub_active.is_none()
                {
                    continue;
                }
            }

            // Serve shared-cache hits immediately (even on cold rows) without taking `fonts_mut`.
            for &(col, col_idx, _, _) in active_cols {
                if col == GridColumn::Second {
                    if let Some(sec) = second_sub_active {
                        let sec_index_rev = sec.index.revision();
                        let sec_commit_id = sec.doc.commit_id();
                        let sec_slot = &mut state.second_row_galley_cache[slot_idx];
                        if !sec_slot.matches_key(
                            row_idx,
                            row,
                            sec,
                            font_bits,
                            generation,
                            &state.display_cfg,
                            state.tag_marker,
                            state.hide_karaoke_only_markers,
                        ) {
                            if viewport_scrolled {
                                let matched_text = events_sec
                                    .and_then(|s| s.get_event(row_idx))
                                    .and_then(|ev| sec.best_match_text_for_main_event(row_idx, ev));
                                match matched_text {
                                    Some((_, raw_txt)) => {
                                        crate::format_grid_row_text(
                                            raw_txt,
                                            &state.display_cfg,
                                            state.tag_marker,
                                            state.hide_karaoke_only_markers,
                                            &mut state.second_fmt_buf,
                                            &mut state.second_marker_offsets,
                                        );
                                        if is_printable_ascii(&state.second_fmt_buf) {
                                            let mut buf =
                                                sec_slot.ascii_text.take().unwrap_or_default();
                                            buf.clear();
                                            buf.push_str(&state.second_fmt_buf);
                                            sec_slot.row_idx = row_idx;
                                            sec_slot.row_meta_rev = row.meta_rev;
                                            sec_slot.second_index_rev = sec_index_rev;
                                            sec_slot.second_commit_id = sec_commit_id;
                                            sec_slot.font_bits = font_bits;
                                            sec_slot.generation = generation;
                                            sec_slot.display_mode = state.display_cfg.mode;
                                            sec_slot.tag_marker = state.tag_marker;
                                            sec_slot.hide_karaoke_only =
                                                state.hide_karaoke_only_markers;
                                            sec_slot.max_chars = state.display_cfg.max_chars;
                                            sec_slot.matched = true;
                                            sec_slot.galley = None;
                                            sec_slot.ascii_text = Some(buf);
                                            sec_slot.marker_offsets.clear();
                                            sec_slot
                                                .marker_offsets
                                                .extend_from_slice(&state.second_marker_offsets);
                                            sec_slot.marker_xs.clear();
                                            sec_slot.text_x_offset = 0.0;
                                        } else {
                                            needs_shaping = true;
                                        }
                                    }
                                    None if let Some((fb, cached_gen, ref g)) =
                                        state.second_unmatched_galley
                                        && fb == font_bits
                                        && cached_gen == generation =>
                                    {
                                        sec_slot.row_idx = row_idx;
                                        sec_slot.row_meta_rev = row.meta_rev;
                                        sec_slot.second_index_rev = sec_index_rev;
                                        sec_slot.second_commit_id = sec_commit_id;
                                        sec_slot.font_bits = font_bits;
                                        sec_slot.generation = generation;
                                        sec_slot.display_mode = state.display_cfg.mode;
                                        sec_slot.tag_marker = state.tag_marker;
                                        sec_slot.hide_karaoke_only =
                                            state.hide_karaoke_only_markers;
                                        sec_slot.max_chars = state.display_cfg.max_chars;
                                        sec_slot.matched = false;
                                        sec_slot.galley = Some(Arc::clone(g));
                                        if let Some(ref mut buf) = sec_slot.ascii_text {
                                            buf.clear();
                                        }
                                        sec_slot.marker_offsets.clear();
                                        sec_slot.marker_xs.clear();
                                        sec_slot.text_x_offset = 0.0;
                                    }
                                    _ => {
                                        needs_shaping = true;
                                    }
                                }
                            } else {
                                needs_shaping = true;
                            }
                        } else if !viewport_scrolled
                            && sec_slot.galley.is_none()
                            && sec_slot.matched
                            && (sec_slot
                                .ascii_text
                                .as_deref()
                                .is_some_and(|t| !t.is_empty())
                                || !sec_slot.marker_offsets.is_empty())
                        {
                            needs_shaping = true;
                        }
                    }
                    continue;
                }
                if (cache_slot.ready_mask & (1u16 << col_idx)) != 0 {
                    continue;
                }
                if cache_slot.cols[col_idx].is_some() {
                    cache_slot.ready_mask |= 1u16 << col_idx;
                    continue;
                }
                let is_empty = match col {
                    GridColumn::Style => row.style.is_empty(),
                    GridColumn::Actor => row.actor.is_empty(),
                    GridColumn::Effect => row.effect.is_empty(),
                    GridColumn::Text => {
                        row.display_text.is_empty() && row.marker_offsets.is_empty()
                    }
                    _ => false,
                };
                if is_empty {
                    if col == GridColumn::Text
                        && has_spell_rows
                        && let Some(rs) = state.spell.rows.get_mut(&row_idx)
                    {
                        rs.galley_ptr = 0;
                        rs.underlines.clear();
                    }
                    cache_slot.ready_mask |= 1u16 << col_idx;
                    continue;
                }
                if matches!(
                    col,
                    GridColumn::Layer
                        | GridColumn::MarginL
                        | GridColumn::MarginR
                        | GridColumn::MarginV
                ) {
                    let val = match col {
                        GridColumn::Layer => row.layer,
                        GridColumn::MarginL => row.margin_l,
                        GridColumn::MarginR => row.margin_r,
                        _ => row.margin_v,
                    };
                    if (0..10).contains(&val) {
                        cache_slot.ready_mask |= 1u16 << col_idx;
                        continue;
                    }
                }
                if is_numeric_grid_col(col) {
                    if !cache_slot.warm || viewport_scrolled {
                        continue;
                    }
                    needs_shaping = true;
                    continue;
                }
                if !cache_slot.warm || viewport_scrolled {
                    let can_fast_ascii = match col {
                        GridColumn::Text => {
                            (!has_spell_rows || !state.spell.rows.contains_key(&row_idx))
                                && is_printable_ascii(&row.display_text)
                        }
                        GridColumn::Actor => is_printable_ascii(&row.actor),
                        GridColumn::Effect => is_printable_ascii(&row.effect),
                        _ => false,
                    };
                    if can_fast_ascii {
                        continue;
                    }
                }
                needs_shaping = true;
            }
        }

        // Pass 2: Acquire `ctx.fonts_mut` at most ONCE per frame to shape all missing galleys.
        if needs_shaping {
            let mut numeric_budget = IDLE_NUMERIC_SHAPE_BUDGET;
            let mut numeric_buf = [0u8; 16];
            ctx.fonts_mut(|f| {
                for &(vis_idx, row_idx) in vis_rows {
                    let Some(&slot_u32) = state.row_cache_idx.get(row_idx) else {
                        continue;
                    };
                    if slot_u32 == u32::MAX {
                        continue;
                    }
                    let Some(row) = state.hydrated_rows.get(slot_u32 as usize) else {
                        continue;
                    };
                    let slot_idx = vis_idx & cache_mask;
                    let cache_slot = &mut state.row_galley_cache[slot_idx];
                    if cache_slot.row_idx != row_idx {
                        continue;
                    }
                    for &(col, col_idx, _, _) in active_cols {
                        if col == GridColumn::Second {
                            if let Some(sec) = second_sub_active {
                                let sec_index_rev = sec.index.revision();
                                let sec_commit_id = sec.doc.commit_id();
                                let sec_slot = &mut state.second_row_galley_cache[slot_idx];
                                if !sec_slot.matches_key(
                                    row_idx,
                                    row,
                                    sec,
                                    font_bits,
                                    generation,
                                    &state.display_cfg,
                                    state.tag_marker,
                                    state.hide_karaoke_only_markers,
                                ) {
                                    let matched_text =
                                        events_sec.and_then(|s| s.get_event(row_idx)).and_then(
                                            |ev| sec.best_match_text_for_main_event(row_idx, ev),
                                        );
                                    sec_slot.marker_xs.clear();
                                    sec_slot.text_x_offset = 0.0;
                                    let (matched, galley) = if let Some((_, raw_txt)) = matched_text
                                    {
                                        crate::format_grid_row_text(
                                            raw_txt,
                                            &state.display_cfg,
                                            state.tag_marker,
                                            state.hide_karaoke_only_markers,
                                            &mut state.second_fmt_buf,
                                            &mut state.second_marker_offsets,
                                        );
                                        let fmt_txt = state.second_fmt_buf.as_str();
                                        let offsets = state.second_marker_offsets.as_slice();
                                        let g = if fmt_txt.is_empty() && offsets.is_empty() {
                                            None
                                        } else if offsets.is_empty() {
                                            Some(f.layout_no_wrap(
                                                fmt_txt.to_owned(),
                                                font_body.clone(),
                                                Color32::PLACEHOLDER,
                                            ))
                                        } else if offsets.iter().all(|&o| o == 0) {
                                            let g = f.layout_no_wrap(
                                                fmt_txt.to_owned(),
                                                font_body.clone(),
                                                Color32::PLACEHOLDER,
                                            );
                                            #[allow(clippy::cast_precision_loss)]
                                            {
                                                sec_slot.text_x_offset =
                                                    (offsets.len() as f32) * marker_adv;
                                            }
                                            for k in 0..offsets.len() {
                                                #[allow(clippy::cast_precision_loss)]
                                                sec_slot
                                                    .marker_xs
                                                    .push((k as f32 + 0.5) * marker_adv);
                                            }
                                            Some(g)
                                        } else {
                                            let job = marker_text_job(
                                                fmt_txt,
                                                offsets,
                                                marker_adv,
                                                &font_body,
                                                Color32::PLACEHOLDER,
                                            );
                                            let g = f.layout_job(job);
                                            populate_marker_xs(
                                                fmt_txt,
                                                offsets,
                                                marker_adv,
                                                &g,
                                                &mut sec_slot.marker_xs,
                                            );
                                            Some(g)
                                        };
                                        (true, g)
                                    } else {
                                        let dash = match &mut state.second_unmatched_galley {
                                            Some((fb, cached_gen, g))
                                                if *fb == font_bits
                                                    && *cached_gen == generation =>
                                            {
                                                Arc::clone(g)
                                            }
                                            slot => {
                                                let g = f.layout_no_wrap(
                                                    "—".to_owned(),
                                                    font_body.clone(),
                                                    Color32::PLACEHOLDER,
                                                );
                                                *slot =
                                                    Some((font_bits, generation, Arc::clone(&g)));
                                                g
                                            }
                                        };
                                        (false, Some(dash))
                                    };
                                    sec_slot.row_idx = row_idx;
                                    sec_slot.row_meta_rev = row.meta_rev;
                                    sec_slot.second_index_rev = sec_index_rev;
                                    sec_slot.second_commit_id = sec_commit_id;
                                    sec_slot.font_bits = font_bits;
                                    sec_slot.generation = generation;
                                    sec_slot.display_mode = state.display_cfg.mode;
                                    sec_slot.tag_marker = state.tag_marker;
                                    sec_slot.hide_karaoke_only = state.hide_karaoke_only_markers;
                                    sec_slot.max_chars = state.display_cfg.max_chars;
                                    sec_slot.matched = matched;
                                    sec_slot.galley = galley;
                                    if let Some(ref mut buf) = sec_slot.ascii_text {
                                        buf.clear();
                                    }
                                    sec_slot.marker_offsets.clear();
                                } else if !viewport_scrolled
                                    && sec_slot.galley.is_none()
                                    && sec_slot.matched
                                    && (sec_slot
                                        .ascii_text
                                        .as_deref()
                                        .is_some_and(|t| !t.is_empty())
                                        || !sec_slot.marker_offsets.is_empty())
                                {
                                    let txt = sec_slot.ascii_text.as_deref().unwrap_or("");
                                    let offsets = sec_slot.marker_offsets.as_slice();
                                    sec_slot.marker_xs.clear();
                                    sec_slot.text_x_offset = 0.0;
                                    sec_slot.galley = if offsets.is_empty() {
                                        Some(f.layout_no_wrap(
                                            txt.to_owned(),
                                            font_body.clone(),
                                            Color32::PLACEHOLDER,
                                        ))
                                    } else if offsets.iter().all(|&o| o == 0) {
                                        let g = f.layout_no_wrap(
                                            txt.to_owned(),
                                            font_body.clone(),
                                            Color32::PLACEHOLDER,
                                        );
                                        #[allow(clippy::cast_precision_loss)]
                                        {
                                            sec_slot.text_x_offset =
                                                (offsets.len() as f32) * marker_adv;
                                        }
                                        for k in 0..offsets.len() {
                                            #[allow(clippy::cast_precision_loss)]
                                            sec_slot.marker_xs.push((k as f32 + 0.5) * marker_adv);
                                        }
                                        Some(g)
                                    } else {
                                        let job = marker_text_job(
                                            txt,
                                            offsets,
                                            marker_adv,
                                            &font_body,
                                            Color32::PLACEHOLDER,
                                        );
                                        let g = f.layout_job(job);
                                        populate_marker_xs(
                                            txt,
                                            offsets,
                                            marker_adv,
                                            &g,
                                            &mut sec_slot.marker_xs,
                                        );
                                        Some(g)
                                    };
                                }
                            }
                            continue;
                        }
                        if (cache_slot.ready_mask & (1u16 << col_idx)) != 0
                            || cache_slot.cols[col_idx].is_some()
                        {
                            continue;
                        }
                        let is_empty = match col {
                            GridColumn::Style => row.style.is_empty(),
                            GridColumn::Actor => row.actor.is_empty(),
                            GridColumn::Effect => row.effect.is_empty(),
                            GridColumn::Text => {
                                row.display_text.is_empty() && row.marker_offsets.is_empty()
                            }
                            _ => false,
                        };
                        if is_empty {
                            cache_slot.ready_mask |= 1u16 << col_idx;
                            continue;
                        }
                        if matches!(
                            col,
                            GridColumn::Layer
                                | GridColumn::MarginL
                                | GridColumn::MarginR
                                | GridColumn::MarginV
                        ) {
                            let val = match col {
                                GridColumn::Layer => row.layer,
                                GridColumn::MarginL => row.margin_l,
                                GridColumn::MarginR => row.margin_r,
                                _ => row.margin_v,
                            };
                            if (0..10).contains(&val) {
                                cache_slot.ready_mask |= 1u16 << col_idx;
                                continue;
                            }
                        }
                        if is_numeric_grid_col(col) {
                            if !cache_slot.warm || viewport_scrolled || numeric_budget == 0 {
                                continue;
                            }
                            numeric_budget -= 1;
                        }
                        if !cache_slot.warm || viewport_scrolled {
                            let can_fast_ascii = match col {
                                GridColumn::Text if viewport_scrolled => {
                                    (!has_spell_rows || !state.spell.rows.contains_key(&row_idx))
                                        && is_printable_ascii(&row.display_text)
                                }
                                GridColumn::Actor if viewport_scrolled => {
                                    is_printable_ascii(&row.actor)
                                }
                                GridColumn::Effect if viewport_scrolled => {
                                    is_printable_ascii(&row.effect)
                                }
                                _ => false,
                            };
                            if can_fast_ascii {
                                continue;
                            }
                        }
                        let built = match col {
                            GridColumn::Style => {
                                if let Some(entry) = state.style_galley_cache.iter().find(|e| {
                                    e.0.as_ref() == row.style.as_ref()
                                        && e.1 == font_bits
                                        && e.2 == generation
                                }) {
                                    Arc::clone(&entry.3)
                                } else {
                                    let g = f.layout_no_wrap(
                                        row.style.to_string(),
                                        font_body.clone(),
                                        Color32::PLACEHOLDER,
                                    );
                                    if state.style_galley_cache.len() >= 64 {
                                        state.style_galley_cache.clear();
                                    }
                                    state.style_galley_cache.push((
                                        Arc::clone(&row.style),
                                        font_bits,
                                        generation,
                                        Arc::clone(&g),
                                    ));
                                    g
                                }
                            }
                            GridColumn::Text => {
                                let offsets = row.marker_offsets.as_slice();
                                if offsets.is_empty() {
                                    cache_slot.text_x_offset = 0.0;
                                    cache_slot.marker_xs.clear();
                                    f.layout_no_wrap(
                                        row.display_text.clone(),
                                        font_body.clone(),
                                        Color32::PLACEHOLDER,
                                    )
                                } else if offsets.iter().all(|&o| o == 0) {
                                    // Leading-only marker fast path: avoid LayoutJob completely!
                                    let g = f.layout_no_wrap(
                                        row.display_text.clone(),
                                        font_body.clone(),
                                        Color32::PLACEHOLDER,
                                    );
                                    #[allow(clippy::cast_precision_loss)]
                                    {
                                        cache_slot.text_x_offset =
                                            (offsets.len() as f32) * marker_adv;
                                    }
                                    cache_slot.marker_xs.clear();
                                    for k in 0..offsets.len() {
                                        #[allow(clippy::cast_precision_loss)]
                                        cache_slot.marker_xs.push((k as f32 + 0.5) * marker_adv);
                                    }
                                    g
                                } else {
                                    let job = marker_text_job(
                                        &row.display_text,
                                        offsets,
                                        marker_adv,
                                        &font_body,
                                        Color32::PLACEHOLDER,
                                    );
                                    let g = f.layout_job(job);
                                    cache_slot.text_x_offset = 0.0;
                                    populate_marker_xs(
                                        &row.display_text,
                                        offsets,
                                        marker_adv,
                                        &g,
                                        &mut cache_slot.marker_xs,
                                    );
                                    g
                                }
                            }
                            GridColumn::Actor => f.layout_no_wrap(
                                row.actor.clone(),
                                font_body.clone(),
                                Color32::PLACEHOLDER,
                            ),
                            GridColumn::Effect => f.layout_no_wrap(
                                row.effect.clone(),
                                font_body.clone(),
                                Color32::PLACEHOLDER,
                            ),
                            GridColumn::LineNumber
                            | GridColumn::Layer
                            | GridColumn::Cps
                            | GridColumn::Start
                            | GridColumn::End
                            | GridColumn::MarginL
                            | GridColumn::MarginR
                            | GridColumn::MarginV => f.layout_no_wrap(
                                format_numeric_grid_cell(col, row_idx, row, &mut numeric_buf)
                                    .to_owned(),
                                font_body.clone(),
                                Color32::PLACEHOLDER,
                            ),
                            GridColumn::Second => continue,
                        };
                        cache_slot.cols[col_idx] = Some(built);
                        cache_slot.ready_mask |= 1u16 << col_idx;
                    }
                }
            });
        }

        // Pass 3: Batch all unclipped shapes into `shapes` and flush once via `Painter::extend`
        // (replaces ~150-1200 per-shape `Context` RwLock acquisitions with 1 lock per frame!).
        // Any overflowing `Galley` cells are deferred into reusable column-batch buffers so they
        // never break the unclipped batch per row.
        let body_painter = ui.painter().clone();
        let mut shapes = std::mem::take(&mut state.paint_scratch);
        shapes.clear();
        let mut overflow_text_shapes = std::mem::take(&mut state.overflow_text_shapes);
        overflow_text_shapes.clear();
        let mut overflow_text_col: Option<(f32, f32)> = None;
        let mut clipped_cells = std::mem::take(&mut state.clipped_cells_scratch);
        clipped_cells.clear();
        let mut row_dividers = std::mem::take(&mut state.row_dividers_scratch);
        row_dividers.clear();
        let mut active_row_rect: Option<Rect> = None;
        let mut first_row_top = f32::NAN;
        let mut last_row_bottom = f32::NAN;
        let mut body_left = 0.0_f32;
        let mut digit_buf = [0u8; 16];
        let active_row = state.model.active_row();
        let mut fold_tri_cursor = 0usize;
        let fold_feathering = if state.model.folds().is_empty() {
            true
        } else {
            ui.ctx().options(|o| o.tessellation_options.feathering)
        };
        // Precompute selected non-comment timing ranges for Aegisub-style time-collision
        // highlighting (`W17b-04`): 0 heap allocations in the common single-row case, and
        // cached merged-sorted ranges for multi-row selection (`N08`).
        let mut single_sel_range: Option<(u32, u32)> = None;
        let sel_count_for_collide = state.model.selected_count();
        if sel_count_for_collide <= 1 {
            if let Some(ar) = active_row {
                let t = state.model.row_timing(ar);
                if !t.is_comment && t.start_cs < t.end_cs {
                    single_sel_range = Some((t.start_cs, t.end_cs));
                }
            }
        } else {
            let key = (state.model.selection_rev(), state.model.timing_rev());
            if state.sel_collide_key != Some(key) {
                state.sel_collide_ranges.clear();
                for sr in state.model.selected_indices() {
                    let t = state.model.row_timing(sr);
                    if !t.is_comment && t.start_cs < t.end_cs {
                        state.sel_collide_ranges.push((t.start_cs, t.end_cs));
                    }
                }
                if let Some(ar) = active_row
                    && !state.model.is_selected(ar)
                {
                    let t = state.model.row_timing(ar);
                    if !t.is_comment && t.start_cs < t.end_cs {
                        state.sel_collide_ranges.push((t.start_cs, t.end_cs));
                    }
                }
                state.sel_collide_ranges.sort_unstable();
                let mut write = 0usize;
                for read in 0..state.sel_collide_ranges.len() {
                    let (s, e) = state.sel_collide_ranges[read];
                    if write == 0 {
                        state.sel_collide_ranges[0] = (s, e);
                        write = 1;
                    } else {
                        let prev = &mut state.sel_collide_ranges[write - 1];
                        if s <= prev.1 {
                            if e > prev.1 {
                                prev.1 = e;
                            }
                        } else {
                            state.sel_collide_ranges[write] = (s, e);
                            write += 1;
                        }
                    }
                }
                state.sel_collide_ranges.truncate(write);
                state.sel_collide_key = Some(key);
            }
        }
        let batch_body_resp = if !a11y_enabled && !vis_rows.is_empty() {
            #[allow(clippy::cast_precision_loss)]
            let total_h = (vis_rows.len() as f32) * row_height;
            Some(ui.allocate_exact_size(Vec2::new(body_alloc_w, total_h), Sense::click_and_drag()))
        } else {
            None
        };

        for (local_i, &(vis_idx, row_idx)) in vis_rows.iter().enumerate() {
            let Some(&row_slot_u32) = state.row_cache_idx.get(row_idx) else {
                continue;
            };
            if row_slot_u32 == u32::MAX {
                continue;
            }
            let Some(row) = state.hydrated_rows.get(row_slot_u32 as usize) else {
                continue;
            };
            let is_comment = row.is_comment;
            let is_selected = state.model.is_selected(row_idx);
            let is_active = active_row == Some(row_idx);
            let collides_with_sel = !(is_active || is_selected || is_comment)
                && row.start_cs < row.end_cs
                && if sel_count_for_collide <= 1 {
                    single_sel_range.is_some_and(|(s0, e0)| row.start_cs < e0 && s0 < row.end_cs)
                } else {
                    let ranges = &state.sel_collide_ranges;
                    let idx = ranges.partition_point(|&(_, e0)| e0 <= row.start_cs);
                    idx < ranges.len() && ranges[idx].0 < row.end_cs
                };
            let is_vis_frame = state.highlight_visible_subtitles
                && video_time_cs
                    .is_some_and(|t| !is_comment && row.start_cs <= t && t < row.end_cs);

            let (row_rect, row_resp) = if let Some((batch_rect, _)) = batch_body_resp {
                #[allow(clippy::cast_precision_loss)]
                let top = batch_rect.top() + (local_i as f32) * row_height;
                (
                    Rect::from_min_max(
                        Pos2::new(batch_rect.left(), top),
                        Pos2::new(batch_rect.right(), top + row_height),
                    ),
                    None,
                )
            } else {
                let (r, resp) = ui.allocate_exact_size(
                    Vec2::new(body_alloc_w, row_height),
                    Sense::click_and_drag(),
                );
                if a11y_enabled {
                    a11y::emit_grid_row(
                        &ctx,
                        resp.id,
                        vis_idx,
                        row_idx,
                        row.start_cs,
                        row.end_cs,
                        row.style.as_ref(),
                        &row.display_text,
                        is_selected,
                        is_active,
                        r,
                    );
                    if is_active {
                        a11y_active_node = Some(resp.id.accesskit_id());
                    }
                }
                (r, Some(resp))
            };
            let y_top = snap_px(row_rect.top(), ppp);
            let y_bot = snap_px(row_rect.bottom(), ppp);
            let row_fill_rect = Rect::from_min_max(
                Pos2::new(row_rect.left(), y_top),
                Pos2::new(row_rect.right(), y_bot),
            );
            if first_row_top.is_nan() {
                first_row_top = y_top;
                body_left = row_rect.left();
            }
            last_row_bottom = y_bot;

            let folds = state.model.folds();
            let fold_hdr = if folds.is_empty() {
                None
            } else {
                state.model.fold_header_at(row_idx)
            };
            let collapsed_fold_count = fold_hdr.and_then(|(c, cnt)| c.then_some(cnt));
            let in_expanded_fold = !folds.is_empty()
                && collapsed_fold_count.is_none()
                && folds
                    .iter()
                    .take_while(|f| f.start <= row_idx)
                    .any(|f| !f.collapsed && f.end >= row_idx);

            let base_bg = if use_classic_light {
                if is_active || is_selected {
                    if is_comment {
                        Color32::from_rgb(211, 238, 238)
                    } else {
                        Color32::from_rgb(206, 255, 231)
                    }
                } else if collapsed_fold_count.is_some() {
                    rgba(palette.grid_fold_collapsed_bg)
                } else if is_comment {
                    Color32::from_rgb(216, 222, 245)
                } else if is_vis_frame || collides_with_sel {
                    Color32::from_rgb(255, 253, 234)
                } else {
                    Color32::WHITE
                }
            } else if (is_active || is_selected) && is_comment {
                rgba(palette.grid_selected_comment_bg)
            } else if is_active {
                rgba(palette.grid_active_bg)
            } else if is_selected {
                rgba(palette.grid_selected_bg)
            } else if collapsed_fold_count.is_some() {
                rgba(palette.grid_fold_collapsed_bg)
            } else if is_comment {
                rgba(palette.grid_comment_bg)
            } else if is_vis_frame || collides_with_sel {
                inframe_tint_bg(palette, row_idx % 2 == 1)
            } else if row_idx % 2 == 1 {
                rgba(palette.grid_zebra_bg)
            } else {
                rgba(palette.grid_bg)
            };
            let bg = if in_expanded_fold
                && !(is_active || is_selected || is_comment || is_vis_frame || collides_with_sel)
            {
                blend_tint_over(base_bg, palette.grid_fold_expanded_tint)
            } else {
                base_bg
            };

            shapes.push(Shape::rect_filled(row_fill_rect, 0.0, bg));

            let text_col = if use_classic_light {
                if collides_with_sel {
                    Color32::from_rgb(235, 0, 0)
                } else if collapsed_fold_count.is_some() && !(is_active || is_selected) {
                    crate::contrast_ink_for_fill(bg, palette)
                } else if is_comment {
                    Color32::from_rgb(56, 70, 110)
                } else {
                    Color32::from_rgb(16, 16, 16)
                }
            } else if is_selected || is_active {
                if is_comment {
                    selected_comment_ink_color(palette, bg)
                } else {
                    let sel_fg = rgba(palette.selection_text);
                    if is_light_color32(bg) == is_light_color32(sel_fg) {
                        rgba(palette.text_primary)
                    } else {
                        sel_fg
                    }
                }
            } else if collides_with_sel {
                if is_light_color32(bg) {
                    Color32::from_rgb(220, 12, 18)
                } else {
                    Color32::from_rgb(255, 114, 114)
                }
            } else if collapsed_fold_count.is_some() {
                crate::contrast_ink_for_fill(bg, palette)
            } else if is_comment {
                dark_comment_text_color(palette)
            } else {
                rgba(palette.text_primary)
            };

            let cy = row_rect.center().y;
            let slot_idx = vis_idx & cache_mask;
            let raw_slot = &state.row_galley_cache[slot_idx];
            let valid_slot = (raw_slot.row_idx == row_idx).then_some(raw_slot);

            for &(col, col_idx, x_rel, col_w) in active_cols {
                let cx = row_rect.left() + x_rel;
                match col {
                    GridColumn::Second => {
                        if let Some(sec) = second_sub_active
                            && let Some(sec_slot) = state.second_row_galley_cache.get(slot_idx)
                            && sec_slot.matches_key(
                                row_idx,
                                row,
                                sec,
                                font_bits,
                                generation,
                                &state.display_cfg,
                                state.tag_marker,
                                state.hide_karaoke_only_markers,
                            )
                        {
                            let sec_col = if is_selected || is_active {
                                crate::contrast_second_sub_col(bg, sec_slot.matched, palette)
                            } else if sec_slot.matched {
                                second_matched_col
                            } else {
                                second_unmatched_col
                            };
                            if let Some(ref cell_galley) = sec_slot.galley {
                                let gsize = cell_galley.size();
                                let gx = cx + CELL_LEFT_PAD;
                                let pos =
                                    Pos2::new(gx + sec_slot.text_x_offset, cy - gsize.y * 0.5);
                                let mxs = sec_slot.marker_xs.as_slice();
                                let trailing_right =
                                    mxs.last().map_or(0.0, |&mx| mx + marker_d * 0.5);
                                let content_w =
                                    (gsize.x + sec_slot.text_x_offset).max(trailing_right);
                                if !mxs.is_empty() {
                                    let marker_col = Color32::from_rgba_unmultiplied(
                                        sec_col.r(),
                                        sec_col.g(),
                                        sec_col.b(),
                                        marker_alpha,
                                    );
                                    let max_mx = cx + col_w - marker_d * 0.5;
                                    for &x_rel_m in mxs {
                                        let mx = gx + x_rel_m;
                                        if mx <= max_mx {
                                            push_tag_marker_shapes(
                                                &mut shapes,
                                                Pos2::new(mx, cy),
                                                state.tag_marker,
                                                marker_d,
                                                marker_col,
                                            );
                                        }
                                    }
                                }
                                if content_w + CELL_LEFT_PAD > col_w {
                                    let cell_rect = Rect::from_min_max(
                                        Pos2::new(cx, y_top),
                                        Pos2::new(cx + col_w, y_bot),
                                    );
                                    clipped_cells.push(ClippedCellGalley {
                                        col_idx,
                                        tall_clip: (gsize.y > row_height).then_some(cell_rect),
                                        pos,
                                        galley: Arc::clone(cell_galley),
                                        color: sec_col,
                                    });
                                } else {
                                    shapes.push(Shape::galley(
                                        pos,
                                        Arc::clone(cell_galley),
                                        sec_col,
                                    ));
                                }
                            } else if sec_slot.matched
                                && (sec_slot
                                    .ascii_text
                                    .as_deref()
                                    .is_some_and(|t| !t.is_empty())
                                    || !sec_slot.marker_offsets.is_empty())
                            {
                                let txt = sec_slot.ascii_text.as_deref().unwrap_or("");
                                state.ascii_galleys.push_text_with_markers(
                                    &mut shapes,
                                    txt,
                                    sec_slot.marker_offsets.as_slice(),
                                    state.tag_marker,
                                    marker_d,
                                    marker_adv,
                                    marker_alpha,
                                    cx,
                                    cy,
                                    col_w,
                                    sec_col,
                                );
                            }
                        }
                    }
                    GridColumn::LineNumber => {
                        let cell_rect =
                            Rect::from_min_max(Pos2::new(cx, y_top), Pos2::new(cx + col_w, y_bot));
                        let mut cell_text_col = text_col;
                        if let Some(num_base) = state.line_num_bg_override {
                            let num_bg = if is_active || is_selected {
                                Color32::from_rgb(
                                    num_base.r().saturating_sub(24),
                                    num_base.g().saturating_sub(14),
                                    num_base.b().saturating_sub(18),
                                )
                            } else {
                                num_base
                            };
                            cell_text_col = if collides_with_sel {
                                if is_light_color32(num_bg) {
                                    // Vivid Aegisub crimson meeting WCAG AA (>= 4.5:1) on light green gutters.
                                    Color32::from_rgb(192, 0, 0)
                                } else {
                                    Color32::from_rgb(255, 114, 114)
                                }
                            } else {
                                crate::contrast_ink_for_fill(num_bg, palette)
                            };
                            shapes.push(Shape::rect_filled(cell_rect, 0.0, num_bg));
                        } else if use_classic_light {
                            let num_bg = if is_active || is_selected {
                                Color32::from_rgb(156, 226, 180)
                            } else {
                                Color32::from_rgb(196, 236, 201)
                            };
                            if collides_with_sel {
                                cell_text_col = Color32::from_rgb(175, 0, 0);
                            }
                            shapes.push(Shape::rect_filled(cell_rect, 0.0, num_bg));
                        }
                        if let Some((collapsed, _cnt)) = fold_hdr {
                            let fold_accent = rgba(palette.grid_fold_frame_border);
                            if collapsed {
                                let bar_rect = Rect::from_min_max(
                                    cell_rect.min,
                                    Pos2::new(
                                        snap_px(cell_rect.left() + 3.0, ppp),
                                        cell_rect.bottom(),
                                    ),
                                );
                                shapes.push(Shape::rect_filled(bar_rect, 0.0, fold_accent));
                            }
                            let mx = cell_rect.left() + if collapsed { 8.5 } else { 7.5 };
                            let my = cell_rect.center().y;
                            let mx_bits = mx.to_bits();
                            let center_y_bits = my.to_bits();
                            let ppp_bits = ppp.to_bits();
                            let cached_mesh = state
                                .fold_tri_cache
                                .get(fold_tri_cursor)
                                .filter(|c| {
                                    c.mx_bits == mx_bits
                                        && c.my_bits == center_y_bits
                                        && c.collapsed == collapsed
                                        && c.color == cell_text_col
                                        && c.ppp_bits == ppp_bits
                                        && c.feathering == fold_feathering
                                })
                                .map(|c| Arc::clone(&c.mesh));
                            let mesh = if let Some(m) = cached_mesh {
                                m
                            } else {
                                let m = build_fold_tri_mesh(
                                    mx,
                                    my,
                                    collapsed,
                                    cell_text_col,
                                    ppp,
                                    fold_feathering,
                                );
                                let entry = crate::CachedFoldTriMesh {
                                    mx_bits,
                                    my_bits: center_y_bits,
                                    collapsed,
                                    color: cell_text_col,
                                    ppp_bits,
                                    feathering: fold_feathering,
                                    mesh: Arc::clone(&m),
                                };
                                if fold_tri_cursor < state.fold_tri_cache.len() {
                                    state.fold_tri_cache[fold_tri_cursor] = entry;
                                } else {
                                    state.fold_tri_cache.push(entry);
                                }
                                m
                            };
                            fold_tri_cursor += 1;
                            shapes.push(Shape::Mesh(mesh));
                        }
                        if let Some(cell_galley) = valid_slot.and_then(|s| s.cols[col_idx].as_ref())
                        {
                            let gsize = cell_galley.size();
                            shapes.push(Shape::galley(
                                Pos2::new(cx + (col_w - gsize.x) * 0.5, cy - gsize.y * 0.5),
                                Arc::clone(cell_galley),
                                cell_text_col,
                            ));
                        } else {
                            #[allow(clippy::cast_possible_truncation)]
                            let bytes = format_u32_bytes((row_idx + 1) as u32, &mut digit_buf);
                            state.ascii_galleys.push_numeric(
                                &mut shapes,
                                bytes,
                                cx,
                                cy,
                                col_w,
                                true,
                                cell_text_col,
                            );
                        }
                    }
                    GridColumn::Cps => {
                        if !row.cps_exempt {
                            let cps = row.cps;
                            let light_grid = is_light_palette(palette);
                            if cps >= state.cps_error_threshold {
                                let cell_rect = Rect::from_min_max(
                                    Pos2::new(cx, y_top),
                                    Pos2::new(cx + col_w, y_bot),
                                );
                                let tint = if use_classic_light {
                                    Color32::from_rgb(248, 166, 166)
                                } else {
                                    let c = palette.grid_cps_error;
                                    Color32::from_rgba_unmultiplied(
                                        c.r,
                                        c.g,
                                        c.b,
                                        if light_grid { 96 } else { 110 },
                                    )
                                };
                                shapes.push(Shape::rect_filled(cell_rect, 0.0, tint));
                            } else if cps >= state.cps_warn_threshold {
                                let cell_rect = Rect::from_min_max(
                                    Pos2::new(cx, y_top),
                                    Pos2::new(cx + col_w, y_bot),
                                );
                                let tint = if use_classic_light {
                                    Color32::from_rgb(255, 214, 214)
                                } else {
                                    let c = palette.grid_cps_warn;
                                    Color32::from_rgba_unmultiplied(
                                        c.r,
                                        c.g,
                                        c.b,
                                        if light_grid { 64 } else { 62 },
                                    )
                                };
                                shapes.push(Shape::rect_filled(cell_rect, 0.0, tint));
                            }
                        }
                        if let Some(cell_galley) = valid_slot.and_then(|s| s.cols[col_idx].as_ref())
                        {
                            let gsize = cell_galley.size();
                            shapes.push(Shape::galley(
                                Pos2::new(cx + (col_w - gsize.x) * 0.5, cy - gsize.y * 0.5),
                                Arc::clone(cell_galley),
                                text_col,
                            ));
                        } else {
                            let bytes = format_u32_bytes(row.cps, &mut digit_buf);
                            state.ascii_galleys.push_numeric(
                                &mut shapes,
                                bytes,
                                cx,
                                cy,
                                col_w,
                                true,
                                text_col,
                            );
                        }
                    }
                    GridColumn::Layer => {
                        if let Ok(d) = u32::try_from(row.layer)
                            && d < 10
                        {
                            state.ascii_galleys.push_small_u32(
                                &mut shapes,
                                d,
                                cx,
                                cy,
                                col_w,
                                true,
                                text_col,
                            );
                        } else if let Some(cell_galley) =
                            valid_slot.and_then(|s| s.cols[col_idx].as_ref())
                        {
                            let gsize = cell_galley.size();
                            shapes.push(Shape::galley(
                                Pos2::new(cx + (col_w - gsize.x) * 0.5, cy - gsize.y * 0.5),
                                Arc::clone(cell_galley),
                                text_col,
                            ));
                        } else {
                            let bytes = format_i32_bytes(row.layer, &mut digit_buf);
                            state.ascii_galleys.push_numeric(
                                &mut shapes,
                                bytes,
                                cx,
                                cy,
                                col_w,
                                true,
                                text_col,
                            );
                        }
                    }
                    GridColumn::MarginL | GridColumn::MarginR | GridColumn::MarginV => {
                        let val = match col {
                            GridColumn::MarginL => row.margin_l,
                            GridColumn::MarginR => row.margin_r,
                            _ => row.margin_v,
                        };
                        if let Ok(d) = u32::try_from(val)
                            && d < 10
                        {
                            state.ascii_galleys.push_small_u32(
                                &mut shapes,
                                d,
                                cx,
                                cy,
                                col_w,
                                true,
                                text_col,
                            );
                        } else if let Some(cell_galley) =
                            valid_slot.and_then(|s| s.cols[col_idx].as_ref())
                        {
                            let gsize = cell_galley.size();
                            let gx = cx + ((col_w - gsize.x) * 0.5).max(1.0);
                            shapes.push(Shape::galley(
                                Pos2::new(gx, cy - gsize.y * 0.5),
                                Arc::clone(cell_galley),
                                text_col,
                            ));
                        } else {
                            let bytes = format_i32_bytes(val, &mut digit_buf);
                            state.ascii_galleys.push_numeric(
                                &mut shapes,
                                bytes,
                                cx,
                                cy,
                                col_w,
                                true,
                                text_col,
                            );
                        }
                    }
                    GridColumn::Start | GridColumn::End => {
                        if let Some(cell_galley) = valid_slot.and_then(|s| s.cols[col_idx].as_ref())
                        {
                            let gsize = cell_galley.size();
                            let gx = cx + ((col_w - gsize.x) * 0.5).max(1.0);
                            shapes.push(Shape::galley(
                                Pos2::new(gx, cy - gsize.y * 0.5),
                                Arc::clone(cell_galley),
                                text_col,
                            ));
                        } else {
                            let cs = if col == GridColumn::Start {
                                row.start_cs
                            } else {
                                row.end_cs
                            };
                            let bytes = format_ass_time_bytes(cs, &mut digit_buf);
                            state.ascii_galleys.push_numeric(
                                &mut shapes,
                                bytes,
                                cx,
                                cy,
                                col_w,
                                true,
                                text_col,
                            );
                        }
                    }
                    GridColumn::Effect | GridColumn::Actor | GridColumn::Style => {
                        let s = match col {
                            GridColumn::Effect => row.effect.as_str(),
                            GridColumn::Actor => row.actor.as_str(),
                            _ => row.style.as_ref(),
                        };
                        if s.is_empty() {
                            continue;
                        }
                        if let Some(cell_galley) = valid_slot.and_then(|s| s.cols[col_idx].as_ref())
                        {
                            let gsize = cell_galley.size();
                            let pos = Pos2::new(cx + CELL_LEFT_PAD, cy - gsize.y * 0.5);
                            if gsize.x + CELL_LEFT_PAD > col_w && gsize.y <= row_height {
                                // W22 D19: a cut name ends in "…" inside the cell, like
                                // Aegisub's grid. When the cut galley fits the cell it joins the
                                // unclipped batch (no per-cell clip); ultra-narrow columns still
                                // clip so "…" cannot bleed into the neighbour.
                                let cut = cut_name_galley(
                                    ui.ctx(),
                                    &mut state.cut_galley_cache,
                                    cell_galley,
                                    col_w - CELL_LEFT_PAD,
                                );
                                if cut.size().x + CELL_LEFT_PAD <= col_w + 0.5 {
                                    shapes.push(Shape::galley(pos, cut, text_col));
                                } else {
                                    clipped_cells.push(ClippedCellGalley {
                                        col_idx,
                                        tall_clip: None,
                                        pos,
                                        galley: cut,
                                        color: text_col,
                                    });
                                }
                            } else if gsize.x + CELL_LEFT_PAD > col_w {
                                let cell_rect = Rect::from_min_max(
                                    Pos2::new(cx, y_top),
                                    Pos2::new(cx + col_w, y_bot),
                                );
                                clipped_cells.push(ClippedCellGalley {
                                    col_idx,
                                    tall_clip: (gsize.y > row_height).then_some(cell_rect),
                                    pos,
                                    galley: Arc::clone(cell_galley),
                                    color: text_col,
                                });
                            } else {
                                shapes.push(Shape::galley(pos, Arc::clone(cell_galley), text_col));
                            }
                        } else if col != GridColumn::Style {
                            state.ascii_galleys.push_plain_ascii(
                                &mut shapes,
                                s,
                                cx,
                                cy,
                                col_w,
                                text_col,
                            );
                        }
                    }
                    GridColumn::Text => {
                        let pill_reserve = if let Some((true, total_cnt)) = fold_hdr {
                            state.ascii_galleys.fold_badge_reserved_width(
                                total_cnt.saturating_sub(1),
                                cx,
                                col_w,
                                ppp,
                            )
                        } else {
                            0.0
                        };
                        let eff_col_w = (col_w - pill_reserve).max(0.0);
                        if eff_col_w <= CELL_LEFT_PAD {
                        } else if let Some(cs) = valid_slot
                            && let Some(ref cell_galley) = cs.cols[col_idx]
                        {
                            let gsize = cell_galley.size();
                            let gx = cx + CELL_LEFT_PAD;
                            let gy = cy - gsize.y * 0.5;
                            let text_x = gx + cs.text_x_offset;
                            let trailing_right = cs
                                .marker_xs
                                .as_slice()
                                .last()
                                .map_or(0.0, |&mx| mx + marker_d * 0.5);
                            let content_w = (gsize.x + cs.text_x_offset).max(trailing_right);
                            let overflows = content_w + CELL_LEFT_PAD > eff_col_w;
                            let tall = gsize.y > row_height;
                            let row_custom_clip = pill_reserve > 0.0 && overflows;
                            let target_shapes = if overflows && !row_custom_clip {
                                overflow_text_col = Some((x_rel, col_w));
                                &mut overflow_text_shapes
                            } else {
                                &mut shapes
                            };
                            let mxs = cs.marker_xs.as_slice();
                            if !mxs.is_empty() {
                                let marker_col = Color32::from_rgba_unmultiplied(
                                    text_col.r(),
                                    text_col.g(),
                                    text_col.b(),
                                    marker_alpha,
                                );
                                let max_mx = cx + eff_col_w - marker_d * 0.5;
                                for &x_rel_m in mxs {
                                    let mx = gx + x_rel_m;
                                    if !row_custom_clip || mx <= max_mx {
                                        push_tag_marker_shapes(
                                            target_shapes,
                                            Pos2::new(mx, cy),
                                            state.tag_marker,
                                            marker_d,
                                            marker_col,
                                        );
                                    }
                                }
                            }
                            if has_spell_rows && let Some(rs) = state.spell.rows.get_mut(&row_idx) {
                                let gptr = Arc::as_ptr(cell_galley) as usize;
                                if rs.galley_ptr != gptr {
                                    fill_spell_underlines(
                                        &row.display_text,
                                        &rs.spans,
                                        cell_galley,
                                        &mut rs.underlines,
                                    );
                                    rs.galley_ptr = gptr;
                                }
                                let uy = snap_px(row_rect.bottom() - 3.0, ppp);
                                for &(x0, x1, soft) in &rs.underlines {
                                    let stroke = if soft {
                                        Stroke::new(1.0, soft_col)
                                    } else {
                                        Stroke::new(1.5, spell_err_col)
                                    };
                                    let sx0 = text_x + x0;
                                    let sx1 = if row_custom_clip {
                                        (text_x + x1).min(cx + eff_col_w)
                                    } else {
                                        text_x + x1
                                    };
                                    if sx1 > sx0 {
                                        target_shapes.push(Shape::line_segment(
                                            [Pos2::new(sx0, uy), Pos2::new(sx1, uy)],
                                            stroke,
                                        ));
                                    }
                                }
                            }
                            let gpos = Pos2::new(text_x, gy);
                            if row_custom_clip || (overflows && tall) {
                                let cell_rect = Rect::from_min_max(
                                    Pos2::new(cx, y_top),
                                    Pos2::new(cx + eff_col_w, y_bot),
                                );
                                clipped_cells.push(ClippedCellGalley {
                                    col_idx,
                                    tall_clip: Some(cell_rect),
                                    pos: gpos,
                                    galley: Arc::clone(cell_galley),
                                    color: text_col,
                                });
                            } else {
                                target_shapes.push(Shape::galley(
                                    gpos,
                                    Arc::clone(cell_galley),
                                    text_col,
                                ));
                            }
                        } else if !row.display_text.is_empty() || !row.marker_offsets.is_empty() {
                            state.ascii_galleys.push_text_with_markers(
                                &mut shapes,
                                &row.display_text,
                                row.marker_offsets.as_slice(),
                                state.tag_marker,
                                marker_d,
                                marker_adv,
                                marker_alpha,
                                cx,
                                cy,
                                eff_col_w,
                                text_col,
                            );
                        }
                    }
                }
            }

            row_dividers.push(y_bot);
            if is_active {
                active_row_rect = Some(row_rect);
            }

            // Click / drag selection (or fold toggle when clicking the left fold marker).
            if let Some(ref resp) = row_resp {
                if resp.drag_started_by(egui::PointerButton::Primary) {
                    ctx_menu_close = true;
                    state.drag_select_anchor_row = Some(row_idx);
                    if !shift_down && !ctrl_down {
                        state.model.click(row_idx);
                        action = Some(GridAction::SelectionChanged {
                            active: state.model.active_row(),
                        });
                    }
                }
                if let Some(anchor) = state.drag_select_anchor_row
                    && pointer_down
                    && ui
                        .input(|i| i.pointer.latest_pos())
                        .is_some_and(|p| p.y >= row_rect.top() && p.y < row_rect.bottom())
                    && state.model.active_row() != Some(row_idx)
                {
                    state.model.click(anchor);
                    state.model.shift_click(row_idx);
                    action = Some(GridAction::SelectionChanged {
                        active: state.model.active_row(),
                    });
                }
                if resp.drag_stopped() || !pointer_down {
                    state.drag_select_anchor_row = None;
                }
                if resp.clicked() {
                    ctx_menu_close = true;
                    let text_col_bounds = active_cols
                        .iter()
                        .find(|c| c.0 == GridColumn::Text)
                        .map(|&(_, _, tx_rel, tx_w)| (body_left + tx_rel, tx_w));
                    apply_row_primary_click(
                        ui,
                        state,
                        row_idx,
                        row_rect,
                        resp.interact_pointer_pos(),
                        text_col_bounds,
                        ppp,
                        shift_down,
                        ctrl_down,
                        &mut action,
                    );
                }
                if resp.secondary_clicked() {
                    apply_row_secondary_click(
                        state,
                        row_idx,
                        &mut action,
                        &mut ctx_menu_opened,
                        &mut ctx_menu_opened_row,
                    );
                }
            }
        }
        if let Some((batch_rect, resp)) = batch_body_resp {
            if resp.drag_started_by(egui::PointerButton::Primary)
                && let Some(pos) = ui
                    .input(|i| i.pointer.press_origin())
                    .or_else(|| resp.interact_pointer_pos())
            {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let local_i = (((pos.y - batch_rect.top()).max(0.0) / row_height).floor() as usize)
                    .min(vis_rows.len().saturating_sub(1));
                let start_row = vis_rows[local_i].1;
                ctx_menu_close = true;
                state.drag_select_anchor_row = Some(start_row);
                if !shift_down && !ctrl_down {
                    state.model.click(start_row);
                    action = Some(GridAction::SelectionChanged {
                        active: state.model.active_row(),
                    });
                }
            }
            if resp.dragged_by(egui::PointerButton::Primary)
                && let Some(anchor) = state.drag_select_anchor_row
                && let Some(pos) = ui
                    .input(|i| i.pointer.latest_pos())
                    .or_else(|| resp.interact_pointer_pos())
            {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let local_i = (((pos.y - batch_rect.top()).max(0.0) / row_height).floor() as usize)
                    .min(vis_rows.len().saturating_sub(1));
                let cur_row = vis_rows[local_i].1;
                if state.model.active_row() != Some(cur_row) || !state.model.is_selected(anchor) {
                    state.model.click(anchor);
                    state.model.shift_click(cur_row);
                    action = Some(GridAction::SelectionChanged {
                        active: state.model.active_row(),
                    });
                }
            }
            if resp.drag_stopped() || !pointer_down {
                state.drag_select_anchor_row = None;
            }
            if let Some(pos) = resp.interact_pointer_pos() {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let local_i = (((pos.y - batch_rect.top()).max(0.0) / row_height).floor() as usize)
                    .min(vis_rows.len().saturating_sub(1));
                let row_idx = vis_rows[local_i].1;
                if resp.clicked() {
                    #[allow(clippy::cast_precision_loss)]
                    let top = batch_rect.top() + (local_i as f32) * row_height;
                    let row_rect = Rect::from_min_max(
                        Pos2::new(batch_rect.left(), top),
                        Pos2::new(batch_rect.right(), top + row_height),
                    );
                    let text_col_bounds = active_cols
                        .iter()
                        .find(|c| c.0 == GridColumn::Text)
                        .map(|&(_, _, tx_rel, tx_w)| (body_left + tx_rel, tx_w));
                    ctx_menu_close = true;
                    apply_row_primary_click(
                        ui,
                        state,
                        row_idx,
                        row_rect,
                        Some(pos),
                        text_col_bounds,
                        ppp,
                        shift_down,
                        ctrl_down,
                        &mut action,
                    );
                }
                if resp.secondary_clicked() {
                    apply_row_secondary_click(
                        state,
                        row_idx,
                        &mut action,
                        &mut ctx_menu_opened,
                        &mut ctx_menu_opened_row,
                    );
                }
            }
        } else if !pointer_down {
            state.drag_select_anchor_row = None;
        }

        let has_clipped = !overflow_text_shapes.is_empty() || !clipped_cells.is_empty();
        if has_clipped {
            if !shapes.is_empty() {
                body_painter.extend(shapes.drain(..));
            }
            if !first_row_top.is_nan() {
                if let Some((tx_rel, tw)) = overflow_text_col
                    && !overflow_text_shapes.is_empty()
                {
                    let text_clip = Rect::from_min_max(
                        Pos2::new(body_left + tx_rel, first_row_top),
                        Pos2::new(body_left + tx_rel + tw, last_row_bottom),
                    );
                    body_painter
                        .with_clip_rect(text_clip)
                        .extend(overflow_text_shapes.drain(..));
                }
                if !clipped_cells.is_empty() {
                    for &(_, col_idx, x_rel, col_w) in active_cols {
                        for cell in &clipped_cells {
                            if cell.col_idx == col_idx && cell.tall_clip.is_none() {
                                shapes.push(Shape::galley(
                                    cell.pos,
                                    Arc::clone(&cell.galley),
                                    cell.color,
                                ));
                            }
                        }
                        if !shapes.is_empty() {
                            let col_clip = Rect::from_min_max(
                                Pos2::new(body_left + x_rel, first_row_top),
                                Pos2::new(body_left + x_rel + col_w, last_row_bottom),
                            );
                            body_painter
                                .with_clip_rect(col_clip)
                                .extend(shapes.drain(..));
                        }
                    }
                    for cell in clipped_cells.drain(..) {
                        if let Some(cell_rect) = cell.tall_clip {
                            body_painter.with_clip_rect(cell_rect).galley(
                                cell.pos,
                                cell.galley,
                                cell.color,
                            );
                        }
                    }
                }
            }
        }

        // Paint compact zero-alloc `[+N]` pill badges on collapsed fold header rows AFTER
        // overflowing text so long lines never collide visually with the badge (`W18-UI-17`).
        let folds = state.model.folds();
        if !folds.is_empty()
            && !first_row_top.is_nan()
            && let Some(&(_, _, tx_rel, tx_w)) =
                active_cols.iter().find(|c| c.0 == GridColumn::Text)
        {
            let pill_col = rgba(palette.grid_fold_frame_border);
            let pill_ink = crate::contrast_ink_for_fill(pill_col, palette);
            let col_cx = body_left + tx_rel;
            for (local_i, &(_, row_idx)) in vis_rows.iter().enumerate() {
                if let Some((true, total_cnt)) = state.model.fold_header_at(row_idx) {
                    let hidden_cnt = total_cnt.saturating_sub(1);
                    #[allow(clippy::cast_precision_loss)]
                    let cy = first_row_top + (local_i as f32 + 0.5) * row_height;
                    state.ascii_galleys.push_fold_badge(
                        &mut shapes,
                        hidden_cnt,
                        col_cx,
                        cy,
                        tx_w,
                        row_height,
                        ppp,
                        pill_col,
                        pill_col,
                        pill_ink,
                    );
                }
            }
        }

        // Emit 1-px horizontal row dividers & vertical column dividers AFTER all row fills so
        // white/light cells on row `i + 1` never overpaint row `i`'s horizontal border (`W17-06`),
        // and omit the trailing outer-right vertical divider.
        if !first_row_top.is_nan() {
            let row_right = body_left + body_alloc_w;
            for &y_div in &row_dividers {
                shapes.push(Shape::line_segment(
                    [Pos2::new(body_left, y_div), Pos2::new(row_right, y_div)],
                    border_stroke,
                ));
            }
            for &(_, _, x_rel, col_w) in &active_cols[..active_cols.len().saturating_sub(1)] {
                let sx = snap_px(body_left + x_rel + col_w, ppp);
                shapes.push(Shape::line_segment(
                    [Pos2::new(sx, first_row_top), Pos2::new(sx, last_row_bottom)],
                    divider_col_stroke,
                ));
            }
        }

        // Paint crisp `1.5 px` Cyber-HUD bounding frames and `#` gutter rails around expanded
        // `Folding` groups (`O(F_visible)`, 0 heap allocations, `W18-UI-17`).
        if !folds.is_empty() && !vis_rows.is_empty() && !first_row_top.is_nan() {
            let first_vis_logical = vis_rows[0].1;
            let last_vis_logical = vis_rows[vis_rows.len() - 1].1;
            let num_col_x = active_cols
                .iter()
                .find(|c| c.0 == GridColumn::LineNumber)
                .map(|c| c.2);
            let fold_border_col = rgba(palette.grid_fold_frame_border);
            let frame_stroke = Stroke::new(1.5, fold_border_col);
            for (fi, f) in folds.iter().enumerate() {
                if f.start > last_vis_logical {
                    break;
                }
                if f.collapsed || f.end < first_vis_logical {
                    continue;
                }
                let lo = vis_rows.partition_point(|&(_, r)| r < f.start);
                let hi = vis_rows.partition_point(|&(_, r)| r <= f.end);
                if lo >= hi {
                    continue;
                }
                let first_pos = lo;
                let last_pos = hi - 1;
                let top_visible = !(vis_rows[first_pos].0 > 0
                    && state
                        .model
                        .logical_row_at_visible(vis_rows[first_pos].0 - 1)
                        .is_some_and(|r| r >= f.start));
                let bot_visible = state
                    .model
                    .logical_row_at_visible(vis_rows[last_pos].0 + 1)
                    .is_none_or(|r| r > f.end);
                let depth = folds[..fi]
                    .iter()
                    .filter(|g| {
                        !g.collapsed
                            && g.start <= f.start
                            && g.end >= f.end
                            && !(g.start == f.start && g.end == f.end)
                    })
                    .count();
                #[allow(clippy::cast_precision_loss)]
                let y0 = snap_px(
                    first_row_top
                        + (first_pos as f32) * row_height
                        + if top_visible { 1.0 } else { 0.0 },
                    ppp,
                );
                #[allow(clippy::cast_precision_loss)]
                let y1 = snap_px(
                    first_row_top + ((last_pos + 1) as f32) * row_height
                        - if bot_visible { 1.0 } else { 0.0 },
                    ppp,
                );
                #[allow(clippy::cast_precision_loss)]
                let inset_x = 1.5 + (depth.min(3) as f32) * 2.5;
                let x0 = snap_px(body_left + inset_x, ppp);
                let x1 = snap_px(body_left + avail_w - inset_x, ppp);
                if x1 > x0 + 2.0 && y1 > y0 {
                    shapes.push(Shape::line_segment(
                        [Pos2::new(x0, y0), Pos2::new(x0, y1)],
                        frame_stroke,
                    ));
                    shapes.push(Shape::line_segment(
                        [Pos2::new(x1, y0), Pos2::new(x1, y1)],
                        frame_stroke,
                    ));
                    if top_visible {
                        shapes.push(Shape::line_segment(
                            [Pos2::new(x0, y0), Pos2::new(x1, y0)],
                            frame_stroke,
                        ));
                    }
                    if bot_visible {
                        shapes.push(Shape::line_segment(
                            [Pos2::new(x0, y1), Pos2::new(x1, y1)],
                            frame_stroke,
                        ));
                    }
                }
                if let Some(nx) = num_col_x {
                    #[allow(clippy::cast_precision_loss)]
                    let rail_x = snap_px(body_left + nx + 7.5 + (depth.min(2) as f32) * 3.0, ppp);
                    #[allow(clippy::cast_precision_loss)]
                    let rail_top = if top_visible {
                        snap_px(
                            first_row_top
                                + (first_pos as f32) * row_height
                                + row_height * 0.5
                                + 3.0,
                            ppp,
                        )
                    } else {
                        y0
                    };
                    #[allow(clippy::cast_precision_loss)]
                    let rail_bot = if bot_visible {
                        snap_px(
                            first_row_top + (last_pos as f32) * row_height + row_height * 0.5,
                            ppp,
                        )
                    } else {
                        y1
                    };
                    if rail_bot > rail_top {
                        shapes.push(Shape::line_segment(
                            [Pos2::new(rail_x, rail_top), Pos2::new(rail_x, rail_bot)],
                            frame_stroke,
                        ));
                    }
                    if bot_visible {
                        shapes.push(Shape::line_segment(
                            [
                                Pos2::new(rail_x, rail_bot),
                                Pos2::new(snap_px(rail_x + 5.0, ppp), rail_bot),
                            ],
                            frame_stroke,
                        ));
                    }
                }
            }
        }

        // Draw active focus outline directly on snapped row divider boundaries with StrokeKind::Middle
        // so the 1-physical-px focus border cleanly replaces the divider without shrinking row fill.
        if let Some(ar) = active_row_rect {
            let half_px = border_stroke.width * 0.5;
            let focus_rect = Rect::from_min_max(
                Pos2::new(snap_px(ar.left() + half_px, ppp), snap_px(ar.top(), ppp)),
                Pos2::new(
                    snap_px(ar.right() - half_px, ppp),
                    snap_px(ar.bottom(), ppp),
                ),
            );
            shapes.push(Shape::rect_stroke(
                focus_rect,
                0.0,
                active_stroke,
                egui::StrokeKind::Middle,
            ));
        }
        if !shapes.is_empty() {
            body_painter.extend(shapes.drain(..));
        }
        state.paint_scratch = shapes;
        state.overflow_text_shapes = overflow_text_shapes;
        state.clipped_cells_scratch = clipped_cells;
        state.row_dividers_scratch = row_dividers;
    });

    let raw_y = out_scroll.state.clamped_offset().y;
    let tol = (prev_scroll_y.abs() * 5e-7).max(0.05);
    let snapped_y = if !has_wheel_event && !pointer_down && (raw_y - prev_scroll_y).abs() <= tol {
        prev_scroll_y
    } else {
        let delta = raw_y - prev_scroll_y;
        let credit_id = out_scroll.id.with("wheel_credit_y");
        let mut credit = if has_wheel_event || pointer_down {
            0.0_f32
        } else {
            ctx.data_mut(|d| d.get_temp::<f32>(credit_id).unwrap_or(0.0))
        };
        let next_y = if !has_wheel_event && (pointer_down || credit == 0.0) {
            credit = 0.0;
            snap_scroll_y(raw_y)
        } else {
            let eff_delta = if credit != 0.0 && credit.signum() == delta.signum() {
                if delta.abs() <= credit.abs() {
                    credit -= delta;
                    0.0
                } else {
                    let rem = delta - credit;
                    credit = 0.0;
                    rem
                }
            } else {
                credit = 0.0;
                delta
            };
            if eff_delta == 0.0 {
                prev_scroll_y
            } else if eff_delta.abs() < row_height {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let base_row =
                    ((prev_scroll_y / row_height).round().max(0.0) as usize).min(max_top_row);
                let next_row = if eff_delta > 0.0 {
                    (base_row + 1).min(max_top_row)
                } else {
                    base_row.saturating_sub(1)
                };
                #[allow(clippy::cast_precision_loss)]
                let target_y = (next_row as f32) * row_height;
                let step = target_y - prev_scroll_y;
                if step != 0.0 {
                    credit = step - eff_delta;
                }
                target_y
            } else {
                let target_y = snap_scroll_y(prev_scroll_y + eff_delta);
                let step = target_y - prev_scroll_y;
                if step != 0.0 && (step - eff_delta).signum() == step.signum() {
                    credit = step - eff_delta;
                }
                target_y
            }
        };
        if credit == 0.0 {
            if !has_wheel_event && !pointer_down {
                ctx.data_mut(|d| d.remove::<f32>(credit_id));
            }
        } else {
            ctx.data_mut(|d| d.insert_temp(credit_id, credit));
        }
        if (next_y - raw_y).abs() > tol {
            ctx.request_repaint();
        }
        next_y
    };
    state.model.scroll_y = snapped_y;
    let next_scroll_x = if enable_horiz_scroll {
        out_scroll.state.clamped_offset().x
    } else {
        0.0
    };
    if enable_horiz_scroll && (next_scroll_x - prev_scroll_x).abs() > 0.05 {
        ctx.request_repaint();
    }
    state.scroll_x = next_scroll_x;
    if vp.empty_clicked {
        ctx_menu_close = true;
    }
    if vp.empty_secondary_clicked {
        ctx_menu_opened = true;
        ctx_menu_opened_row = None;
    }
    paint_grid_header(
        ui,
        state,
        active_cols,
        &GridHeaderDrawCtx {
            ctx: &ctx,
            header_rect,
            scrolled_left: header_rect.left() - vp.drawn_scroll_x,
            palette,
            catalog,
            font_body: &font_body,
            font_bits,
            generation,
            use_classic_light,
            ppp,
            border_stroke,
            divider_col_stroke,
        },
    );
    if a11y_enabled && let Some(gid) = a11y_grid_id {
        a11y::finish_grid_container(&ctx, gid, a11y_active_node, state.model.scroll_y);
    }

    // Single grid-level 7-cluster context menu popup (`W18-UI-13` & `W18-UI-14`), matching `File`
    // menu width, `MenuIcon` left gutter, right-aligned shortcuts/arrows, and popup open spring.
    let popup_id = ui.make_persistent_id("hlouis_subtitle_grid_ctx_menu");
    let open_cmd = if ctx_menu_opened {
        state.context_menu_row = ctx_menu_opened_row;
        state.context_menu_anchor_pos = ctx
            .pointer_interact_pos()
            .or_else(|| ctx.pointer_latest_pos());
        Some(SetOpenCommand::Bool(true))
    } else if ctx_menu_close {
        state.context_menu_row = None;
        state.context_menu_anchor_pos = None;
        Some(SetOpenCommand::Bool(false))
    } else {
        None
    };
    let is_open_or_opening =
        open_cmd == Some(SetOpenCommand::Bool(true)) || Popup::is_id_open(&ctx, popup_id);
    if open_cmd.is_some() || Popup::is_id_open(&ctx, popup_id) {
        let open_t = ui_theme::eval_popup_open_spring(&ctx, popup_id, is_open_or_opening);
        let tex_id = state.menu_icon_atlas;
        let menu_w =
            if state.context_menu_inner_w.is_finite() && state.context_menu_inner_w >= 140.0 {
                state.context_menu_inner_w
            } else {
                250.0
            };
        let menu_cfg = MenuConfig::new().close_behavior(PopupCloseBehavior::CloseOnClickOutside);
        let menu_frame_margin = Frame::menu(ui.style()).total_margin().sum();
        #[allow(clippy::cast_precision_loss)]
        let est_content_h = (GRID_CTX_MAIN_ROW_COUNT as f32) * GRID_CTX_ROW_HEIGHT
            + (GRID_CTX_MAIN_SEP_COUNT as f32) * GRID_CTX_SEP_HEIGHT;
        // W22: under the app caption bar, not the whole window.
        let content_rect = ui_theme::modal::client_rect(&ctx);
        let max_menu_h = (content_rect.height() - 8.0).max(GRID_CTX_ROW_HEIGHT * 2.0);
        let max_inner_h = (max_menu_h - menu_frame_margin.y).max(GRID_CTX_ROW_HEIGHT);
        let needs_scroll = est_content_h > max_inner_h;
        let est_menu_h = (est_content_h + menu_frame_margin.y).min(max_menu_h);
        let est_menu_w = menu_w + menu_frame_margin.x;
        let anchor = if let Some(ptr) = state.context_menu_anchor_pos {
            let est = Popup::new(
                popup_id,
                ctx.clone(),
                PopupAnchor::PointerFixed,
                ui.layer_id(),
            )
            .get_expected_size()
            .unwrap_or(Vec2::new(est_menu_w, est_menu_h));
            let est_h = est.y.min(max_menu_h);
            let x0 = if ptr.x + est.x + 6.0 <= content_rect.right() {
                ptr.x + 2.0
            } else {
                (ptr.x - est.x - 2.0).max(content_rect.left() + 4.0)
            };
            let max_y0 = (content_rect.bottom() - est_h - 4.0).max(content_rect.top() + 4.0);
            let y0 = (ptr.y - est_h * 0.5).clamp(content_rect.top() + 4.0, max_y0);
            PopupAnchor::Position(Pos2::new(snap_px(x0, ppp), snap_px(y0, ppp)))
        } else {
            PopupAnchor::PointerFixed
        };
        let mut submenu_contains_ptr = false;
        let popup_resp = Popup::new(popup_id, ctx.clone(), anchor, ui.layer_id())
            .align(egui::RectAlign::BOTTOM_START)
            .align_alternatives(&[])
            .kind(PopupKind::Menu)
            .layout(Layout::top_down_justified(Align::LEFT))
            .gap(0.0)
            .style(menu_cfg.style.clone())
            .close_behavior(PopupCloseBehavior::IgnoreClicks)
            .info(
                UiStackInfo::new(UiKind::Menu)
                    .with_tag_value(MenuConfig::MENU_CONFIG_TAG, menu_cfg),
            )
            .open_memory(open_cmd)
            .show(|ui| {
                MenuState::mark_shown(ui.ctx(), popup_id);
                if open_t < 0.999 {
                    ui.set_opacity(0.65 + 0.35 * open_t);
                }
                ui.set_min_width(menu_w);
                ui.set_max_width(menu_w);
                ui.spacing_mut().item_spacing.y = 0.0;

                let sel_count = state.model.selected_count();
                let vis_count = total_rows;
                let active_valid = state
                    .model
                    .active_row()
                    .is_some_and(|r| r < state.model.row_count());
                let has_row_ctx = state.context_menu_row.is_some()
                    && sel_count >= 1
                    && vis_count > 0
                    && active_valid;
                let can_insert = if state.model.row_count() == 0 {
                    !state.model.is_filtered()
                } else {
                    has_row_ctx
                };
                let clipboard_available = state.has_clipboard.unwrap_or(true);
                let can_paste =
                    clipboard_available && !(vis_count == 0 && state.model.is_filtered());
                let has_folds = !state.model.folds().is_empty();
                let can_create_fold = has_row_ctx && state.model.can_create_fold_from_selection();
                let active_in_fold = has_row_ctx
                    && state
                        .model
                        .active_row()
                        .is_some_and(|r| state.model.has_fold_at(r));

                let mut render_clusters = |ui: &mut Ui| {
                    ui.set_min_width(menu_w);
                    ui.set_max_width(menu_w);
                    ui.spacing_mut().item_spacing.y = 0.0;

                    // ── Cluster 1: Insert (before / after / smart-timing — ALWAYS VISIBLE) ──
                    if paint_grid_ctx_row(
                        ui,
                        tex_id,
                        None,
                        catalog
                            .get("grid-ctx-insert-before")
                            .unwrap_or("Insert (before)"),
                        "",
                        can_insert,
                        false,
                        false,
                        menu_w,
                    )
                    .clicked()
                    {
                        action = Some(GridAction::Command("subtitle/insert/before"));
                        ui.close();
                    }
                    if paint_grid_ctx_row(
                        ui,
                        tex_id,
                        None,
                        catalog
                            .get("grid-ctx-insert-after")
                            .unwrap_or("Insert (after)"),
                        "",
                        can_insert,
                        false,
                        false,
                        menu_w,
                    )
                    .clicked()
                    {
                        action = Some(GridAction::Command("subtitle/insert/after"));
                        ui.close();
                    }
                    if paint_grid_ctx_row(
                        ui,
                        tex_id,
                        Some(MenuIcon::InsertSmartTiming),
                        catalog
                            .get("grid-ctx-insert-smart")
                            .unwrap_or("Insert (smart-timing)"),
                        "",
                        can_insert,
                        false,
                        false,
                        menu_w,
                    )
                    .clicked()
                    {
                        action = Some(GridAction::InsertAfterSmart);
                        ui.close();
                    }

                    ui.separator();

                    // ── Cluster 2: Duplicate Lines, Split before/after current frame ──
                    if paint_grid_ctx_row(
                        ui,
                        tex_id,
                        Some(MenuIcon::DuplicateLines),
                        catalog
                            .get("grid-ctx-duplicate")
                            .unwrap_or("Duplicate Lines"),
                        &state.ctx_shortcuts.duplicate,
                        has_row_ctx,
                        false,
                        false,
                        menu_w,
                    )
                    .clicked()
                    {
                        action = Some(GridAction::Command("edit/line/duplicate"));
                        ui.close();
                    }
                    if paint_grid_ctx_row(
                        ui,
                        tex_id,
                        None,
                        catalog
                            .get("grid-ctx-split-before")
                            .unwrap_or("Split lines before current frame"),
                        &state.ctx_shortcuts.split_before,
                        state.has_video && has_row_ctx,
                        false,
                        false,
                        menu_w,
                    )
                    .clicked()
                    {
                        action = Some(GridAction::Command("edit/line/split/before"));
                        ui.close();
                    }
                    if paint_grid_ctx_row(
                        ui,
                        tex_id,
                        None,
                        catalog
                            .get("grid-ctx-split-after")
                            .unwrap_or("Split lines after current frame"),
                        &state.ctx_shortcuts.split_after,
                        state.has_video && has_row_ctx,
                        false,
                        false,
                        menu_w,
                    )
                    .clicked()
                    {
                        action = Some(GridAction::Command("edit/line/split/after"));
                        ui.close();
                    }

                    ui.separator();

                    // ── Cluster 3: Swap Lines, Join (concatenate / keep first / as Karaoke) ──
                    if paint_grid_ctx_row(
                        ui,
                        tex_id,
                        Some(MenuIcon::SwapLines),
                        catalog.get("grid-ctx-swap").unwrap_or("Swap Lines"),
                        "",
                        has_row_ctx && sel_count == 2,
                        false,
                        false,
                        menu_w,
                    )
                    .clicked()
                    {
                        action = Some(GridAction::Command("grid/swap"));
                        ui.close();
                    }
                    if paint_grid_ctx_row(
                        ui,
                        tex_id,
                        None,
                        catalog
                            .get("grid-ctx-join-concat")
                            .unwrap_or("Join (concatenate)"),
                        "",
                        has_row_ctx && sel_count >= 2,
                        false,
                        false,
                        menu_w,
                    )
                    .clicked()
                    {
                        action = Some(GridAction::Command("edit/line/join/concatenate"));
                        ui.close();
                    }
                    if paint_grid_ctx_row(
                        ui,
                        tex_id,
                        None,
                        catalog
                            .get("grid-ctx-join-first")
                            .unwrap_or("Join (keep first)"),
                        "",
                        has_row_ctx && sel_count >= 2,
                        false,
                        false,
                        menu_w,
                    )
                    .clicked()
                    {
                        action = Some(GridAction::Command("edit/line/join/keep_first"));
                        ui.close();
                    }
                    if paint_grid_ctx_row(
                        ui,
                        tex_id,
                        None,
                        catalog
                            .get("grid-ctx-join-kara")
                            .unwrap_or("Join (as Karaoke)"),
                        "",
                        has_row_ctx && sel_count >= 2,
                        false,
                        false,
                        menu_w,
                    )
                    .clicked()
                    {
                        action = Some(GridAction::Command("edit/line/join/as_karaoke"));
                        ui.close();
                    }

                    ui.separator();

                    // ── Cluster 4: Continuous Start / End, Recombine Lines ──
                    if paint_grid_ctx_row(
                        ui,
                        tex_id,
                        None,
                        catalog
                            .get("grid-ctx-cont-start")
                            .unwrap_or("Make times continuous (change start)"),
                        "",
                        has_row_ctx && sel_count >= 2,
                        false,
                        false,
                        menu_w,
                    )
                    .clicked()
                    {
                        action = Some(GridAction::Command("time/continuous/start"));
                        ui.close();
                    }
                    if paint_grid_ctx_row(
                        ui,
                        tex_id,
                        None,
                        catalog
                            .get("grid-ctx-cont-end")
                            .unwrap_or("Make times continuous (change end)"),
                        "",
                        has_row_ctx && sel_count >= 2,
                        false,
                        false,
                        menu_w,
                    )
                    .clicked()
                    {
                        action = Some(GridAction::Command("time/continuous/end"));
                        ui.close();
                    }
                    if paint_grid_ctx_row(
                        ui,
                        tex_id,
                        None,
                        catalog
                            .get("grid-ctx-recombine")
                            .unwrap_or("Recombine Lines"),
                        "",
                        has_row_ctx && sel_count >= 2,
                        false,
                        false,
                        menu_w,
                    )
                    .clicked()
                    {
                        action = Some(GridAction::Command("edit/line/recombine"));
                        ui.close();
                    }

                    ui.separator();

                    // ── Cluster 5: Folding >, Quick Filter..., Create audio clip ──
                    let fold_create_lbl = catalog
                        .get("grid-ctx-fold-create")
                        .unwrap_or("Create Fold from Selection");
                    let fold_toggle_lbl =
                        catalog.get("grid-ctx-fold-toggle").unwrap_or("Toggle Fold");
                    let fold_remove_lbl =
                        catalog.get("grid-ctx-fold-remove").unwrap_or("Remove Fold");
                    let fold_expand_lbl = catalog
                        .get("grid-ctx-fold-expand-all")
                        .unwrap_or("Expand All Folds");
                    let fold_collapse_lbl = catalog
                        .get("grid-ctx-fold-collapse-all")
                        .unwrap_or("Collapse All Folds");
                    let btn_font = TextStyle::Button.resolve(ui.style());
                    let fold_max_lbl_w = ui.fonts_mut(|f| {
                        [
                            fold_create_lbl,
                            fold_toggle_lbl,
                            fold_remove_lbl,
                            fold_expand_lbl,
                            fold_collapse_lbl,
                        ]
                        .iter()
                        .map(|s| {
                            f.layout_no_wrap((*s).to_owned(), btn_font.clone(), Color32::WHITE)
                                .size()
                                .x
                        })
                        .fold(0.0_f32, f32::max)
                    });
                    let fold_sub_w =
                        (GRID_CTX_TEXT_LEFT + fold_max_lbl_w.ceil() + GRID_CTX_RIGHT_PAD + 4.0)
                            .max(160.0);
                    let fold_sub_outer_w = fold_sub_w + menu_frame_margin.x;
                    let mut fold_sub_clicked = false;
                    show_grid_ctx_submenu(
                        ui,
                        tex_id,
                        Some(MenuIcon::Folding),
                        catalog.get("grid-ctx-folding").unwrap_or("Folding"),
                        menu_w,
                        fold_sub_outer_w,
                        &mut submenu_contains_ptr,
                        |ui| {
                            ui.set_min_width(fold_sub_w);
                            ui.set_max_width(fold_sub_w);
                            ui.spacing_mut().item_spacing.y = 0.0;
                            if paint_grid_ctx_row(
                                ui,
                                tex_id,
                                None,
                                fold_create_lbl,
                                "",
                                can_create_fold,
                                false,
                                false,
                                fold_sub_w,
                            )
                            .clicked()
                            {
                                action = Some(GridAction::Command("grid/fold/create"));
                                fold_sub_clicked = true;
                                ui.close();
                            }
                            if paint_grid_ctx_row(
                                ui,
                                tex_id,
                                None,
                                fold_toggle_lbl,
                                "",
                                active_in_fold,
                                false,
                                false,
                                fold_sub_w,
                            )
                            .clicked()
                            {
                                action = Some(GridAction::Command("grid/fold/toggle"));
                                fold_sub_clicked = true;
                                ui.close();
                            }
                            if paint_grid_ctx_row(
                                ui,
                                tex_id,
                                None,
                                fold_remove_lbl,
                                "",
                                active_in_fold,
                                false,
                                false,
                                fold_sub_w,
                            )
                            .clicked()
                            {
                                action = Some(GridAction::Command("grid/fold/remove"));
                                fold_sub_clicked = true;
                                ui.close();
                            }
                            ui.separator();
                            if paint_grid_ctx_row(
                                ui,
                                tex_id,
                                None,
                                fold_expand_lbl,
                                "",
                                has_folds,
                                false,
                                false,
                                fold_sub_w,
                            )
                            .clicked()
                            {
                                action = Some(GridAction::Command("grid/fold/expand_all"));
                                fold_sub_clicked = true;
                                ui.close();
                            }
                            if paint_grid_ctx_row(
                                ui,
                                tex_id,
                                None,
                                fold_collapse_lbl,
                                "",
                                has_folds,
                                false,
                                false,
                                fold_sub_w,
                            )
                            .clicked()
                            {
                                action = Some(GridAction::Command("grid/fold/collapse_all"));
                                fold_sub_clicked = true;
                                ui.close();
                            }
                        },
                    );
                    if fold_sub_clicked {
                        ui.close();
                    }
                    if paint_grid_ctx_row(
                        ui,
                        tex_id,
                        Some(MenuIcon::QuickFilter),
                        catalog
                            .get("grid-ctx-quick-filter")
                            .unwrap_or("Quick Filter..."),
                        "",
                        true,
                        false,
                        false,
                        menu_w,
                    )
                    .clicked()
                    {
                        action = Some(GridAction::Command("grid/filter/toggle"));
                        ui.close();
                    }
                    if paint_grid_ctx_row(
                        ui,
                        tex_id,
                        None,
                        catalog
                            .get("grid-ctx-create-audio-clip")
                            .unwrap_or("Create audio clip"),
                        "",
                        state.has_audio && has_row_ctx && !state.is_second_sub,
                        false,
                        false,
                        menu_w,
                    )
                    .clicked()
                    {
                        action = Some(GridAction::Command("audio/save/clip"));
                        ui.close();
                    }

                    ui.separator();

                    // ── Cluster 6: Cut / Copy / Paste / Paste Over... ──
                    if paint_grid_ctx_row(
                        ui,
                        tex_id,
                        Some(MenuIcon::CutLines),
                        catalog.get("grid-ctx-cut").unwrap_or("Cut Lines"),
                        &state.ctx_shortcuts.cut,
                        has_row_ctx,
                        false,
                        false,
                        menu_w,
                    )
                    .clicked()
                    {
                        action = Some(GridAction::Command("edit/line/cut"));
                        ui.close();
                    }
                    if paint_grid_ctx_row(
                        ui,
                        tex_id,
                        Some(MenuIcon::CopyLines),
                        catalog.get("grid-ctx-copy").unwrap_or("Copy Lines"),
                        &state.ctx_shortcuts.copy,
                        has_row_ctx,
                        false,
                        false,
                        menu_w,
                    )
                    .clicked()
                    {
                        action = Some(GridAction::Command("edit/line/copy"));
                        ui.close();
                    }
                    if paint_grid_ctx_row(
                        ui,
                        tex_id,
                        Some(MenuIcon::PasteLines),
                        catalog.get("grid-ctx-paste").unwrap_or("Paste Lines"),
                        &state.ctx_shortcuts.paste,
                        can_paste,
                        false,
                        false,
                        menu_w,
                    )
                    .clicked()
                    {
                        action = Some(GridAction::Command("edit/line/paste"));
                        ui.close();
                    }
                    if paint_grid_ctx_row(
                        ui,
                        tex_id,
                        None,
                        catalog
                            .get("grid-ctx-paste-over")
                            .unwrap_or("Paste Lines Over..."),
                        &state.ctx_shortcuts.paste_over,
                        has_row_ctx && clipboard_available,
                        false,
                        false,
                        menu_w,
                    )
                    .clicked()
                    {
                        action = Some(GridAction::Command("edit/line/paste/over"));
                        ui.close();
                    }

                    ui.separator();

                    // ── Cluster 7: Delete Lines ──
                    if paint_grid_ctx_row(
                        ui,
                        tex_id,
                        Some(MenuIcon::DeleteLines),
                        catalog.get("grid-ctx-delete").unwrap_or("Delete Lines"),
                        &state.ctx_shortcuts.delete,
                        has_row_ctx,
                        false,
                        false,
                        menu_w,
                    )
                    .clicked()
                    {
                        action = Some(GridAction::Command("edit/line/delete"));
                        ui.close();
                    }
                };

                if needs_scroll {
                    egui::ScrollArea::vertical()
                        .id_salt("hlouis_subtitle_grid_ctx_menu_scroll")
                        .max_height(max_inner_h)
                        .auto_shrink([false, true])
                        .show(ui, render_clusters);
                } else {
                    render_clusters(ui);
                }

                let menu_rect = snap_rect_px(ui.min_rect(), ppp);
                ui_theme::paint_cyber_elevation_edges(ui.painter(), menu_rect, palette, 3, 4.0);
            });
        if !ctx_menu_opened
            && let Some(inner) = &popup_resp
            && let Some(press_pos) = ctx.input(|i| {
                if i.pointer.any_pressed() {
                    i.pointer
                        .press_origin()
                        .or_else(|| i.pointer.interact_pos())
                } else {
                    None
                }
            })
        {
            let in_main = inner.response.interact_rect.contains(press_pos);
            if !in_main && !submenu_contains_ptr {
                Popup::close_id(&ctx, popup_id);
                state.context_menu_row = None;
                state.context_menu_anchor_pos = None;
            }
        }
    } else if state.context_menu_row.is_some() || state.context_menu_anchor_pos.is_some() {
        state.context_menu_row = None;
        state.context_menu_anchor_pos = None;
    }

    action
}

#[inline]
fn compute_vis_cols(
    state: &SubtitleGridState,
    avail_w: f32,
    show_second_col: bool,
    vis_cols: &mut [(GridColumn, usize, f32, f32); 13],
) -> usize {
    let mut vis_col_count = 0usize;
    let mut rel_x = 0.0_f32;
    if show_second_col {
        let mut fixed_w = 0.0_f32;
        for &col in &state.column_order {
            if !state.is_column_shown(col) || col == GridColumn::Second {
                continue;
            }
            let col_idx = SubtitleGridState::column_index(col);
            fixed_w += state.column_widths[col_idx];
        }
        let second_w = (avail_w - fixed_w).max(220.0);
        for &col in &state.column_order {
            if !state.is_column_shown(col) {
                continue;
            }
            let col_idx = SubtitleGridState::column_index(col);
            let col_w = match col {
                GridColumn::Second => second_w,
                _ => state.column_widths[col_idx],
            };
            vis_cols[vis_col_count] = (col, col_idx, rel_x, col_w);
            vis_col_count += 1;
            rel_x += col_w;
        }
    } else {
        for &col in &state.column_order {
            if col == GridColumn::Second || !state.is_column_shown(col) {
                continue;
            }
            let col_idx = SubtitleGridState::column_index(col);
            let col_w = state.column_widths[col_idx];
            vis_cols[vis_col_count] = (col, col_idx, rel_x, col_w);
            vis_col_count += 1;
            rel_x += col_w;
        }
        if vis_col_count > 0 {
            let last = &mut vis_cols[vis_col_count - 1];
            let min_w = if avail_w - last.2 < 120.0 {
                // Keep trailing Text/column readable when fixed columns compress the viewport,
                // triggering synchronized horizontal scrolling.
                state.column_widths[last.1].clamp(120.0, 280.0)
            } else if state.column_widths[last.1] > 480.0 {
                state.column_widths[last.1]
            } else {
                state.column_widths[last.1].min(120.0)
            };
            last.3 = (avail_w - last.2).max(min_w);
        }
    }
    vis_col_count
}

#[cfg(test)]
pub(crate) fn compute_vis_cols_for_test(
    state: &SubtitleGridState,
    avail_w: f32,
    show_second_col: bool,
    vis_cols: &mut [(GridColumn, usize, f32, f32); 13],
) -> usize {
    compute_vis_cols(state, avail_w, show_second_col, vis_cols)
}

#[inline]
fn hit_test_column_edge(
    active_cols: &[(GridColumn, usize, f32, f32)],
    header_left: f32,
    pointer_x: f32,
    half_hit: f32,
) -> Option<(GridColumn, usize)> {
    for &(col, col_idx, x_rel, col_w) in active_cols {
        if col == GridColumn::Second {
            continue;
        }
        let edge_x = header_left + x_rel + col_w;
        if (pointer_x - edge_x).abs() <= half_hit {
            return Some((col, col_idx));
        }
    }
    None
}

pub(crate) fn auto_fit_column_width(
    ctx: &egui::Context,
    font_body: &FontId,
    catalog: &Catalog,
    script: &ScriptFile,
    state: &SubtitleGridState,
    col: GridColumn,
) -> f32 {
    let header_label = catalog
        .get(SubtitleGridState::column_header_key(col))
        .unwrap_or("?");
    let sample_limit = state.model.visible_row_count().min(200);
    let total_rows = state.model.row_count().max(1);
    let sec = script.events_section();
    let fit_cfg = GridDisplayConfig {
        max_chars: Some(state.display_cfg.max_chars.map_or(120, |m| m.min(120))),
        ..state.display_cfg
    };
    let mut text_buf = String::with_capacity(128);
    let mut marker_buf: Vec<u16> = Vec::with_capacity(16);
    let mut time_buf = [0u8; 16];
    let max_w = ctx.fonts_mut(|f| {
        let mut measure = |text: &str| -> f32 {
            f.layout_no_wrap(text.to_owned(), font_body.clone(), Color32::WHITE)
                .size()
                .x
        };
        let mut max_w = measure(header_label);
        if col == GridColumn::LineNumber {
            return max_w.max(measure(&total_rows.to_string()));
        }
        if col == GridColumn::Cps {
            return max_w.max(measure("99"));
        }
        for vis_idx in 0..sample_limit {
            let Some(row_idx) = state.model.logical_row_at_visible(vis_idx) else {
                continue;
            };
            let Some(ev) = sec.and_then(|s| s.get_event(row_idx)) else {
                continue;
            };
            let cell_w = match col {
                GridColumn::Layer => measure(&ev.layer().to_string()),
                GridColumn::Start => {
                    let s = std::str::from_utf8(format_ass_time_bytes(
                        ev.start().as_cs(),
                        &mut time_buf,
                    ))
                    .unwrap_or("");
                    measure(s)
                }
                GridColumn::End => {
                    let s =
                        std::str::from_utf8(format_ass_time_bytes(ev.end().as_cs(), &mut time_buf))
                            .unwrap_or("");
                    measure(s)
                }
                GridColumn::Style => measure(ev.style()),
                GridColumn::Actor => measure(ev.name()),
                GridColumn::Effect => measure(ev.effect()),
                GridColumn::MarginL => measure(&ev.margin_l().to_string()),
                GridColumn::MarginR => measure(&ev.margin_r().to_string()),
                GridColumn::MarginV => measure(&ev.margin_v().to_string()),
                GridColumn::Text | GridColumn::Second => {
                    crate::format_grid_row_text(
                        ev.text(),
                        &fit_cfg,
                        state.tag_marker,
                        state.hide_karaoke_only_markers,
                        &mut text_buf,
                        &mut marker_buf,
                    );
                    measure(&text_buf)
                }
                GridColumn::LineNumber | GridColumn::Cps => 0.0,
            };
            if cell_w > max_w {
                max_w = cell_w;
            }
        }
        max_w
    });
    (max_w + 14.0).clamp(18.0, 2000.0)
}
