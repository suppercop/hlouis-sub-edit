//! Cached 27-icon multi-color Cyber-HUD main toolbar atlas (7 clusters, 6 dividers),
//! `LINEAR` UV-inset rendering, iOS spring physics, and dynamic hotkey tooltips (`0` steady-frame
//! heap allocations and `0` idle repaints).

use commands::CommandRegistry;
use egui::{Color32, Mesh, Pos2, Rect, Role, Sense, Shape, TextureId, Ui, Vec2, WidgetInfo};
use i18n_catalog::{Catalog, Locale};
use std::sync::Arc;
use theme::Palette;
use ui_theme::icon_atlas::{IconAtlasBuilder, IconColors, slot_uv_inset};
use ui_theme::{
    MenuIcon, SPRING_DISABLED_OPACITY, draw_menu_icon, paint_spring_pill, rgba, snap_px,
    spring_icon_rect, step_spring_button,
};

/// Exact number of main toolbar buttons (7 clusters, 6 vertical dividers).
pub(crate) const TOOLBAR_ICON_COUNT: usize = 27;
const CLUSTER_DIVIDER_COUNT: usize = 6;
const TOOLBAR_ICON_PAD_PX: usize = 2;
const BTN_GAP: f32 = 2.0;
/// `6 px` horizontal margin left + `1 px` rule + `6 px` horizontal margin right.
const DIVIDER_SLOT_W: f32 = 13.0;

/// Live contextual enabled & toggle flags for main toolbar buttons.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct ToolbarContextFlags {
    pub(crate) can_undo: bool,
    pub(crate) can_redo: bool,
    pub(crate) has_video: bool,
    pub(crate) has_active_line: bool,
    pub(crate) detached_video: bool,
    pub(crate) spellcheck_enabled: bool,
}

impl ToolbarContextFlags {
    #[inline]
    const fn disabled_and_active_masks(self) -> (u32, u32) {
        let mut disabled = 0u32;
        if !self.has_video || !self.has_active_line {
            disabled |= (1 << ToolbarIcon::JumpStart as u32) | (1 << ToolbarIcon::JumpEnd as u32);
        }
        if !self.has_video {
            disabled |=
                (1 << ToolbarIcon::SaveScreenshot as u32) | (1 << ToolbarIcon::SaveRawFrame as u32);
        }
        if !self.can_undo {
            disabled |= 1 << ToolbarIcon::Undo as u32;
        }
        if !self.can_redo {
            disabled |= 1 << ToolbarIcon::Redo as u32;
        }

        let mut active = 0u32;
        if self.detached_video {
            active |= 1 << ToolbarIcon::DetachVideo as u32;
        }
        if self.spellcheck_enabled {
            active |= 1 << ToolbarIcon::SpellChecker as u32;
        }
        (disabled, active)
    }
}

#[repr(usize)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ToolbarIcon {
    // Cluster 1 — Subtitle File (3)
    NewSubtitles = 0,
    OpenSubtitles = 1,
    SaveSubtitles = 2,
    // Cluster 2 — Jump & Media (3)
    JumpStart = 3,
    JumpEnd = 4,
    DetachVideo = 5,
    // Cluster 3 — Lossless Video Screenshots (2)
    SaveScreenshot = 6,
    SaveRawFrame = 7,
    // Cluster 4 — Undo / Redo & Find (3)
    Undo = 8,
    Redo = 9,
    FindReplace = 10,
    // Cluster 5 — Styles & Script (4)
    StylesManager = 11,
    Properties = 12,
    Attachments = 13,
    FontsCollector = 14,
    // Cluster 6 — Timing, Translation & Quality Tools (8)
    SelectLines = 15,
    SpellChecker = 16,
    ShiftTimes = 17,
    TimingPostProcessor = 18,
    KanjiTimer = 19,
    TranslationAssistant = 20,
    StylingAssistant = 21,
    ResampleResolution = 22,
    // Cluster 7 — Automation, Sign Tracker, Karaoke & Preferences (4)
    AutomationManager = 23,
    SignMotionTracker = 24,
    KaraokeTemplates = 25,
    Preferences = 26,
}

pub(crate) struct ToolbarButtonDef {
    pub(crate) icon: ToolbarIcon,
    pub(crate) cmd_id: &'static str,
    pub(crate) ftl_key: &'static str,
    pub(crate) fallback_en: &'static str,
    /// `true` if a `1 px` cluster divider precedes this button.
    pub(crate) sep_before: bool,
}

pub(crate) const TOOLBAR_BUTTONS: [ToolbarButtonDef; TOOLBAR_ICON_COUNT] = [
    // Cluster 1 — Subtitle File (3, no Open Video)
    ToolbarButtonDef {
        icon: ToolbarIcon::NewSubtitles,
        cmd_id: "subtitle/new",
        ftl_key: "tb-main-new",
        fallback_en: "New subtitles",
        sep_before: false,
    },
    ToolbarButtonDef {
        icon: ToolbarIcon::OpenSubtitles,
        cmd_id: "subtitle/open",
        ftl_key: "tb-main-open",
        fallback_en: "Open subtitles",
        sep_before: false,
    },
    ToolbarButtonDef {
        icon: ToolbarIcon::SaveSubtitles,
        cmd_id: "subtitle/save",
        ftl_key: "tb-main-save",
        fallback_en: "Save subtitles",
        sep_before: false,
    },
    // Cluster 2 — Jump & Media (3)
    ToolbarButtonDef {
        icon: ToolbarIcon::JumpStart,
        cmd_id: "video/jump/start",
        ftl_key: "tb-main-jump-start",
        fallback_en: "Jump Video to Start",
        sep_before: true,
    },
    ToolbarButtonDef {
        icon: ToolbarIcon::JumpEnd,
        cmd_id: "video/jump/end",
        ftl_key: "tb-main-jump-end",
        fallback_en: "Jump Video to End",
        sep_before: false,
    },
    ToolbarButtonDef {
        icon: ToolbarIcon::DetachVideo,
        cmd_id: "video/detach",
        ftl_key: "tb-main-detach",
        fallback_en: "Detach Video",
        sep_before: false,
    },
    // Cluster 3 — Lossless Native-Res Video Screenshots (2)
    ToolbarButtonDef {
        icon: ToolbarIcon::SaveScreenshot,
        cmd_id: "video/frame/save",
        ftl_key: "tb-main-save-frame",
        fallback_en: "Save Video Screenshot (with Subtitles)",
        sep_before: true,
    },
    ToolbarButtonDef {
        icon: ToolbarIcon::SaveRawFrame,
        cmd_id: "video/frame/save/raw",
        ftl_key: "tb-main-save-frame-raw",
        fallback_en: "Save Raw Video Frame (without Subtitles)",
        sep_before: false,
    },
    // Cluster 4 — Undo / Redo & Find (3)
    ToolbarButtonDef {
        icon: ToolbarIcon::Undo,
        cmd_id: "edit/undo",
        ftl_key: "tb-main-undo",
        fallback_en: "Undo",
        sep_before: true,
    },
    ToolbarButtonDef {
        icon: ToolbarIcon::Redo,
        cmd_id: "edit/redo",
        ftl_key: "tb-main-redo",
        fallback_en: "Redo",
        sep_before: false,
    },
    ToolbarButtonDef {
        icon: ToolbarIcon::FindReplace,
        cmd_id: "edit/find_replace",
        ftl_key: "tb-main-find-replace",
        fallback_en: "Find & Replace",
        sep_before: false,
    },
    // Cluster 5 — Styles & Script (4)
    ToolbarButtonDef {
        icon: ToolbarIcon::StylesManager,
        cmd_id: "tool/styles_manager",
        ftl_key: "tb-main-styles",
        fallback_en: "Styles Manager",
        sep_before: true,
    },
    ToolbarButtonDef {
        icon: ToolbarIcon::Properties,
        cmd_id: "subtitle/properties",
        ftl_key: "tb-main-properties",
        fallback_en: "Properties",
        sep_before: false,
    },
    ToolbarButtonDef {
        icon: ToolbarIcon::Attachments,
        cmd_id: "subtitle/attachment",
        ftl_key: "tb-main-attachments",
        fallback_en: "Attachment List",
        sep_before: false,
    },
    ToolbarButtonDef {
        icon: ToolbarIcon::FontsCollector,
        cmd_id: "tool/fonts_collector",
        ftl_key: "tb-main-fonts",
        fallback_en: "Fonts Collector",
        sep_before: false,
    },
    // Cluster 6 — Timing, Translation & Quality Tools (8)
    ToolbarButtonDef {
        icon: ToolbarIcon::SelectLines,
        cmd_id: "tool/line/select",
        ftl_key: "tb-main-select-lines",
        fallback_en: "Select Lines",
        sep_before: true,
    },
    ToolbarButtonDef {
        icon: ToolbarIcon::SpellChecker,
        cmd_id: "subtitle/spellcheck",
        ftl_key: "tb-main-spellcheck",
        fallback_en: "Spell Checker",
        sep_before: false,
    },
    ToolbarButtonDef {
        icon: ToolbarIcon::ShiftTimes,
        cmd_id: "time/shift",
        ftl_key: "tb-main-shift-times",
        fallback_en: "Shift Times",
        sep_before: false,
    },
    ToolbarButtonDef {
        icon: ToolbarIcon::TimingPostProcessor,
        cmd_id: "tool/timing_processor",
        ftl_key: "tb-main-postprocess",
        fallback_en: "Timing Post-Processor",
        sep_before: false,
    },
    ToolbarButtonDef {
        icon: ToolbarIcon::KanjiTimer,
        cmd_id: "tool/kanji_timer",
        ftl_key: "tb-main-kanji-timer",
        fallback_en: "Kanji Timer",
        sep_before: false,
    },
    ToolbarButtonDef {
        icon: ToolbarIcon::TranslationAssistant,
        cmd_id: "tool/translation_assistant",
        ftl_key: "tb-main-translation",
        fallback_en: "Translation Assistant",
        sep_before: false,
    },
    ToolbarButtonDef {
        icon: ToolbarIcon::StylingAssistant,
        cmd_id: "tool/styling_assistant",
        ftl_key: "tb-main-styling",
        fallback_en: "Styling Assistant",
        sep_before: false,
    },
    ToolbarButtonDef {
        icon: ToolbarIcon::ResampleResolution,
        cmd_id: "tool/resample",
        ftl_key: "tb-main-resample",
        fallback_en: "Resample Resolution",
        sep_before: false,
    },
    // Cluster 7 — Automation, Sign Tracker, Karaoke & Preferences (4)
    ToolbarButtonDef {
        icon: ToolbarIcon::AutomationManager,
        cmd_id: "automation/manager",
        ftl_key: "tb-main-automation",
        fallback_en: "Automation Manager",
        sep_before: true,
    },
    ToolbarButtonDef {
        icon: ToolbarIcon::SignMotionTracker,
        cmd_id: "automation/motion_tracker",
        ftl_key: "tb-main-tracker",
        fallback_en: "Sign & Motion Tracker",
        sep_before: false,
    },
    ToolbarButtonDef {
        icon: ToolbarIcon::KaraokeTemplates,
        cmd_id: "automation/kara_templater",
        ftl_key: "tb-main-karaoke-templater",
        fallback_en: "Apply Karaoke Templates",
        sep_before: false,
    },
    ToolbarButtonDef {
        icon: ToolbarIcon::Preferences,
        cmd_id: "app/options",
        ftl_key: "tb-main-preferences",
        fallback_en: "Preferences",
        sep_before: false,
    },
];

fn compute_strip_positions(
    btn_side: f32,
) -> ([f32; TOOLBAR_ICON_COUNT], [f32; CLUSTER_DIVIDER_COUNT], f32) {
    let mut btn_x = [0.0f32; TOOLBAR_ICON_COUNT];
    let mut sep_x = [0.0f32; CLUSTER_DIVIDER_COUNT];
    let mut x = 0.0f32;
    let mut s = 0usize;
    for (i, def) in TOOLBAR_BUTTONS.iter().enumerate() {
        if def.sep_before {
            // `x` already includes a trailing `BTN_GAP` from previous button; place rule with
            // clean `6 px` horizontal margin on each side.
            x -= BTN_GAP;
            sep_x[s] = x + DIVIDER_SLOT_W * 0.5 - 0.5;
            s += 1;
            x += DIVIDER_SLOT_W;
        }
        btn_x[i] = x;
        x += btn_side + BTN_GAP;
    }
    (btn_x, sep_x, (x - BTN_GAP).max(0.0))
}

#[inline]
const fn pack_rgba(c: theme::Rgba8) -> u32 {
    u32::from_le_bytes([c.r, c.g, c.b, c.a])
}

#[inline]
fn toolbar_atlas_dims_for_ppp(ppp: f32) -> (usize, usize) {
    let safe_ppp = if ppp.is_finite() {
        ppp.clamp(1.0, 4.0)
    } else {
        1.0
    };
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let inner_px = ((20.0 * 1.15 * safe_ppp).ceil() as usize).clamp(24, 56);
    (inner_px, inner_px + TOOLBAR_ICON_PAD_PX * 2)
}

pub(crate) struct ToolbarStripCache {
    tooltip_key: Option<(Locale, u64)>,
    tooltips: [String; TOOLBAR_ICON_COUNT],
    atlas: Option<egui::TextureHandle>,
    atlas_key: Option<(usize, bool, [u32; 9])>,
    atlas_cell_px: usize,
    mesh: Option<Arc<Mesh>>,
    mesh_key: Option<(u32, u32, u32, u32, u32, TextureId)>,
    anim_mesh: Mesh,
    any_spring_active: bool,
    pub(crate) hover_t: [f32; TOOLBAR_ICON_COUNT],
}

impl Default for ToolbarStripCache {
    fn default() -> Self {
        Self {
            tooltip_key: None,
            tooltips: std::array::from_fn(|i| TOOLBAR_BUTTONS[i].fallback_en.to_owned()),
            atlas: None,
            atlas_key: None,
            atlas_cell_px: 28,
            mesh: None,
            mesh_key: None,
            anim_mesh: Mesh::default(),
            any_spring_active: false,
            hover_t: [0.0; TOOLBAR_ICON_COUNT],
        }
    }
}

impl ToolbarStripCache {
    pub(crate) fn sync_tooltips(&mut self, catalog: &Catalog, commands: &CommandRegistry) {
        let key = (catalog.locale(), commands.custom_bindings_hash());
        if self.tooltip_key == Some(key) {
            return;
        }
        let is_vi = catalog.locale() == Locale::Vi;
        for (i, def) in TOOLBAR_BUTTONS.iter().enumerate() {
            let base = catalog.get(def.ftl_key).unwrap_or(def.fallback_en);
            let slot = &mut self.tooltips[i];
            slot.clear();
            slot.push_str(base);
            if let Some(hk) = commands.primary_shortcut_label(def.cmd_id, is_vi) {
                slot.push_str(" (");
                slot.push_str(&hk);
                slot.push(')');
            }
        }
        self.tooltip_key = Some(key);
    }

    #[inline]
    fn tooltip(&self, idx: usize) -> &str {
        self.tooltips[idx].as_str()
    }

    #[allow(clippy::too_many_arguments)]
    fn expose_toolbar_accesskit(
        &self,
        ui: &mut Ui,
        strip_id: egui::Id,
        strip_rect: Rect,
        btn_top: f32,
        btn_side: f32,
        btn_xs: &[f32; TOOLBAR_ICON_COUNT],
        disabled_mask: u32,
    ) -> (Option<&'static str>, Option<usize>, bool) {
        let mut clicked_cmd = None;
        let mut hovered_btn_idx = None;
        let mut any_pointer_down = false;
        for (i, &bx) in btn_xs.iter().enumerate() {
            let enabled = (disabled_mask & (1 << i)) == 0;
            let btn_rect = Rect::from_min_size(
                Pos2::new(strip_rect.left() + bx, btn_top),
                Vec2::splat(btn_side),
            );
            let sense = if enabled {
                Sense::click()
            } else {
                Sense::hover()
            };
            let btn_resp = ui.interact(btn_rect, strip_id.with(("tb_btn", i)), sense);
            let label = self.tooltip(i);
            btn_resp.widget_info(|| WidgetInfo::labeled(Role::Button, enabled, label));
            let btn_resp = if btn_resp.hovered() {
                hovered_btn_idx = Some(i);
                btn_resp.on_hover_text(label)
            } else {
                btn_resp
            };
            if btn_resp.is_pointer_button_down_on() {
                any_pointer_down = true;
            }
            if enabled && btn_resp.clicked() {
                clicked_cmd = Some(TOOLBAR_BUTTONS[i].cmd_id);
            }
        }
        (clicked_cmd, hovered_btn_idx, any_pointer_down)
    }

    #[allow(clippy::too_many_arguments)]
    fn rebuild_mesh_if_needed(
        &mut self,
        strip_rect: Rect,
        center_y: f32,
        btn_side: f32,
        icon_side: f32,
        ppp: f32,
        atlas_id: TextureId,
        btn_xs: &[f32; TOOLBAR_ICON_COUNT],
        disabled_mask: u32,
    ) {
        let mesh_key = (
            strip_rect.left().to_bits(),
            center_y.to_bits(),
            btn_side.to_bits(),
            ppp.to_bits(),
            disabled_mask,
            atlas_id,
        );
        if self.mesh_key == Some(mesh_key) && self.mesh.is_some() {
            return;
        }
        let mut mesh = Mesh::with_texture(atlas_id);
        mesh.vertices.reserve(TOOLBAR_ICON_COUNT * 4);
        mesh.indices.reserve(TOOLBAR_ICON_COUNT * 6);
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let disabled_a = (SPRING_DISABLED_OPACITY * 255.0).round() as u8;
        let disabled_tint = Color32::from_rgba_unmultiplied(255, 255, 255, disabled_a);
        for (i, &bx) in btn_xs.iter().enumerate() {
            let cx = strip_rect.left() + bx + btn_side * 0.5;
            let icon_min = Pos2::new(
                snap_px(cx - icon_side * 0.5, ppp),
                snap_px(center_y - icon_side * 0.5, ppp),
            );
            let icon_rect = Rect::from_min_size(icon_min, Vec2::splat(icon_side));
            let tint = if (disabled_mask & (1 << i)) != 0 {
                disabled_tint
            } else {
                Color32::WHITE
            };
            mesh.add_rect_with_uv(
                icon_rect,
                slot_uv_inset(
                    TOOLBAR_BUTTONS[i].icon as usize,
                    TOOLBAR_ICON_COUNT,
                    self.atlas_cell_px,
                ),
                tint,
            );
        }
        self.mesh = Some(Arc::new(mesh));
        self.mesh_key = Some(mesh_key);
    }

    /// Renders all 27 toolbar icons across 7 clusters (+ 6 dividers) centered inside `strip_h`.
    /// Returns `(clicked_command_id, allocated_strip_rect)`.
    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    pub(crate) fn show(
        &mut self,
        ui: &mut Ui,
        catalog: &Catalog,
        commands: &CommandRegistry,
        pal: &Palette,
        ppp: f32,
        is_light: bool,
        strip_h: f32,
        flags: ToolbarContextFlags,
    ) -> (Option<&'static str>, Rect) {
        self.sync_tooltips(catalog, commands);
        let (atlas_id, cell_px) = ensure_toolbar_icon_atlas(
            ui.ctx(),
            &mut self.atlas,
            &mut self.atlas_key,
            ppp,
            pal,
            is_light,
        );
        self.atlas_cell_px = cell_px;

        let btn_side = (strip_h - 7.0).clamp(24.0, 26.0);
        let icon_side = (btn_side - 6.0).clamp(18.0, 20.0);
        let (btn_xs, sep_xs, total_w) = compute_strip_positions(btn_side);
        let eff_h = strip_h.max(btn_side + 2.0);
        let (strip_rect, resp) = ui.allocate_exact_size(Vec2::new(total_w, eff_h), Sense::click());
        let btn_top = snap_px(strip_rect.center().y - btn_side * 0.5, ppp);
        let center_y = strip_rect.center().y;
        let (disabled_mask, active_mask) = flags.disabled_and_active_masks();

        // Zero-cost AccessKit exposure: run before hit-testing so per-button `ui.interact`
        // nodes don't steal hover & pointer-down from `resp` on subsequent frames.
        let (a11y_clicked, a11y_hovered, a11y_pointer_down) =
            if ui.ctx().has_accesskit_node(resp.id) {
                self.expose_toolbar_accesskit(
                    ui,
                    resp.id,
                    strip_rect,
                    btn_top,
                    btn_side,
                    &btn_xs,
                    disabled_mask,
                )
            } else {
                (None, None, false)
            };

        // Hit-test pointer against the 27 button boxes only when hovered or pressed.
        let mut strip_hovered_idx: Option<usize> = None;
        let pointer_pos = resp.hover_pos().or_else(|| {
            resp.is_pointer_button_down_on()
                .then(|| resp.interact_pointer_pos())
                .flatten()
        });
        if let Some(pos) = pointer_pos {
            let local_x = pos.x - strip_rect.left();
            if local_x >= 0.0 && local_x <= total_w {
                let idx = btn_xs.partition_point(|&bx| bx + btn_side < local_x);
                if idx < TOOLBAR_ICON_COUNT
                    && local_x >= btn_xs[idx]
                    && local_x <= btn_xs[idx] + btn_side
                {
                    strip_hovered_idx = Some(idx);
                }
            }
        }
        let hovered_idx = a11y_hovered.or(strip_hovered_idx);
        let pointer_down = resp.is_pointer_button_down_on() || a11y_pointer_down;

        // Paint 6 subtle 1 px cluster dividers with 6 px horizontal margin.
        {
            let p = ui.painter();
            let sep_col = rgba(pal.border);
            let sep_y0 = btn_top + 4.0;
            let sep_y1 = btn_top + btn_side - 4.0;
            for sx in sep_xs {
                let x = snap_px(strip_rect.left() + sx, ppp);
                p.rect_filled(
                    Rect::from_min_max(Pos2::new(x, sep_y0), Pos2::new(x + 1.0, sep_y1)),
                    0.0,
                    sep_col,
                );
            }
        }

        let need_dynamic = hovered_idx.is_some() || self.any_spring_active || pointer_down;
        if need_dynamic {
            self.anim_mesh.clear();
            self.anim_mesh.texture_id = atlas_id;
            let mut still_springing = false;
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let disabled_a = (SPRING_DISABLED_OPACITY * 255.0).round() as u8;
            let disabled_tint = Color32::from_rgba_unmultiplied(255, 255, 255, disabled_a);
            let p = ui.painter();
            for (i, &bx) in btn_xs.iter().enumerate() {
                let hit_rect = Rect::from_min_size(
                    Pos2::new(strip_rect.left() + bx, btn_top),
                    Vec2::splat(btn_side),
                );
                let enabled = (disabled_mask & (1 << i)) == 0;
                let active = (active_mask & (1 << i)) != 0;
                let is_hov = hovered_idx == Some(i);
                let is_press = is_hov && pointer_down;
                let sv = step_spring_button(
                    ui,
                    resp.id.with(("tb_spring", i)),
                    enabled,
                    is_hov,
                    is_press,
                );
                self.hover_t[i] = sv.hover_t;
                if sv.animating || (sv.scale - 1.0).abs() > 1e-4 {
                    still_springing = true;
                }
                paint_spring_pill(p, hit_rect, 5.0, pal, sv.hover_t, active, enabled);
                let draw_rect = spring_icon_rect(hit_rect, Vec2::splat(icon_side), sv);
                let tint = if enabled {
                    Color32::WHITE
                } else {
                    disabled_tint
                };
                self.anim_mesh.add_rect_with_uv(
                    draw_rect,
                    slot_uv_inset(
                        TOOLBAR_BUTTONS[i].icon as usize,
                        TOOLBAR_ICON_COUNT,
                        cell_px,
                    ),
                    tint,
                );
            }
            p.add(Shape::Mesh(Arc::new(self.anim_mesh.clone())));
            self.any_spring_active = still_springing;
        } else {
            // Steady idle path: active pills + single cached Arc<Mesh> draw call (0 heap allocs).
            if active_mask != 0 {
                let p = ui.painter();
                for (i, &bx) in btn_xs.iter().enumerate() {
                    if (active_mask & (1 << i)) != 0 {
                        let hit_rect = Rect::from_min_size(
                            Pos2::new(strip_rect.left() + bx, btn_top),
                            Vec2::splat(btn_side),
                        );
                        paint_spring_pill(
                            p,
                            hit_rect,
                            5.0,
                            pal,
                            0.0,
                            true,
                            (disabled_mask & (1 << i)) == 0,
                        );
                    }
                }
            }
            self.rebuild_mesh_if_needed(
                strip_rect,
                center_y,
                btn_side,
                icon_side,
                ppp,
                atlas_id,
                &btn_xs,
                disabled_mask,
            );
            if let Some(ref mesh) = self.mesh {
                ui.painter().add(Shape::Mesh(Arc::clone(mesh)));
            }
        }

        let mut clicked = if resp.clicked() {
            hovered_idx
                .or_else(|| {
                    let pos = resp.interact_pointer_pos()?;
                    let local_x = pos.x - strip_rect.left();
                    let idx = btn_xs.partition_point(|&bx| bx + btn_side < local_x);
                    (idx < TOOLBAR_ICON_COUNT
                        && local_x >= btn_xs[idx]
                        && local_x <= btn_xs[idx] + btn_side)
                        .then_some(idx)
                })
                .filter(|&idx| (disabled_mask & (1 << idx)) == 0)
                .map(|idx| TOOLBAR_BUTTONS[idx].cmd_id)
        } else {
            None
        };
        if let Some(cmd) = a11y_clicked {
            clicked = Some(cmd);
        }
        if a11y_hovered.is_none()
            && let Some(idx) = hovered_idx
        {
            let _ = resp.on_hover_text(self.tooltip(idx));
        }
        (clicked, strip_rect)
    }
}

fn ensure_toolbar_icon_atlas(
    ctx: &egui::Context,
    atlas_tex: &mut Option<egui::TextureHandle>,
    atlas_key: &mut Option<(usize, bool, [u32; 9])>,
    ppp: f32,
    pal: &Palette,
    is_light: bool,
) -> (TextureId, usize) {
    let (inner_px, cell_px) = toolbar_atlas_dims_for_ppp(ppp);
    let key = (
        cell_px,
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
        return (tex.id(), cell_px);
    }

    let img = build_toolbar_icon_atlas(inner_px, pal);
    if let Some(ref mut tex) = *atlas_tex {
        tex.set(img, egui::TextureOptions::LINEAR);
        *atlas_key = Some(key);
        (tex.id(), cell_px)
    } else {
        let tex = ctx.load_texture("hlouis_toolbar_icons", img, egui::TextureOptions::LINEAR);
        let id = tex.id();
        *atlas_tex = Some(tex);
        *atlas_key = Some(key);
        (id, cell_px)
    }
}

pub(crate) fn build_toolbar_icon_atlas(inner_px: usize, pal: &Palette) -> egui::ColorImage {
    let mut atlas = IconAtlasBuilder::new_padded(TOOLBAR_ICON_COUNT, inner_px, TOOLBAR_ICON_PAD_PX);
    let c = IconColors::from_palette(pal);

    for def in TOOLBAR_BUTTONS {
        let mut s = atlas.slot(def.icon as usize);
        match def.icon {
            ToolbarIcon::NewSubtitles => draw_menu_icon(&mut s, MenuIcon::NewSubtitles, pal),
            ToolbarIcon::OpenSubtitles => draw_menu_icon(&mut s, MenuIcon::OpenSubtitles, pal),
            ToolbarIcon::SaveSubtitles => draw_menu_icon(&mut s, MenuIcon::SaveSubtitles, pal),
            ToolbarIcon::JumpStart => draw_menu_icon(&mut s, MenuIcon::JumpToStart, pal),
            ToolbarIcon::JumpEnd => draw_menu_icon(&mut s, MenuIcon::JumpToEnd, pal),
            ToolbarIcon::DetachVideo => draw_menu_icon(&mut s, MenuIcon::DetachVideo, pal),
            ToolbarIcon::SaveScreenshot => {
                // Multi-color Cyber-HUD frame + subtitle bar + camera shutter lens
                s.fill_rect(1.8, 3.0, 14.2, 13.0, 1.2, c.cyber_fill);
                s.stroke_rect(1.8, 3.0, 14.2, 13.0, 1.2, 1.15, c.fg);
                s.fill_circle(8.0, 7.3, 2.3, c.cyber);
                s.fill_circle(8.0, 7.3, 0.9, c.warn);
                s.fill_rect(3.8, 10.6, 12.2, 12.1, 0.5, c.emerald);
                s.fill_circle(12.2, 4.9, 1.0, c.warn);
            }
            ToolbarIcon::SaveRawFrame => {
                // Multi-color Cyber-HUD raw video frame (empty center viewfinder, no subtitle bar)
                s.fill_rect(1.8, 3.0, 14.2, 13.0, 1.2, c.panel_fill);
                s.stroke_rect(1.8, 3.0, 14.2, 13.0, 1.2, 1.15, c.blue);
                s.stroke_circle(8.0, 8.0, 2.7, 1.2, c.fg);
                s.fill_circle(8.0, 8.0, 1.1, c.warn);
                s.fill_circle(12.2, 4.9, 1.0, c.err);
            }
            ToolbarIcon::Undo => draw_menu_icon(&mut s, MenuIcon::Undo, pal),
            ToolbarIcon::Redo => draw_menu_icon(&mut s, MenuIcon::Redo, pal),
            ToolbarIcon::FindReplace => draw_menu_icon(&mut s, MenuIcon::FindReplace, pal),
            ToolbarIcon::StylesManager => draw_menu_icon(&mut s, MenuIcon::StylesManager, pal),
            ToolbarIcon::Properties => draw_menu_icon(&mut s, MenuIcon::Properties, pal),
            ToolbarIcon::Attachments => draw_menu_icon(&mut s, MenuIcon::Attachments, pal),
            ToolbarIcon::FontsCollector => draw_menu_icon(&mut s, MenuIcon::FontsCollector, pal),
            ToolbarIcon::SelectLines => draw_menu_icon(&mut s, MenuIcon::SelectLines, pal),
            ToolbarIcon::SpellChecker => draw_menu_icon(&mut s, MenuIcon::SpellCheck, pal),
            ToolbarIcon::ShiftTimes => draw_menu_icon(&mut s, MenuIcon::ShiftTimes, pal),
            ToolbarIcon::TimingPostProcessor => {
                draw_menu_icon(&mut s, MenuIcon::TimingPostProcessor, pal);
            }
            ToolbarIcon::KanjiTimer => draw_menu_icon(&mut s, MenuIcon::KanjiTimer, pal),
            ToolbarIcon::TranslationAssistant => {
                draw_menu_icon(&mut s, MenuIcon::TranslationAssistant, pal);
            }
            ToolbarIcon::StylingAssistant => {
                draw_menu_icon(&mut s, MenuIcon::StylingAssistant, pal);
            }
            ToolbarIcon::ResampleResolution => {
                draw_menu_icon(&mut s, MenuIcon::ResampleResolution, pal);
            }
            ToolbarIcon::AutomationManager => {
                draw_menu_icon(&mut s, MenuIcon::AutomationManager, pal);
            }
            ToolbarIcon::SignMotionTracker => draw_menu_icon(&mut s, MenuIcon::MotionTracker, pal),
            ToolbarIcon::KaraokeTemplates => {
                draw_menu_icon(&mut s, MenuIcon::KaraokeTemplater, pal);
            }
            ToolbarIcon::Preferences => draw_menu_icon(&mut s, MenuIcon::Preferences, pal),
        }
    }

    atlas.into_color_image()
}
