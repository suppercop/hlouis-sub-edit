//! Cached 27-icon multi-color Cyber-HUD main toolbar atlas (7 clusters, 6 dividers),
//! `LINEAR` UV-inset rendering, iOS spring physics, and dynamic hotkey tooltips (`0` steady-frame
//! heap allocations and `0` idle repaints).

use commands::CommandRegistry;
use egui::{Color32, Mesh, Pos2, Rect, Role, Sense, Shape, TextureId, Ui, Vec2, WidgetInfo};
use i18n_catalog::{Catalog, Locale};
use std::sync::Arc;
use theme::Palette;
use ui_theme::icon_atlas::{IconAtlasBuilder, slot_uv_inset};
use ui_theme::{
    MenuIcon, SPRING_DISABLED_OPACITY, draw_menu_icon, paint_spring_pill, rgba, snap_px,
    spring_icon_rect, step_spring_button,
};

/// Exact number of main toolbar buttons (7 clusters, 6 vertical dividers).
pub(crate) const TOOLBAR_ICON_COUNT: usize = 27;
/// Total icon slots in the toolbar texture atlas (`27` base buttons + `2` extra state variants
/// for `CycleTags`: `TagsShow` in slot 25, `TagsSimplify` in slot 27, `TagsHide` in slot 28).
pub(crate) const TOOLBAR_ATLAS_SLOTS: usize = TOOLBAR_ICON_COUNT + 2;
const TOOLBAR_TAG_SIMPLIFY_SLOT: usize = TOOLBAR_ICON_COUNT;
const TOOLBAR_TAG_HIDE_SLOT: usize = TOOLBAR_ICON_COUNT + 1;
const CLUSTER_DIVIDER_COUNT: usize = 6;
const TOOLBAR_ICON_PAD_PX: usize = 2;
const BTN_GAP: f32 = 2.0;
/// `6 px` horizontal margin left + `1 px` rule + `6 px` horizontal margin right.
const DIVIDER_SLOT_W: f32 = 13.0;

#[inline]
pub(crate) const fn toolbar_atlas_slot(icon: ToolbarIcon, hide_overrides_mode: u8) -> usize {
    match icon {
        ToolbarIcon::CycleTags => match hide_overrides_mode {
            0 => ToolbarIcon::CycleTags as usize,
            2 => TOOLBAR_TAG_HIDE_SLOT,
            _ => TOOLBAR_TAG_SIMPLIFY_SLOT,
        },
        _ => icon as usize,
    }
}

/// Live contextual enabled & toggle flags for main toolbar buttons.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct ToolbarContextFlags {
    pub(crate) can_save: bool,
    pub(crate) can_undo: bool,
    pub(crate) can_redo: bool,
    pub(crate) has_video: bool,
    pub(crate) has_keyframes: bool,
    pub(crate) has_active_line: bool,
    pub(crate) spellcheck_enabled: bool,
    pub(crate) hide_overrides_mode: u8,
    pub(crate) target_second: bool,
}

impl ToolbarContextFlags {
    #[inline]
    pub(crate) const fn disabled_and_active_masks(self) -> (u32, u32) {
        let mut disabled = 0u32;
        if !self.can_save {
            disabled |= 1 << ToolbarIcon::SaveSubtitles as u32;
        }
        if !self.has_video {
            disabled |= (1 << ToolbarIcon::JumpTo as u32)
                | (1 << ToolbarIcon::SaveSnapshot as u32)
                | (1 << ToolbarIcon::SaveRawFrame as u32);
        }
        if !self.has_video || !self.has_active_line {
            disabled |= (1 << ToolbarIcon::JumpStart as u32)
                | (1 << ToolbarIcon::JumpEnd as u32)
                | (1 << ToolbarIcon::SnapStart as u32)
                | (1 << ToolbarIcon::SnapEnd as u32)
                | (1 << ToolbarIcon::ShiftToFrame as u32);
        }
        if !self.has_active_line || (!self.has_video && !self.has_keyframes) {
            disabled |= 1 << ToolbarIcon::SnapScene as u32;
        }
        if !self.can_undo {
            disabled |= 1 << ToolbarIcon::Undo as u32;
        }
        if !self.can_redo {
            disabled |= 1 << ToolbarIcon::Redo as u32;
        }

        let mut active = 0u32;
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
    // Cluster 2 — Video Jump & Timing Snap (7)
    JumpTo = 3,
    JumpStart = 4,
    JumpEnd = 5,
    SnapStart = 6,
    SnapEnd = 7,
    SnapScene = 8,
    ShiftToFrame = 9,
    // Cluster 3 — Time Adjust, Undo / Redo & Find (5)
    ShiftTimes = 10,
    TimingPostProcessor = 11,
    Undo = 12,
    Redo = 13,
    FindReplace = 14,
    // Cluster 4 — Video Frame Snapshots (2, `W18-UI-12`)
    SaveSnapshot = 15,
    SaveRawFrame = 16,
    // Cluster 5 — Styles, Properties, Fonts, Spell & Resample (5)
    StylesManager = 17,
    Properties = 18,
    FontsCollector = 19,
    SpellChecker = 20,
    ResampleResolution = 21,
    // Cluster 6 — Automation & Karaoke Templater (2)
    AutomationManager = 22,
    KaraokeTemplates = 23,
    // Cluster 7 — Sign Tracker, Tag Hiding Cycle & Preferences (3)
    SignMotionTracker = 24,
    CycleTags = 25,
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
    // Cluster 1 — Subtitle File (3)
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
    // Cluster 2 — Video Jump & Timing Snap (7)
    ToolbarButtonDef {
        icon: ToolbarIcon::JumpTo,
        cmd_id: "video/jump",
        ftl_key: "tb-main-jump-to",
        fallback_en: "Jump to...",
        sep_before: true,
    },
    ToolbarButtonDef {
        icon: ToolbarIcon::JumpStart,
        cmd_id: "video/jump/start",
        ftl_key: "tb-main-jump-start",
        fallback_en: "Jump Video to Start",
        sep_before: false,
    },
    ToolbarButtonDef {
        icon: ToolbarIcon::JumpEnd,
        cmd_id: "video/jump/end",
        ftl_key: "tb-main-jump-end",
        fallback_en: "Jump Video to End",
        sep_before: false,
    },
    ToolbarButtonDef {
        icon: ToolbarIcon::SnapStart,
        cmd_id: "time/snap/start_video",
        ftl_key: "tb-main-snap-start",
        fallback_en: "Snap Start to Video",
        sep_before: false,
    },
    ToolbarButtonDef {
        icon: ToolbarIcon::SnapEnd,
        cmd_id: "time/snap/end_video",
        ftl_key: "tb-main-snap-end",
        fallback_en: "Snap End to Video",
        sep_before: false,
    },
    ToolbarButtonDef {
        icon: ToolbarIcon::SnapScene,
        cmd_id: "time/snap/scene",
        ftl_key: "tb-main-snap-scene",
        fallback_en: "Snap to Scene",
        sep_before: false,
    },
    ToolbarButtonDef {
        icon: ToolbarIcon::ShiftToFrame,
        cmd_id: "time/frame/current",
        ftl_key: "tb-main-shift-to-frame",
        fallback_en: "Shift to Current Frame",
        sep_before: false,
    },
    // Cluster 3 — Time Adjust, Undo / Redo & Find (5)
    ToolbarButtonDef {
        icon: ToolbarIcon::ShiftTimes,
        cmd_id: "time/shift",
        ftl_key: "tb-main-shift-times",
        fallback_en: "Shift Times",
        sep_before: true,
    },
    ToolbarButtonDef {
        icon: ToolbarIcon::TimingPostProcessor,
        cmd_id: "tool/timing_processor",
        ftl_key: "tb-main-postprocess",
        fallback_en: "Timing Post-Processor",
        sep_before: false,
    },
    ToolbarButtonDef {
        icon: ToolbarIcon::Undo,
        cmd_id: "edit/undo",
        ftl_key: "tb-main-undo",
        fallback_en: "Undo",
        sep_before: false,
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
    // Cluster 4 — Video Frame Snapshots (2, `W18-UI-12`)
    ToolbarButtonDef {
        icon: ToolbarIcon::SaveSnapshot,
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
    // Cluster 5 — Styles, Properties, Fonts, Spell & Resample (5)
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
        fallback_en: "Script Properties",
        sep_before: false,
    },
    ToolbarButtonDef {
        icon: ToolbarIcon::FontsCollector,
        cmd_id: "tool/fonts_collector",
        ftl_key: "tb-main-fonts",
        fallback_en: "Fonts Collector",
        sep_before: false,
    },
    ToolbarButtonDef {
        icon: ToolbarIcon::SpellChecker,
        cmd_id: "subtitle/spellcheck",
        ftl_key: "tb-main-spellcheck",
        fallback_en: "Spell Checker",
        sep_before: false,
    },
    ToolbarButtonDef {
        icon: ToolbarIcon::ResampleResolution,
        cmd_id: "tool/resample",
        ftl_key: "tb-main-resample",
        fallback_en: "Resample Resolution",
        sep_before: false,
    },
    // Cluster 5 — Automation & Karaoke Templater (2)
    ToolbarButtonDef {
        icon: ToolbarIcon::AutomationManager,
        cmd_id: "automation/manager",
        ftl_key: "tb-main-automation",
        fallback_en: "Automation Manager",
        sep_before: true,
    },
    ToolbarButtonDef {
        icon: ToolbarIcon::KaraokeTemplates,
        cmd_id: "automation/kara_templater",
        ftl_key: "tb-main-karaoke-templater",
        fallback_en: "Apply Karaoke Template",
        sep_before: false,
    },
    // Cluster 6 — Sign Tracker, Tag Hiding Cycle & Preferences (3)
    ToolbarButtonDef {
        icon: ToolbarIcon::SignMotionTracker,
        cmd_id: "automation/motion_tracker",
        ftl_key: "tb-main-tracker",
        fallback_en: "Sign & Motion Tracker",
        sep_before: true,
    },
    ToolbarButtonDef {
        icon: ToolbarIcon::CycleTags,
        cmd_id: "grid/tag_cycle_hiding",
        ftl_key: "tb-main-cycle-tags",
        fallback_en: "Cycle Tag Hiding Mode",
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

struct StripLayout {
    buttons: [f32; TOOLBAR_ICON_COUNT],
    dividers: [f32; CLUSTER_DIVIDER_COUNT],
    visible: usize,
    divider_count: usize,
    side: f32,
    width: f32,
    overflow_w: f32,
}

fn compute_strip_positions(preferred: f32, available: f32) -> StripLayout {
    const BUTTONS: f32 = TOOLBAR_ICON_COUNT as f32;
    const DIVIDERS: f32 = CLUSTER_DIVIDER_COUNT as f32;
    const GAPS: f32 = BUTTONS - DIVIDERS - 1.0;
    const FULL_SPACE: f32 = GAPS * BTN_GAP + DIVIDERS * DIVIDER_SLOT_W;
    const MIN_SPACE: f32 = GAPS + DIVIDERS * 5.0;
    const MIN_SIDE: f32 = 20.0;

    // Reduce spacers first, then the buttons, never the click targets below 20 dp.
    let (side, gap, divider) = if available >= BUTTONS * preferred + FULL_SPACE {
        (preferred, BTN_GAP, DIVIDER_SLOT_W)
    } else {
        let spare = (available - BUTTONS * preferred - MIN_SPACE).max(0.0);
        let fraction = spare / (FULL_SPACE - MIN_SPACE);
        let side = ((available - MIN_SPACE) / BUTTONS).clamp(MIN_SIDE, preferred);
        (
            side,
            1.0 + fraction * (BTN_GAP - 1.0),
            5.0 + fraction * (DIVIDER_SLOT_W - 5.0),
        )
    };
    let overflow_w = if available < BUTTONS * MIN_SIDE + MIN_SPACE {
        MIN_SIDE.min(available)
    } else {
        0.0
    };
    let mut layout = StripLayout {
        buttons: [0.0; TOOLBAR_ICON_COUNT],
        dividers: [0.0; CLUSTER_DIVIDER_COUNT],
        visible: 0,
        divider_count: 0,
        side,
        width: 0.0,
        overflow_w,
    };
    let mut x = 0.0;
    for (i, def) in TOOLBAR_BUTTONS.iter().enumerate() {
        if i != 0 {
            x += if def.sep_before { divider } else { gap };
        }
        if overflow_w > 0.0 && x + side + gap > available - overflow_w {
            break;
        }
        if def.sep_before {
            layout.dividers[layout.divider_count] = x - divider * 0.5 - 0.5;
            layout.divider_count += 1;
        }
        // Repeated float additions at fractional DPI can overshoot the last edge by an ulp.
        layout.buttons[i] = x.min(available - side);
        layout.visible += 1;
        x += side;
    }
    layout.width = if overflow_w > 0.0 {
        available - overflow_w
    } else {
        x.min(available)
    };
    layout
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

#[inline]
fn opt_str_sig(s: Option<&str>) -> u64 {
    let Some(s) = s else {
        return 0;
    };
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in s.as_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h ^ ((s.len() as u64).rotate_left(32)) | 1
}

type KeycapMeshKey = (u32, u32, u32, u32, u32, u32, u32, u32);

type IconMeshKey = (u32, u32, u32, u32, u32, u32, u8, TextureId);

pub(crate) struct ToolbarStripCache {
    tooltip_key: Option<(Locale, u64, u8, bool, u64, u64)>,
    tooltips: [String; TOOLBAR_ICON_COUNT],
    atlas: Option<egui::TextureHandle>,
    atlas_key: Option<(usize, bool, [u32; 9])>,
    atlas_cell_px: usize,
    mesh: Option<Arc<Mesh>>,
    mesh_key: Option<IconMeshKey>,
    pub(crate) light_keycap_mesh: Option<Arc<Mesh>>,
    light_keycap_key: Option<KeycapMeshKey>,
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
            light_keycap_mesh: None,
            light_keycap_key: None,
            anim_mesh: Mesh::default(),
            any_spring_active: false,
            hover_t: [0.0; TOOLBAR_ICON_COUNT],
        }
    }
}

impl ToolbarStripCache {
    pub(crate) fn sync_tooltips(
        &mut self,
        catalog: &Catalog,
        commands: &CommandRegistry,
        hide_overrides_mode: u8,
        target_second: bool,
        undo_desc: Option<&str>,
        redo_desc: Option<&str>,
    ) {
        let key = (
            catalog.locale(),
            commands.custom_bindings_hash(),
            hide_overrides_mode,
            target_second,
            opt_str_sig(undo_desc),
            opt_str_sig(redo_desc),
        );
        if self.tooltip_key == Some(key) {
            return;
        }
        let is_vi = catalog.locale() == Locale::Vi;
        for (i, def) in TOOLBAR_BUTTONS.iter().enumerate() {
            let slot = &mut self.tooltips[i];
            slot.clear();
            if def.icon == ToolbarIcon::CycleTags {
                let (state_key, state_fallback) = match hide_overrides_mode {
                    0 => (
                        "tb-main-cycle-tags-show",
                        "Cycle Tag Hiding Mode: Show Tags",
                    ),
                    2 => (
                        "tb-main-cycle-tags-hide",
                        "Cycle Tag Hiding Mode: Hide Tags",
                    ),
                    _ => (
                        "tb-main-cycle-tags-simplify",
                        "Cycle Tag Hiding Mode: Simplify Tags",
                    ),
                };
                slot.push_str(catalog.get(state_key).unwrap_or(state_fallback));
            } else if def.icon == ToolbarIcon::Undo && (target_second || undo_desc.is_some()) {
                if let Some(desc) = undo_desc {
                    let loc = crate::undo_i18n::localize_undo_description(desc, catalog);
                    if !catalog.format_into(
                        "menu-edit-undo-named",
                        &[("action", loc.as_ref())],
                        slot,
                    ) {
                        slot.push_str("Undo ");
                        slot.push_str(loc.as_ref());
                    }
                } else {
                    slot.push_str(catalog.get(def.ftl_key).unwrap_or(def.fallback_en));
                }
                if target_second {
                    let suffix = catalog
                        .get("tb-main-second-sub-suffix")
                        .unwrap_or("[Second Subtitles]")
                        .trim_start();
                    if !slot.is_empty() && !slot.ends_with(' ') {
                        slot.push(' ');
                    }
                    slot.push_str(suffix);
                }
            } else if def.icon == ToolbarIcon::Redo && (target_second || redo_desc.is_some()) {
                if let Some(desc) = redo_desc {
                    let loc = crate::undo_i18n::localize_undo_description(desc, catalog);
                    if !catalog.format_into(
                        "menu-edit-redo-named",
                        &[("action", loc.as_ref())],
                        slot,
                    ) {
                        slot.push_str("Redo ");
                        slot.push_str(loc.as_ref());
                    }
                } else {
                    slot.push_str(catalog.get(def.ftl_key).unwrap_or(def.fallback_en));
                }
                if target_second {
                    let suffix = catalog
                        .get("tb-main-second-sub-suffix")
                        .unwrap_or("[Second Subtitles]")
                        .trim_start();
                    if !slot.is_empty() && !slot.ends_with(' ') {
                        slot.push(' ');
                    }
                    slot.push_str(suffix);
                }
            } else {
                slot.push_str(catalog.get(def.ftl_key).unwrap_or(def.fallback_en));
            }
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
        btn_xs: &[f32],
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

    #[inline]
    fn push_light_keycap_quad(mesh: &mut Mesh, r: Rect, col: Color32) {
        let base = u32::try_from(mesh.vertices.len()).unwrap_or(u32::MAX);
        mesh.colored_vertex(Pos2::new(r.min.x, r.min.y), col);
        mesh.colored_vertex(Pos2::new(r.max.x, r.min.y), col);
        mesh.colored_vertex(Pos2::new(r.max.x, r.max.y), col);
        mesh.colored_vertex(Pos2::new(r.min.x, r.max.y), col);
        mesh.add_triangle(base, base + 1, base + 2);
        mesh.add_triangle(base, base + 2, base + 3);
    }

    #[allow(clippy::too_many_arguments)]
    fn push_light_keycap_btn(
        mesh: &mut Mesh,
        r: Rect,
        one_px: f32,
        safe_ppp: f32,
        fill_col: Color32,
        stroke_col: Color32,
        sheen_col: Color32,
    ) {
        let (x0, y0, x1, y1) = (r.min.x, r.min.y, r.max.x, r.max.y);
        // Subtle 1 px chamfered glass fill + 4 crisp 1 px border strips + 1 px top specular sheen.
        Self::push_light_keycap_quad(
            mesh,
            Rect::from_min_max(
                Pos2::new(x0 + one_px, y0 + one_px),
                Pos2::new(x1 - one_px, y1 - one_px),
            ),
            fill_col,
        );
        Self::push_light_keycap_quad(
            mesh,
            Rect::from_min_max(
                Pos2::new(x0 + one_px, y0),
                Pos2::new(x1 - one_px, y0 + one_px),
            ),
            stroke_col,
        );
        Self::push_light_keycap_quad(
            mesh,
            Rect::from_min_max(
                Pos2::new(x0 + one_px, y1 - one_px),
                Pos2::new(x1 - one_px, y1),
            ),
            stroke_col,
        );
        Self::push_light_keycap_quad(
            mesh,
            Rect::from_min_max(
                Pos2::new(x0, y0 + one_px),
                Pos2::new(x0 + one_px, y1 - one_px),
            ),
            stroke_col,
        );
        Self::push_light_keycap_quad(
            mesh,
            Rect::from_min_max(
                Pos2::new(x1 - one_px, y0 + one_px),
                Pos2::new(x1, y1 - one_px),
            ),
            stroke_col,
        );
        let sheen_y = snap_px(y0 + one_px, safe_ppp);
        if x1 - x0 > 8.0 {
            Self::push_light_keycap_quad(
                mesh,
                Rect::from_min_max(
                    Pos2::new(x0 + 4.0, sheen_y),
                    Pos2::new(x1 - 4.0, sheen_y + one_px),
                ),
                sheen_col,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn rebuild_light_keycap_mesh_if_needed(
        &mut self,
        strip_rect: Rect,
        btn_top: f32,
        btn_side: f32,
        ppp: f32,
        btn_xs: &[f32],
        disabled_mask: u32,
        pal: &Palette,
    ) {
        let safe_ppp = if ppp.is_finite() && ppp > 0.0 {
            ppp.clamp(1.0, 4.0)
        } else {
            1.0
        };
        let border_c = pal.border;
        let hi_c = pal.elevated_top_highlight;
        let key: KeycapMeshKey = (
            strip_rect.left().to_bits(),
            strip_rect.width().to_bits(),
            btn_top.to_bits(),
            btn_side.to_bits(),
            safe_ppp.to_bits(),
            disabled_mask,
            pack_rgba(border_c),
            pack_rgba(hi_c),
        );
        if self.light_keycap_key == Some(key) && self.light_keycap_mesh.is_some() {
            return;
        }
        let fill_col = Color32::from_rgba_unmultiplied(
            hi_c.r.saturating_sub(1),
            hi_c.g.saturating_sub(1),
            hi_c.b,
            175,
        );
        let stroke_col = Color32::from_rgba_unmultiplied(border_c.r, border_c.g, border_c.b, 115);
        let sheen_col = Color32::from_rgba_unmultiplied(hi_c.r, hi_c.g, hi_c.b, hi_c.a);
        let one_px = 1.0 / safe_ppp;
        let visible_mask = (1_u32 << btn_xs.len()) - 1;
        let enabled_count = btn_xs.len() - (disabled_mask & visible_mask).count_ones() as usize;
        let mut mesh = Mesh::default();
        mesh.vertices.reserve(enabled_count * 24);
        mesh.indices.reserve(enabled_count * 36);
        for (i, &bx) in btn_xs.iter().enumerate() {
            if (disabled_mask & (1 << i)) != 0 {
                continue;
            }
            let r = Rect::from_min_size(
                Pos2::new(strip_rect.left() + bx, btn_top),
                Vec2::splat(btn_side),
            );
            Self::push_light_keycap_btn(
                &mut mesh, r, one_px, safe_ppp, fill_col, stroke_col, sheen_col,
            );
        }
        self.light_keycap_mesh = Some(Arc::new(mesh));
        self.light_keycap_key = Some(key);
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
        btn_xs: &[f32],
        disabled_mask: u32,
        hide_overrides_mode: u8,
    ) {
        let mesh_key = (
            strip_rect.left().to_bits(),
            strip_rect.width().to_bits(),
            center_y.to_bits(),
            btn_side.to_bits(),
            ppp.to_bits(),
            disabled_mask,
            hide_overrides_mode,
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
                    toolbar_atlas_slot(TOOLBAR_BUTTONS[i].icon, hide_overrides_mode),
                    TOOLBAR_ATLAS_SLOTS,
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
        paint_light_keycaps: bool,
        strip_h: f32,
        flags: ToolbarContextFlags,
        undo_desc: Option<&str>,
        redo_desc: Option<&str>,
    ) -> (Option<&'static str>, Rect) {
        self.sync_tooltips(
            catalog,
            commands,
            flags.hide_overrides_mode,
            flags.target_second,
            undo_desc,
            redo_desc,
        );
        let (atlas_id, cell_px) = ensure_toolbar_icon_atlas(
            ui.ctx(),
            &mut self.atlas,
            &mut self.atlas_key,
            ppp,
            pal,
            is_light,
        );
        self.atlas_cell_px = cell_px;

        let available = ui
            .available_rect_before_wrap()
            .intersect(ui.clip_rect())
            .width()
            .max(0.0);
        let layout = compute_strip_positions((strip_h - 7.0).clamp(22.0, 26.0), available);
        let btn_xs = &layout.buttons[..layout.visible];
        let total_w = layout.width;
        let btn_side = layout.side;
        let icon_side = (btn_side - 6.0).clamp(16.5, 20.0);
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
                    btn_xs,
                    disabled_mask,
                )
            } else {
                (None, None, false)
            };

        // Keep hit testing, accessibility and both mesh paths on the same visible prefix.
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
                if idx < btn_xs.len() && local_x >= btn_xs[idx] && local_x <= btn_xs[idx] + btn_side
                {
                    strip_hovered_idx = Some(idx);
                }
            }
        }
        let hovered_idx = a11y_hovered.or(strip_hovered_idx);
        let pointer_down = resp.is_pointer_button_down_on() || a11y_pointer_down;

        // Draw a divider only if its following button is visible.
        {
            let p = ui.painter();
            let sep_col = rgba(pal.border);
            let sep_y0 = btn_top + 4.0;
            let sep_y1 = btn_top + btn_side - 4.0;
            for &sx in &layout.dividers[..layout.divider_count] {
                let x = snap_px(strip_rect.left() + sx, ppp);
                p.rect_filled(
                    Rect::from_min_max(Pos2::new(x, sep_y0), Pos2::new(x + 1.0, sep_y1)),
                    0.0,
                    sep_col,
                );
            }
        }

        if paint_light_keycaps {
            self.rebuild_light_keycap_mesh_if_needed(
                strip_rect,
                btn_top,
                btn_side,
                ppp,
                btn_xs,
                disabled_mask,
                pal,
            );
            if let Some(ref km) = self.light_keycap_mesh {
                ui.painter().add(Shape::Mesh(Arc::clone(km)));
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
                        toolbar_atlas_slot(TOOLBAR_BUTTONS[i].icon, flags.hide_overrides_mode),
                        TOOLBAR_ATLAS_SLOTS,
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
                btn_xs,
                disabled_mask,
                flags.hide_overrides_mode,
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
                    (idx < btn_xs.len()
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
        if layout.overflow_w > 0.0 {
            let (more_clicked, rect) = self.show_overflow(
                ui,
                catalog,
                Vec2::new(layout.overflow_w, btn_side),
                layout.visible,
                disabled_mask,
                active_mask,
            );
            clicked = more_clicked.or(clicked);
            (clicked, strip_rect.union(rect))
        } else {
            (clicked, strip_rect)
        }
    }

    fn show_overflow(
        &self,
        ui: &mut Ui,
        catalog: &Catalog,
        size: Vec2,
        first: usize,
        disabled_mask: u32,
        active_mask: u32,
    ) -> (Option<&'static str>, Rect) {
        let (rect, more) = ui.allocate_exact_size(size, Sense::click());
        let label = catalog.get("tb-main-more").unwrap_or("More tools");
        more.widget_info(|| WidgetInfo::labeled(Role::Button, true, label));
        let visuals = ui.style().interact(&more);
        if more.hovered() || more.has_focus() {
            ui.painter().rect_filled(rect, 4.0, visuals.bg_fill);
        }
        for offset in [-4.0, 1.0] {
            let start = rect.center() + Vec2::new(offset, 0.0);
            let tip = start + Vec2::new(3.0, 0.0);
            for dy in [-3.5, 3.5] {
                ui.painter()
                    .line_segment([start + Vec2::new(0.0, dy), tip], visuals.fg_stroke);
            }
        }
        let more = if more.hovered() {
            more.on_hover_text(label)
        } else {
            more
        };
        let mut clicked = None;
        if more.clicked()
            || egui::Popup::is_id_open(ui.ctx(), egui::Popup::default_response_id(&more))
        {
            egui::Popup::menu(&more)
                .align(egui::RectAlign::BOTTOM_END)
                .show(|ui| {
                    egui::ScrollArea::vertical()
                        .max_height(ui_theme::modal::client_rect(ui.ctx()).height() * 0.75)
                        .show(ui, |ui| {
                            for (i, def) in TOOLBAR_BUTTONS.iter().enumerate().skip(first) {
                                if i > first && def.sep_before {
                                    ui.separator();
                                }
                                let button = egui::Button::new(self.tooltip(i))
                                    .selected(active_mask & (1 << i) != 0);
                                if ui
                                    .add_enabled(disabled_mask & (1 << i) == 0, button)
                                    .clicked()
                                {
                                    clicked = Some(def.cmd_id);
                                    ui.close();
                                }
                            }
                        });
                });
        }
        (clicked, rect)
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
    let mut atlas =
        IconAtlasBuilder::new_padded(TOOLBAR_ATLAS_SLOTS, inner_px, TOOLBAR_ICON_PAD_PX);

    for def in TOOLBAR_BUTTONS {
        let mut s = atlas.slot(def.icon as usize);
        match def.icon {
            ToolbarIcon::NewSubtitles => draw_menu_icon(&mut s, MenuIcon::NewSubtitles, pal),
            ToolbarIcon::OpenSubtitles => draw_menu_icon(&mut s, MenuIcon::OpenSubtitles, pal),
            ToolbarIcon::SaveSubtitles => draw_menu_icon(&mut s, MenuIcon::SaveSubtitles, pal),
            ToolbarIcon::JumpTo => draw_menu_icon(&mut s, MenuIcon::JumpTo, pal),
            ToolbarIcon::JumpStart => draw_menu_icon(&mut s, MenuIcon::JumpToStart, pal),
            ToolbarIcon::JumpEnd => draw_menu_icon(&mut s, MenuIcon::JumpToEnd, pal),
            ToolbarIcon::SnapStart => draw_menu_icon(&mut s, MenuIcon::SnapStartToVideo, pal),
            ToolbarIcon::SnapEnd => draw_menu_icon(&mut s, MenuIcon::SnapEndToVideo, pal),
            ToolbarIcon::SnapScene => draw_menu_icon(&mut s, MenuIcon::SnapToScene, pal),
            ToolbarIcon::ShiftToFrame => {
                draw_menu_icon(&mut s, MenuIcon::ShiftToCurrentFrame, pal);
            }
            ToolbarIcon::ShiftTimes => draw_menu_icon(&mut s, MenuIcon::ShiftTimes, pal),
            ToolbarIcon::TimingPostProcessor => {
                draw_menu_icon(&mut s, MenuIcon::TimingPostProcessor, pal);
            }
            ToolbarIcon::Undo => draw_menu_icon(&mut s, MenuIcon::Undo, pal),
            ToolbarIcon::Redo => draw_menu_icon(&mut s, MenuIcon::Redo, pal),
            ToolbarIcon::FindReplace => draw_menu_icon(&mut s, MenuIcon::FindReplace, pal),
            ToolbarIcon::SaveSnapshot => draw_menu_icon(&mut s, MenuIcon::SaveSnapshot, pal),
            ToolbarIcon::SaveRawFrame => draw_menu_icon(&mut s, MenuIcon::SaveRawFrame, pal),
            ToolbarIcon::StylesManager => draw_menu_icon(&mut s, MenuIcon::StylesManager, pal),
            ToolbarIcon::Properties => draw_menu_icon(&mut s, MenuIcon::Properties, pal),
            ToolbarIcon::FontsCollector => draw_menu_icon(&mut s, MenuIcon::FontsCollector, pal),
            ToolbarIcon::SpellChecker => draw_menu_icon(&mut s, MenuIcon::SpellCheck, pal),
            ToolbarIcon::ResampleResolution => {
                draw_menu_icon(&mut s, MenuIcon::ResampleResolution, pal);
            }
            ToolbarIcon::AutomationManager => {
                draw_menu_icon(&mut s, MenuIcon::AutomationManager, pal);
            }
            ToolbarIcon::KaraokeTemplates => {
                draw_menu_icon(&mut s, MenuIcon::KaraokeTemplater, pal);
            }
            ToolbarIcon::SignMotionTracker => draw_menu_icon(&mut s, MenuIcon::MotionTracker, pal),
            ToolbarIcon::CycleTags => draw_menu_icon(&mut s, MenuIcon::TagsShow, pal),
            ToolbarIcon::Preferences => draw_menu_icon(&mut s, MenuIcon::Preferences, pal),
        }
    }
    {
        let mut s = atlas.slot(TOOLBAR_TAG_SIMPLIFY_SLOT);
        draw_menu_icon(&mut s, MenuIcon::TagsSimplify, pal);
    }
    {
        let mut s = atlas.slot(TOOLBAR_TAG_HIDE_SLOT);
        draw_menu_icon(&mut s, MenuIcon::TagsHide, pal);
    }

    atlas.into_color_image()
}
