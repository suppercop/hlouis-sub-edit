//! Cached 29-icon duotone toolbar atlas and single-widget cached-mesh toolbar strip.

use egui::{
    Color32, Mesh, Pos2, Rect, Role, Sense, Shape, Stroke, TextureId, Ui, Vec2, WidgetInfo,
};
use i18n_catalog::Locale;
use std::sync::Arc;
use theme::Palette;
use ui_theme::icon_atlas::{IconAtlasBuilder, slot_uv};
use ui_theme::{FileMenuIcon, draw_modern_toolbar_file_icon, rgba, snap_px};

pub(crate) const TOOLBAR_ICON_COUNT: usize = 29;
const BTN_SIZE: f32 = 20.0;
const BTN_GAP: f32 = 1.5;
const SEP_W: f32 = 7.0;

#[repr(usize)]
#[derive(Clone, Copy)]
pub(crate) enum ToolbarIcon {
    New = 0,
    Open,
    Save,
    SaveAs,
    OpenMkv,
    OpenVideo,
    OpenAudio,
    Undo,
    Redo,
    Cut,
    Copy,
    Paste,
    FindReplace,
    Styles,
    StyleEditor,
    Properties,
    Fonts,
    Resample,
    ShiftTimes,
    Tpp,
    SelectLines,
    ContStart,
    ContEnd,
    SnapScene,
    JumpTo,
    Karaoke,
    Doctor,
    Hotkeys,
    Preferences,
}

pub(crate) struct ToolbarButtonDef {
    pub(crate) icon: ToolbarIcon,
    pub(crate) cmd_id: &'static str,
    pub(crate) tooltip: &'static str,
    /// `true` if a vertical separator precedes this button.
    pub(crate) sep_before: bool,
}

const TOOLBAR_BUTTONS: [ToolbarButtonDef; TOOLBAR_ICON_COUNT] = [
    ToolbarButtonDef {
        icon: ToolbarIcon::New,
        cmd_id: "subtitle/new",
        tooltip: "New subtitles (Ctrl+N)",
        sep_before: false,
    },
    ToolbarButtonDef {
        icon: ToolbarIcon::Open,
        cmd_id: "subtitle/open",
        tooltip: "Open subtitles (Ctrl+O)",
        sep_before: false,
    },
    ToolbarButtonDef {
        icon: ToolbarIcon::Save,
        cmd_id: "subtitle/save",
        tooltip: "Save subtitles (Ctrl+S)",
        sep_before: false,
    },
    ToolbarButtonDef {
        icon: ToolbarIcon::SaveAs,
        cmd_id: "subtitle/save/as",
        tooltip: "Save subtitles as... (Ctrl+Shift+S)",
        sep_before: false,
    },
    ToolbarButtonDef {
        icon: ToolbarIcon::OpenMkv,
        cmd_id: "subtitle/open/video",
        tooltip: "Open subtitles from video (MKV)",
        sep_before: true,
    },
    ToolbarButtonDef {
        icon: ToolbarIcon::OpenVideo,
        cmd_id: "video/open",
        tooltip: "Open video",
        sep_before: false,
    },
    ToolbarButtonDef {
        icon: ToolbarIcon::OpenAudio,
        cmd_id: "audio/open",
        tooltip: "Open audio",
        sep_before: false,
    },
    ToolbarButtonDef {
        icon: ToolbarIcon::Undo,
        cmd_id: "edit/undo",
        tooltip: "Undo (Ctrl+Z)",
        sep_before: true,
    },
    ToolbarButtonDef {
        icon: ToolbarIcon::Redo,
        cmd_id: "edit/redo",
        tooltip: "Redo (Ctrl+Y)",
        sep_before: false,
    },
    ToolbarButtonDef {
        icon: ToolbarIcon::Cut,
        cmd_id: "edit/line/cut",
        tooltip: "Cut lines",
        sep_before: true,
    },
    ToolbarButtonDef {
        icon: ToolbarIcon::Copy,
        cmd_id: "edit/line/copy",
        tooltip: "Copy lines",
        sep_before: false,
    },
    ToolbarButtonDef {
        icon: ToolbarIcon::Paste,
        cmd_id: "edit/line/paste",
        tooltip: "Paste lines",
        sep_before: false,
    },
    ToolbarButtonDef {
        icon: ToolbarIcon::FindReplace,
        cmd_id: "edit/find_replace",
        tooltip: "Find and Replace (Ctrl+H)",
        sep_before: false,
    },
    ToolbarButtonDef {
        icon: ToolbarIcon::Styles,
        cmd_id: "tool/styles_manager",
        tooltip: "Styles Manager",
        sep_before: true,
    },
    ToolbarButtonDef {
        icon: ToolbarIcon::StyleEditor,
        cmd_id: "tool/style_editor",
        tooltip: "Edit active style",
        sep_before: false,
    },
    ToolbarButtonDef {
        icon: ToolbarIcon::Properties,
        cmd_id: "subtitle/properties",
        tooltip: "Script Properties",
        sep_before: false,
    },
    ToolbarButtonDef {
        icon: ToolbarIcon::Fonts,
        cmd_id: "tool/fonts_collector",
        tooltip: "Fonts Collector",
        sep_before: false,
    },
    ToolbarButtonDef {
        icon: ToolbarIcon::Resample,
        cmd_id: "tool/resample",
        tooltip: "Resample Resolution",
        sep_before: false,
    },
    ToolbarButtonDef {
        icon: ToolbarIcon::ShiftTimes,
        cmd_id: "time/shift",
        tooltip: "Shift Times (Ctrl+I)",
        sep_before: true,
    },
    ToolbarButtonDef {
        icon: ToolbarIcon::Tpp,
        cmd_id: "tool/timing_processor",
        tooltip: "Timing Post-Processor",
        sep_before: false,
    },
    ToolbarButtonDef {
        icon: ToolbarIcon::SelectLines,
        cmd_id: "tool/line/select",
        tooltip: "Select Lines",
        sep_before: false,
    },
    ToolbarButtonDef {
        icon: ToolbarIcon::ContStart,
        cmd_id: "time/continuous/start",
        tooltip: "Make Times Continuous (Start)",
        sep_before: false,
    },
    ToolbarButtonDef {
        icon: ToolbarIcon::ContEnd,
        cmd_id: "time/continuous/end",
        tooltip: "Make Times Continuous (End)",
        sep_before: false,
    },
    ToolbarButtonDef {
        icon: ToolbarIcon::SnapScene,
        cmd_id: "time/snap/scene",
        tooltip: "Snap to Scene",
        sep_before: false,
    },
    ToolbarButtonDef {
        icon: ToolbarIcon::JumpTo,
        cmd_id: "video/jump",
        tooltip: "Jump to frame/time (Ctrl+G)",
        sep_before: false,
    },
    ToolbarButtonDef {
        icon: ToolbarIcon::Karaoke,
        cmd_id: "automation/kara_templater",
        tooltip: "Apply Karaoke Template",
        sep_before: true,
    },
    ToolbarButtonDef {
        icon: ToolbarIcon::Doctor,
        cmd_id: "automation/template_doctor",
        tooltip: "Template Doctor",
        sep_before: false,
    },
    ToolbarButtonDef {
        icon: ToolbarIcon::Hotkeys,
        cmd_id: "app/hotkeys",
        tooltip: "Hotkeys Editor",
        sep_before: true,
    },
    ToolbarButtonDef {
        icon: ToolbarIcon::Preferences,
        cmd_id: "app/options",
        tooltip: "Preferences",
        sep_before: false,
    },
];

const TOOLBAR_TOOLTIPS_VI: [&str; TOOLBAR_ICON_COUNT] = [
    "Mới (Ctrl+N)",
    "Mở phụ đề (Ctrl+O)",
    "Lưu phụ đề (Ctrl+S)",
    "Lưu phụ đề thành... (Ctrl+Shift+S)",
    "Mở phụ đề từ video (MKV)",
    "Mở video",
    "Mở âm thanh",
    "Hoàn tác (Ctrl+Z)",
    "Làm lại (Ctrl+Y)",
    "Cắt dòng",
    "Chép dòng",
    "Dán dòng",
    "Tìm và thay thế (Ctrl+H)",
    "Quản lý Style",
    "Chỉnh sửa style đang chọn",
    "Thuộc tính kịch bản",
    "Trình thu thập phông chữ",
    "Đổi độ phân giải",
    "Dịch chuyển thời gian (Ctrl+I)",
    "Hậu xử lý thời gian",
    "Chọn dòng",
    "Làm liên tục thời gian (Đầu)",
    "Làm liên tục thời gian (Cuối)",
    "Bắt vào khung hình chính",
    "Nhảy tới khung hình / thời điểm (Ctrl+G)",
    "Áp dụng mẫu Karaoke",
    "Kiểm tra mẫu Karaoke",
    "Trình sửa phím tắt",
    "Tùy chọn",
];

const fn compute_toolbar_layout() -> ([f32; TOOLBAR_ICON_COUNT], [f32; 7], f32) {
    let mut btn_x = [0.0f32; TOOLBAR_ICON_COUNT];
    let mut sep_x = [0.0f32; 7];
    let mut x = 0.0f32;
    let mut s = 0usize;
    let mut i = 0usize;
    while i < TOOLBAR_ICON_COUNT {
        if TOOLBAR_BUTTONS[i].sep_before {
            sep_x[s] = x + SEP_W * 0.5;
            s += 1;
            x += SEP_W + BTN_GAP;
        }
        btn_x[i] = x;
        x += BTN_SIZE + BTN_GAP;
        i += 1;
    }
    (btn_x, sep_x, x - BTN_GAP)
}

const TOOLBAR_LAYOUT: ([f32; TOOLBAR_ICON_COUNT], [f32; 7], f32) = compute_toolbar_layout();

#[inline]
const fn pack_rgba(c: theme::Rgba8) -> u32 {
    u32::from_le_bytes([c.r, c.g, c.b, c.a])
}

#[derive(Default)]
pub(crate) struct ToolbarStripCache {
    locale: Locale,
    atlas: Option<egui::TextureHandle>,
    atlas_key: Option<(u32, bool, [u32; 9])>,
    mesh: Option<Arc<Mesh>>,
    mesh_key: Option<(u32, u32, u32, TextureId)>,
}

impl ToolbarStripCache {
    pub(crate) const fn set_locale(&mut self, locale: Locale) {
        self.locale = locale;
    }

    #[inline]
    const fn tooltip(&self, idx: usize) -> &'static str {
        match self.locale {
            Locale::Vi => TOOLBAR_TOOLTIPS_VI[idx],
            Locale::En => TOOLBAR_BUTTONS[idx].tooltip,
        }
    }

    fn expose_toolbar_accesskit(
        &self,
        ui: &mut Ui,
        strip_id: egui::Id,
        strip_rect: Rect,
        btn_top: f32,
        btn_xs: &[f32; TOOLBAR_ICON_COUNT],
    ) -> Option<usize> {
        let mut clicked = None;
        for (i, &bx) in btn_xs.iter().enumerate() {
            let btn_rect = Rect::from_min_size(
                Pos2::new(strip_rect.left() + bx, btn_top),
                Vec2::splat(BTN_SIZE),
            );
            let btn_resp = ui.interact(btn_rect, strip_id.with(("tb_btn", i)), Sense::click());
            let label = self.tooltip(i);
            btn_resp.widget_info(|| WidgetInfo::labeled(Role::Button, ui.is_enabled(), label));
            if btn_resp.clicked() {
                clicked = Some(i);
            }
        }
        clicked
    }

    fn rebuild_mesh_if_needed(
        &mut self,
        strip_rect: Rect,
        center_y: f32,
        ppp: f32,
        atlas_id: TextureId,
        btn_xs: &[f32; TOOLBAR_ICON_COUNT],
    ) {
        let mesh_key = (
            strip_rect.left().to_bits(),
            center_y.to_bits(),
            ppp.to_bits(),
            atlas_id,
        );
        if self.mesh_key == Some(mesh_key) && self.mesh.is_some() {
            return;
        }
        let mut mesh = Mesh::with_texture(atlas_id);
        mesh.vertices.reserve(TOOLBAR_ICON_COUNT * 4);
        mesh.indices.reserve(TOOLBAR_ICON_COUNT * 6);
        for (i, &bx) in btn_xs.iter().enumerate() {
            let cx = strip_rect.left() + bx + BTN_SIZE * 0.5;
            let icon_min = Pos2::new(snap_px(cx - 8.0, ppp), snap_px(center_y - 8.0, ppp));
            let icon_rect = Rect::from_min_size(icon_min, Vec2::splat(16.0));
            mesh.add_rect_with_uv(
                icon_rect,
                slot_uv(TOOLBAR_BUTTONS[i].icon as usize, TOOLBAR_ICON_COUNT),
                Color32::WHITE,
            );
        }
        self.mesh = Some(Arc::new(mesh));
        self.mesh_key = Some(mesh_key);
    }

    /// Renders all 29 toolbar icons + 7 separators vertically centered within `strip_h` using a
    /// single egui interactive widget and a single cached `Arc<Mesh>` (zero steady-frame allocs).
    /// Returns `(clicked_command_id, allocated_strip_rect)`.
    pub(crate) fn show(
        &mut self,
        ui: &mut Ui,
        pal: &Palette,
        ppp: f32,
        is_light: bool,
        strip_h: f32,
    ) -> (Option<&'static str>, Rect) {
        let atlas_id = ensure_toolbar_icon_atlas(
            ui.ctx(),
            &mut self.atlas,
            &mut self.atlas_key,
            ppp,
            pal,
            is_light,
        );
        let (btn_xs, sep_xs, total_w) = &TOOLBAR_LAYOUT;
        let strip_h = strip_h.max(BTN_SIZE);
        let (strip_rect, resp) =
            ui.allocate_exact_size(Vec2::new(*total_w, strip_h), Sense::click());
        let btn_top = snap_px(strip_rect.center().y - BTN_SIZE * 0.5, ppp);
        let p = ui.painter();

        // Check hovered button only when pointer is actually over the toolbar strip.
        let mut hovered_idx: Option<usize> = None;
        if let Some(pos) = resp.hover_pos() {
            let local_x = pos.x - strip_rect.left();
            if local_x >= 0.0 && local_x <= *total_w {
                let idx = btn_xs.partition_point(|&bx| bx + BTN_SIZE < local_x);
                if idx < TOOLBAR_ICON_COUNT
                    && local_x >= btn_xs[idx]
                    && local_x <= btn_xs[idx] + BTN_SIZE
                {
                    hovered_idx = Some(idx);
                    let btn_rect = Rect::from_min_size(
                        Pos2::new(strip_rect.left() + btn_xs[idx], btn_top),
                        Vec2::splat(BTN_SIZE),
                    );
                    p.rect_filled(btn_rect, 2.0, rgba(pal.hover));
                    p.rect_stroke(
                        btn_rect,
                        2.0,
                        Stroke::new(1.0, rgba(pal.border)),
                        egui::StrokeKind::Inside,
                    );
                }
            }
        }

        // Paint 7 vertical separators centered in `strip_rect` (zero widget allocations).
        let sep_col = rgba(pal.border);
        let sep_y0 = btn_top + 2.0;
        let sep_y1 = btn_top + BTN_SIZE - 2.0;
        for &sx in sep_xs {
            let x = snap_px(strip_rect.left() + sx, ppp);
            p.rect_filled(
                Rect::from_min_max(Pos2::new(x, sep_y0), Pos2::new(x + 1.0, sep_y1)),
                0.0,
                sep_col,
            );
        }

        // Paint all 29 icons from one cached Arc<Mesh> (0 allocs, 1 draw call).
        let center_y = strip_rect.center().y;
        self.rebuild_mesh_if_needed(strip_rect, center_y, ppp, atlas_id, btn_xs);
        if let Some(ref mesh) = self.mesh {
            p.add(Shape::Mesh(Arc::clone(mesh)));
        }

        // Zero-cost AccessKit exposure: only creates per-button nodes when AccessKit is enabled.
        let a11y_clicked_idx = if ui.ctx().has_accesskit_node(resp.id) {
            self.expose_toolbar_accesskit(ui, resp.id, strip_rect, btn_top, btn_xs)
        } else {
            None
        };

        let clicked = resp.clicked();
        let clicked_idx = a11y_clicked_idx.or_else(|| {
            if clicked {
                hovered_idx.or_else(|| {
                    let pos = resp.interact_pointer_pos()?;
                    let local_x = pos.x - strip_rect.left();
                    let idx = btn_xs.partition_point(|&bx| bx + BTN_SIZE < local_x);
                    (idx < TOOLBAR_ICON_COUNT
                        && local_x >= btn_xs[idx]
                        && local_x <= btn_xs[idx] + BTN_SIZE)
                        .then_some(idx)
                })
            } else {
                None
            }
        });

        if let Some(idx) = hovered_idx {
            let _ = resp.on_hover_text(self.tooltip(idx));
        }
        (
            clicked_idx.map(|idx| TOOLBAR_BUTTONS[idx].cmd_id),
            strip_rect,
        )
    }
}

#[allow(clippy::too_many_lines)]
fn ensure_toolbar_icon_atlas(
    ctx: &egui::Context,
    atlas_tex: &mut Option<egui::TextureHandle>,
    atlas_key: &mut Option<(u32, bool, [u32; 9])>,
    ppp: f32,
    pal: &Palette,
    is_light: bool,
) -> TextureId {
    let key = (
        ppp.to_bits(),
        is_light,
        [
            pack_rgba(pal.text_primary),
            pack_rgba(pal.focus_ring),
            pack_rgba(pal.grid_cps_ok),
            pack_rgba(pal.error),
            pack_rgba(pal.warning),
            pack_rgba(pal.syntax_karaoke),
            pack_rgba(pal.syntax_tag_name),
            pack_rgba(pal.syntax_tag_value),
            pack_rgba(pal.text_secondary),
        ],
    );
    if *atlas_key == Some(key)
        && let Some(ref tex) = *atlas_tex
    {
        return tex.id();
    }

    #[allow(clippy::cast_sign_loss)]
    let slot_px = (16.0 * ppp.max(1.0)).round().clamp(16.0, 48.0) as usize;
    let mut atlas = IconAtlasBuilder::new(TOOLBAR_ICON_COUNT, slot_px);

    // Modern, theme-aware duotone palette derived from theme tokens (Light / Dark / Eye Comfort).
    let blue = rgba(pal.focus_ring);
    let blue_soft = Color32::from_rgba_unmultiplied(blue.r(), blue.g(), blue.b(), 64);
    let green = rgba(pal.grid_cps_ok);
    let green_soft = Color32::from_rgba_unmultiplied(green.r(), green.g(), green.b(), 64);
    let red = rgba(pal.error);
    let amber = rgba(pal.warning);
    let amber_soft = Color32::from_rgba_unmultiplied(amber.r(), amber.g(), amber.b(), 88);
    let purple = if is_light {
        rgba(pal.syntax_karaoke)
    } else {
        rgba(pal.syntax_tag_name)
    };
    let teal = rgba(pal.syntax_tag_value);
    let teal_soft = Color32::from_rgba_unmultiplied(teal.r(), teal.g(), teal.b(), 64);
    let neutral = rgba(pal.text_secondary);

    // 0..4, 15, 16: Modern unified vector File icons shared with the File menu.
    {
        let mut s = atlas.slot(ToolbarIcon::New as usize);
        draw_modern_toolbar_file_icon(&mut s, FileMenuIcon::NewSubtitles, pal);
    }
    {
        let mut s = atlas.slot(ToolbarIcon::Open as usize);
        draw_modern_toolbar_file_icon(&mut s, FileMenuIcon::OpenSubtitles, pal);
    }
    {
        let mut s = atlas.slot(ToolbarIcon::Save as usize);
        draw_modern_toolbar_file_icon(&mut s, FileMenuIcon::SaveSubtitles, pal);
    }
    {
        let mut s = atlas.slot(ToolbarIcon::SaveAs as usize);
        draw_modern_toolbar_file_icon(&mut s, FileMenuIcon::SaveSubtitlesAs, pal);
    }
    {
        let mut s = atlas.slot(ToolbarIcon::OpenMkv as usize);
        draw_modern_toolbar_file_icon(&mut s, FileMenuIcon::OpenFromVideo, pal);
    }
    // 5: OpenVideo (duotone frame + play)
    {
        let mut s = atlas.slot(ToolbarIcon::OpenVideo as usize);
        s.fill_rect(2.0, 3.0, 14.0, 13.0, 1.6, blue_soft);
        s.stroke_rect(2.0, 3.0, 14.0, 13.0, 1.6, 1.4, blue);
        s.fill_tri([6.4, 5.2], [11.6, 8.0], [6.4, 10.8], green);
    }
    // 6: OpenAudio (4 crisp waveform bars)
    {
        let mut s = atlas.slot(ToolbarIcon::OpenAudio as usize);
        for (x, h) in [(3.5, 4.5), (6.5, 9.5), (9.5, 6.5), (12.5, 8.5)] {
            s.line(x, 8.0 - h * 0.5, x, 8.0 + h * 0.5, 2.0, teal);
        }
    }
    // 7: Undo (curved left arrow)
    {
        let mut s = atlas.slot(ToolbarIcon::Undo as usize);
        s.line(4.0, 7.2, 10.2, 7.2, 1.9, blue);
        s.arc(10.0, 9.8, 2.6, 2.6, -1.57, 1.57, 1.9, blue);
        s.fill_tri([2.2, 7.2], [6.4, 4.0], [6.4, 10.4], blue);
    }
    // 8: Redo (curved right arrow)
    {
        let mut s = atlas.slot(ToolbarIcon::Redo as usize);
        s.line(5.8, 7.2, 12.0, 7.2, 1.9, blue);
        s.arc(6.0, 9.8, 2.6, 2.6, 1.57, 4.71, 1.9, blue);
        s.fill_tri([13.8, 7.2], [9.6, 4.0], [9.6, 10.4], blue);
    }
    // 9: Cut (crisp scissors)
    {
        let mut s = atlas.slot(ToolbarIcon::Cut as usize);
        s.line(4.5, 11.0, 12.8, 3.2, 1.6, red);
        s.line(4.5, 5.0, 12.8, 12.8, 1.6, red);
        s.stroke_circle(4.2, 11.4, 2.0, 1.4, red);
        s.stroke_circle(4.2, 4.6, 2.0, 1.4, red);
    }
    // 10: Copy (overlapping duotone sheets)
    {
        let mut s = atlas.slot(ToolbarIcon::Copy as usize);
        s.fill_rect(2.4, 2.2, 9.8, 11.0, 1.1, blue_soft);
        s.stroke_rect(2.4, 2.2, 9.8, 11.0, 1.1, 1.3, blue);
        s.fill_rect(6.2, 5.0, 13.6, 13.8, 1.1, teal_soft);
        s.stroke_rect(6.2, 5.0, 13.6, 13.8, 1.1, 1.4, teal);
    }
    // 11: Paste (clipboard + clip)
    {
        let mut s = atlas.slot(ToolbarIcon::Paste as usize);
        s.fill_rect(3.2, 3.4, 12.8, 14.0, 1.4, amber_soft);
        s.stroke_rect(3.2, 3.4, 12.8, 14.0, 1.4, 1.4, amber);
        s.fill_rect(5.4, 1.8, 10.6, 4.6, 0.9, blue);
    }
    // 12: FindReplace (lens + handle)
    {
        let mut s = atlas.slot(ToolbarIcon::FindReplace as usize);
        s.fill_circle(6.8, 6.8, 4.0, teal_soft);
        s.stroke_circle(6.8, 6.8, 4.0, 1.6, teal);
        s.line(9.8, 9.8, 13.6, 13.6, 2.2, blue);
    }
    // 13: Styles (bold vector A)
    {
        let mut s = atlas.slot(ToolbarIcon::Styles as usize);
        s.line(3.6, 13.2, 8.0, 2.8, 2.0, purple);
        s.line(8.0, 2.8, 12.4, 13.2, 2.0, purple);
        s.line(5.2, 9.8, 10.8, 9.8, 1.6, blue);
    }
    // 14: StyleEditor (vector A + edit dot)
    {
        let mut s = atlas.slot(ToolbarIcon::StyleEditor as usize);
        s.line(2.8, 12.6, 6.4, 3.4, 1.8, purple);
        s.line(6.4, 3.4, 10.0, 12.6, 1.8, purple);
        s.line(4.2, 9.6, 8.6, 9.6, 1.4, purple);
        s.fill_circle(12.2, 10.8, 2.4, amber);
    }
    // 15: Properties (modern unified FileMenuIcon::Properties)
    {
        let mut s = atlas.slot(ToolbarIcon::Properties as usize);
        draw_modern_toolbar_file_icon(&mut s, FileMenuIcon::Properties, pal);
    }
    // 16: Fonts (modern unified FileMenuIcon::FontsCollector)
    {
        let mut s = atlas.slot(ToolbarIcon::Fonts as usize);
        draw_modern_toolbar_file_icon(&mut s, FileMenuIcon::FontsCollector, pal);
    }
    // 17: Resample (duotone viewport + diagonal resize arrow)
    {
        let mut s = atlas.slot(ToolbarIcon::Resample as usize);
        s.fill_rect(2.2, 3.2, 13.8, 12.8, 1.2, teal_soft);
        s.stroke_rect(2.2, 3.2, 13.8, 12.8, 1.2, 1.4, teal);
        s.line(4.5, 11.2, 11.5, 4.8, 1.8, green);
        s.fill_tri([12.2, 4.2], [8.6, 4.4], [11.8, 7.8], green);
    }
    // 18: ShiftTimes (duotone clock face + hands)
    {
        let mut s = atlas.slot(ToolbarIcon::ShiftTimes as usize);
        s.fill_circle(8.0, 8.0, 5.8, amber_soft);
        s.stroke_circle(8.0, 8.0, 5.8, 1.5, amber);
        s.line(8.0, 8.0, 8.0, 4.2, 1.6, blue);
        s.line(8.0, 8.0, 11.2, 8.0, 1.6, red);
    }
    // 19: Tpp (2 slider tracks + handles)
    {
        let mut s = atlas.slot(ToolbarIcon::Tpp as usize);
        s.line(2.4, 5.0, 13.6, 5.0, 1.6, neutral);
        s.line(2.4, 11.0, 13.6, 11.0, 1.6, neutral);
        s.fill_circle(5.6, 5.0, 2.4, green);
        s.fill_circle(10.4, 11.0, 2.4, blue);
    }
    // 20: SelectLines (3 list rows with left highlight)
    {
        let mut s = atlas.slot(ToolbarIcon::SelectLines as usize);
        for (y, col) in [(4.0, blue), (8.0, green), (12.0, blue)] {
            s.fill_circle(3.2, y, 1.3, col);
            s.line(6.0, y, 13.4, y, 1.8, blue);
        }
    }
    // 21: ContStart (left bar + arrow)
    {
        let mut s = atlas.slot(ToolbarIcon::ContStart as usize);
        s.line(3.5, 3.2, 3.5, 12.8, 2.1, red);
        s.line(6.0, 8.0, 13.2, 8.0, 1.8, blue);
        s.fill_tri([5.2, 8.0], [8.6, 5.2], [8.6, 10.8], blue);
    }
    // 22: ContEnd (right bar + arrow)
    {
        let mut s = atlas.slot(ToolbarIcon::ContEnd as usize);
        s.line(12.5, 3.2, 12.5, 12.8, 2.1, red);
        s.line(2.8, 8.0, 10.0, 8.0, 1.8, blue);
        s.fill_tri([10.8, 8.0], [7.4, 5.2], [7.4, 10.8], blue);
    }
    // 23: SnapScene (keyframe line + dot)
    {
        let mut s = atlas.slot(ToolbarIcon::SnapScene as usize);
        s.line(8.0, 2.0, 8.0, 14.0, 2.0, purple);
        s.fill_circle(8.0, 8.0, 2.6, amber);
    }
    // 24: JumpTo (right arrow)
    {
        let mut s = atlas.slot(ToolbarIcon::JumpTo as usize);
        s.line(2.6, 8.0, 10.4, 8.0, 2.0, green);
        s.fill_tri([13.6, 8.0], [8.6, 4.0], [8.6, 12.0], green);
    }
    // 25: Karaoke (music note)
    {
        let mut s = atlas.slot(ToolbarIcon::Karaoke as usize);
        s.fill_circle(5.6, 11.6, 2.6, purple);
        s.line(7.8, 11.2, 7.8, 3.0, 1.9, purple);
        s.line(7.8, 3.2, 13.0, 4.8, 2.0, purple);
    }
    // 26: Doctor (duotone cross)
    {
        let mut s = atlas.slot(ToolbarIcon::Doctor as usize);
        s.fill_rect(2.2, 2.2, 13.8, 13.8, 2.4, green_soft);
        s.stroke_rect(2.2, 2.2, 13.8, 13.8, 2.4, 1.4, green);
        s.line(8.0, 4.6, 8.0, 11.4, 2.2, green);
        s.line(4.6, 8.0, 11.4, 8.0, 2.2, green);
    }
    // 27: Hotkeys (duotone keyboard)
    {
        let mut s = atlas.slot(ToolbarIcon::Hotkeys as usize);
        s.fill_rect(1.8, 3.6, 14.2, 12.4, 1.6, blue_soft);
        s.stroke_rect(1.8, 3.6, 14.2, 12.4, 1.6, 1.4, blue);
        for x in [4.5, 8.0, 11.5] {
            s.fill_rect(x - 1.0, 5.6, x + 1.0, 7.4, 0.3, blue);
        }
        s.line(4.4, 10.0, 11.6, 10.0, 1.6, amber);
    }
    // 28: Preferences (gear ring + center)
    {
        let mut s = atlas.slot(ToolbarIcon::Preferences as usize);
        s.fill_circle(8.0, 8.0, 5.0, blue_soft);
        s.stroke_circle(8.0, 8.0, 5.0, 1.8, blue);
        s.fill_circle(8.0, 8.0, 2.2, amber);
    }

    let img = atlas.into_color_image();
    if let Some(ref mut tex) = *atlas_tex {
        tex.set(img, egui::TextureOptions::NEAREST);
        *atlas_key = Some(key);
        tex.id()
    } else {
        let tex = ctx.load_texture("hlouis_toolbar_icons", img, egui::TextureOptions::NEAREST);
        let id = tex.id();
        *atlas_tex = Some(tex);
        *atlas_key = Some(key);
        id
    }
}
