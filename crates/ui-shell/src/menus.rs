//! Top-level menu bar with uniform airy Aegisub-style row spacing across all 9 menus,
//! Cyber-HUD vector icons on File / Edit / Subtitle, cached locale titles, and zero per-frame
//! allocations when dropdowns are closed.

use crate::AppShell;
use crate::file_menu_state::FileMenuState;
use egui::containers::menu::{MenuConfig, MenuState, SubMenu, SubMenuButton};
use egui::{
    Align, Color32, CornerRadius, FocusDirection, Frame, Galley, Layout, PointerButton, Popup,
    PopupCloseBehavior, PopupKind, Pos2, Rect, RectAlign, Response, Role, Sense, Stroke, TextStyle,
    TextureId, Ui, UiKind, UiStackInfo, Vec2, WidgetInfo, WidgetText,
};
use i18n_catalog::{Catalog, Locale};
use second_sub::{EditTarget, SecondSubController, SecondSubMode};
use settings::{DeinterlaceMode, HdrDisplayMode, ThemeMode};
use std::borrow::Cow;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use syntax_highlight::TagDisplayMode;
use theme::{BaseTheme, ThemeSpec};
use ui_dialogs::{ActiveDialog, HelpTopic};
use ui_theme::MenuIcon;
use ui_video::AspectRatioMode;

#[inline]
pub(crate) fn menu_contrast_ratio(fg: Color32, bg: Color32) -> f64 {
    #[inline]
    fn channel(v: u8) -> f64 {
        let s = f64::from(v) / 255.0;
        if s <= 0.04045 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    }
    let l1 = 0.2126 * channel(fg.r()) + 0.7152 * channel(fg.g()) + 0.0722 * channel(fg.b());
    let l2 = 0.2126 * channel(bg.r()) + 0.7152 * channel(bg.g()) + 0.0722 * channel(bg.b());
    let (hi, lo) = if l1 >= l2 { (l1, l2) } else { (l2, l1) };
    (hi + 0.05) / (lo + 0.05)
}

#[inline]
fn mix_c32(a: Color32, b: Color32, num: u16, den: u16) -> Color32 {
    let inv = den - num;
    Color32::from_rgb(
        ((u16::from(a.r()) * inv + u16::from(b.r()) * num) / den) as u8,
        ((u16::from(a.g()) * inv + u16::from(b.g()) * num) / den) as u8,
        ((u16::from(a.b()) * inv + u16::from(b.b()) * num) / den) as u8,
    )
}

#[inline]
pub(crate) fn checked_checkbox_tick_color(fill: Color32, visuals: &egui::Visuals) -> Color32 {
    let pref = visuals.selection.stroke.color;
    if menu_contrast_ratio(pref, fill) >= 4.5 {
        return pref;
    }
    let primary = visuals.text_color();
    if menu_contrast_ratio(primary, fill) >= 4.5 {
        return primary;
    }
    if menu_contrast_ratio(Color32::WHITE, fill) >= menu_contrast_ratio(Color32::BLACK, fill) {
        Color32::WHITE
    } else {
        Color32::BLACK
    }
}

#[inline]
pub(crate) fn checked_icon_row_tick_color(visuals: &egui::Visuals) -> Color32 {
    let menu_bg = visuals.widgets.open.bg_fill;
    let focus = visuals.hyperlink_color;
    if menu_contrast_ratio(focus, menu_bg) >= 4.5 {
        focus
    } else {
        visuals.text_color()
    }
}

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

type GridCtxWidthKey = (Locale, u32, u64, u32, u64);
type GridCtxCacheEntry = (GridCtxWidthKey, f32);

pub(crate) struct CachedMenuLabels {
    locale: Locale,
    labels: [String; 9],
    shortcuts_key: Option<(Locale, u64)>,
    file_shortcuts: [String; 5],
    galley_epoch: ui_theme::GalleyEpoch,
    galley_key: Option<(Locale, u64, u32, u32, u64)>,
    galleys: [Option<Arc<Galley>>; 9],
    grid_ctx_cache: Option<GridCtxCacheEntry>,
}

impl CachedMenuLabels {
    pub(crate) fn from_catalog(catalog: &Catalog) -> Self {
        Self {
            locale: catalog.locale(),
            labels: std::array::from_fn(|i| {
                let (key, fallback) = MENU_KEYS[i];
                catalog.get(key).unwrap_or(fallback).to_owned()
            }),
            shortcuts_key: None,
            file_shortcuts: std::array::from_fn(|_| String::new()),
            galley_epoch: ui_theme::GalleyEpoch::default(),
            galley_key: None,
            galleys: std::array::from_fn(|_| None),
            grid_ctx_cache: None,
        }
    }

    pub(crate) fn sync_file_shortcuts(
        &mut self,
        locale: Locale,
        commands: &commands::CommandRegistry,
    ) {
        const FILE_CMDS: [&str; 5] = [
            "subtitle/new",
            "subtitle/open",
            "subtitle/save",
            "subtitle/save/as",
            "app/exit",
        ];
        let key = (locale, commands.custom_bindings_hash());
        if self.shortcuts_key == Some(key) {
            return;
        }
        self.shortcuts_key = Some(key);
        let is_vi = locale == Locale::Vi;
        for (slot, cmd_id) in self.file_shortcuts.iter_mut().zip(FILE_CMDS) {
            slot.clear();
            if let Some(lbl) = commands.primary_shortcut_label(cmd_id, is_vi) {
                *slot = lbl;
            }
        }
    }

    #[inline]
    pub(crate) fn file_shortcut(&self, index: usize) -> &str {
        self.file_shortcuts.get(index).map_or("", String::as_str)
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
            self.grid_ctx_cache = None;
        }
    }

    fn ensure_galleys(&mut self, ui: &Ui, theme_rev: u64, menu_h: f32, ppp_bits: u32) -> u64 {
        let epoch = self.galley_epoch.sync(ui.ctx());
        let target_size = (menu_h - 2.0).clamp(9.5, 12.0);
        let size_bits = target_size.to_bits();
        let key = (self.locale, theme_rev, ppp_bits, size_bits, epoch);
        if self.galley_key == Some(key) {
            return epoch;
        }
        let mut font_id = TextStyle::Button.resolve(ui.style());
        font_id.size = target_size;
        let color = ui.visuals().widgets.inactive.text_color();
        ui.fonts_mut(|f| {
            let mut max_h = 0.0_f32;
            for (i, lbl) in self.labels.iter().enumerate() {
                let g = f.layout_no_wrap(lbl.clone(), font_id.clone(), color);
                max_h = max_h.max(g.size().y);
                self.galleys[i] = Some(g);
            }
            if max_h > menu_h && max_h > 0.0 {
                let fitted = (target_size * ((menu_h - 0.5) / max_h)).clamp(8.5, target_size);
                font_id.size = fitted;
                for (i, lbl) in self.labels.iter().enumerate() {
                    self.galleys[i] = Some(f.layout_no_wrap(lbl.clone(), font_id.clone(), color));
                }
            }
        });
        self.galley_key = Some(key);
        epoch
    }

    fn ensure_grid_ctx_min_w(
        &mut self,
        ui: &Ui,
        catalog: &Catalog,
        epoch: u64,
        ppp_bits: u32,
    ) -> f32 {
        let font_id = TextStyle::Button.resolve(ui.style());
        let (font_size_bits, font_fam) = font_sig(&font_id);
        let key = (self.locale, ppp_bits, epoch, font_size_bits, font_fam);
        if let Some((cached_k, w)) = self.grid_ctx_cache
            && cached_k == key
        {
            return w;
        }
        let w = grid_ctx_min_inner_w(ui, catalog);
        self.grid_ctx_cache = Some((key, w));
        w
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

fn str_sig(s: &str) -> (u64, u64, usize) {
    let mut h1: u64 = 0xcbf2_9ce4_8422_2325;
    let mut h2: u64 = 0x8422_2325_cbf2_9ce4;
    for &b in s.as_bytes() {
        h1 ^= u64::from(b);
        h1 = h1.wrapping_mul(0x0100_0000_01b3);
        h2 = h2.wrapping_mul(0x0000_0100_0000_01b3) ^ u64::from(b);
    }
    (h1, h2, s.len())
}

fn font_sig(font: &egui::FontId) -> (u32, u64) {
    let fam = match &font.family {
        egui::FontFamily::Proportional => 1,
        egui::FontFamily::Monospace => 2,
        egui::FontFamily::Name(n) => str_sig(n.as_ref()).0 | 4,
    };
    (font.size.to_bits(), fam)
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct MenuRowCacheKey {
    ppp_bits: u32,
    epoch: u64,
    font_size_bits: u32,
    font_fam: u64,
    color_rgba: [u8; 4],
    max_w_bits: u32,
    middle_elide: bool,
    text_sig: (u64, u64, usize),
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct SubmenuWidthCacheKey {
    ppp_bits: u32,
    epoch: u64,
    font_size_bits: u32,
    font_fam: u64,
    mode: u8,
    labels_sig: (u64, u64, usize),
}

struct MenuLayoutCache {
    epoch: ui_theme::GalleyEpoch,
    last_epoch: u64,
    last_ppp_bits: u32,
    row_galleys: HashMap<MenuRowCacheKey, (Arc<Galley>, bool)>,
    submenu_widths: HashMap<SubmenuWidthCacheKey, f32>,
    #[cfg(test)]
    misses: usize,
}

impl MenuLayoutCache {
    fn new() -> Self {
        Self {
            epoch: ui_theme::GalleyEpoch::default(),
            last_epoch: 0,
            last_ppp_bits: 0,
            row_galleys: HashMap::with_capacity(256),
            submenu_widths: HashMap::with_capacity(64),
            #[cfg(test)]
            misses: 0,
        }
    }

    fn sync(&mut self, ctx: &egui::Context) -> (u64, u32) {
        let ep = self.epoch.sync(ctx);
        let ppp = ctx.pixels_per_point().to_bits();
        if ep != self.last_epoch || ppp != self.last_ppp_bits {
            self.row_galleys.clear();
            self.submenu_widths.clear();
            self.last_epoch = ep;
            self.last_ppp_bits = ppp;
        }
        (ep, ppp)
    }
}

fn with_menu_layout_cache<R>(
    ctx: &egui::Context,
    f: impl FnOnce(&mut MenuLayoutCache, u64, u32) -> R,
) -> R {
    let cache_id = egui::Id::unique("hlouis_menu_layout_cache");
    let arc =
        if let Some(existing) = ctx.data(|d| d.get_temp::<Arc<Mutex<MenuLayoutCache>>>(cache_id)) {
            existing
        } else {
            let created = Arc::new(Mutex::new(MenuLayoutCache::new()));
            ctx.data_mut(|d| d.insert_temp(cache_id, Arc::clone(&created)));
            created
        };
    let Ok(mut guard) = arc.lock() else {
        let mut fallback = MenuLayoutCache::new();
        let (ep, ppp) = fallback.sync(ctx);
        return f(&mut fallback, ep, ppp);
    };
    let (ep, ppp) = guard.sync(ctx);
    f(&mut guard, ep, ppp)
}

/// Returns `true` for Unicode combining marks (`Mn`/`Mc`/`Me`) and variation selectors
/// (`U+FE00..=U+FE0F`, `U+E0100..=U+E01EF`) that must stay attached to their preceding base.
#[inline]
fn is_combining_or_variation_selector(ch: char) -> bool {
    if ch <= '\x7F' {
        return false;
    }
    let cp = ch as u32;
    matches!(
        cp,
        0x0300..=0x036F
            | 0x0483..=0x0489
            | 0x0591..=0x05BD
            | 0x05BF
            | 0x05C1..=0x05C2
            | 0x05C4..=0x05C5
            | 0x05C7
            | 0x0610..=0x061A
            | 0x064B..=0x065F
            | 0x0670
            | 0x06D6..=0x06DC
            | 0x06DF..=0x06E4
            | 0x06E7..=0x06E8
            | 0x06EA..=0x06ED
            | 0x0711
            | 0x0730..=0x074A
            | 0x07A6..=0x07B0
            | 0x07EB..=0x07F3
            | 0x07FD
            | 0x0900..=0x0903
            | 0x093A..=0x093C
            | 0x093E..=0x094F
            | 0x0951..=0x0957
            | 0x0962..=0x0963
            | 0x0E31
            | 0x0E34..=0x0E3A
            | 0x0E47..=0x0E4E
            | 0x0EB1
            | 0x0EB4..=0x0EBC
            | 0x0EC8..=0x0ECE
            | 0x1AB0..=0x1AFF
            | 0x1DC0..=0x1DFF
            | 0x20D0..=0x20FF
            | 0x302A..=0x302F
            | 0x3099..=0x309A
            | 0xFE00..=0xFE0F
            | 0xFE20..=0xFE2F
            | 0x1D165..=0x1D169
            | 0x1D16D..=0x1D172
            | 0x1D17B..=0x1D182
            | 0x1D185..=0x1D18B
            | 0x1D1AA..=0x1D1AD
            | 0xE0100..=0xE01EF
    )
}

fn elide_safe_boundaries(label: &str) -> Vec<usize> {
    let mut bounds = Vec::with_capacity(label.len() + 1);
    let mut prev: Option<char> = None;
    for (idx, ch) in label.char_indices() {
        let forbidden = prev.is_some_and(|p| p == '\u{200D}')
            || ch == '\u{200D}'
            || is_combining_or_variation_selector(ch);
        if idx == 0 || !forbidden {
            bounds.push(idx);
        }
        prev = Some(ch);
    }
    bounds.push(label.len());
    bounds
}

fn elide_label_to_width_uncached(
    painter: &egui::Painter,
    label: &str,
    font_id: &egui::FontId,
    color: Color32,
    max_width: f32,
    middle_elide: bool,
) -> (Arc<Galley>, bool) {
    let full = painter.layout_no_wrap(label.to_owned(), font_id.clone(), color);
    if full.size().x <= max_width {
        return (full, false);
    }
    let ellipsis = painter.layout_no_wrap("…".to_owned(), font_id.clone(), color);
    if ellipsis.size().x >= max_width {
        return (ellipsis, true);
    }
    let bounds = elide_safe_boundaries(label);
    let total_chars = bounds.len().saturating_sub(1);
    let mut buf = String::with_capacity(label.len() + 3);
    if middle_elide && total_chars >= 2 {
        let mut lo = 0usize;
        let mut hi = total_chars;
        let mut best_k = 0usize;
        while lo <= hi {
            let mid = lo.midpoint(hi);
            let front = mid.div_ceil(2);
            let back = mid - front;
            buf.clear();
            buf.push_str(&label[..bounds[front]]);
            buf.push('…');
            buf.push_str(&label[bounds[total_chars - back]..]);
            let g = painter.layout_no_wrap(buf.clone(), font_id.clone(), color);
            if g.size().x <= max_width {
                best_k = mid;
                lo = mid + 1;
            } else if mid == 0 {
                break;
            } else {
                hi = mid - 1;
            }
        }
        let front = best_k.div_ceil(2);
        let back = best_k - front;
        buf.clear();
        buf.push_str(&label[..bounds[front]]);
        buf.push('…');
        buf.push_str(&label[bounds[total_chars - back]..]);
        return (painter.layout_no_wrap(buf, font_id.clone(), color), true);
    }

    let mut lo = 0usize;
    let mut hi = total_chars;
    let mut best_end = 0usize;
    while lo <= hi {
        let mid = lo.midpoint(hi);
        let end = bounds[mid];
        buf.clear();
        buf.push_str(&label[..end]);
        buf.push('…');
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
    buf.push('…');
    (painter.layout_no_wrap(buf, font_id.clone(), color), true)
}

fn cached_elide_label_to_width(
    ui: &Ui,
    label: &str,
    font_id: &egui::FontId,
    color: Color32,
    max_width: Option<f32>,
    middle_elide: bool,
) -> (Arc<Galley>, bool) {
    let (font_size_bits, font_fam) = font_sig(font_id);
    let max_w_bits = max_width.map_or(0, f32::to_bits);
    let text_sig = str_sig(label);
    if let Some(hit) = with_menu_layout_cache(ui.ctx(), |cache, ep, ppp| {
        let key = MenuRowCacheKey {
            ppp_bits: ppp,
            epoch: ep,
            font_size_bits,
            font_fam,
            color_rgba: color.to_array(),
            max_w_bits,
            middle_elide,
            text_sig,
        };
        cache.row_galleys.get(&key).cloned()
    }) {
        return hit;
    }

    let computed = if let Some(cap) = max_width {
        elide_label_to_width_uncached(ui.painter(), label, font_id, color, cap, middle_elide)
    } else {
        (
            ui.painter()
                .layout_no_wrap(label.to_owned(), font_id.clone(), color),
            false,
        )
    };
    with_menu_layout_cache(ui.ctx(), |cache, ep, ppp| {
        if cache.row_galleys.len() >= 1024 {
            cache.row_galleys.clear();
        }
        let key = MenuRowCacheKey {
            ppp_bits: ppp,
            epoch: ep,
            font_size_bits,
            font_fam,
            color_rgba: color.to_array(),
            max_w_bits,
            middle_elide,
            text_sig,
        };
        cache.row_galleys.insert(key, computed.clone());
        #[cfg(test)]
        {
            cache.misses += 1;
        }
    });
    computed
}

fn cached_shortcut_galley(
    ui: &Ui,
    shortcut: &str,
    font_id: &egui::FontId,
    color: Color32,
) -> Option<Arc<Galley>> {
    if shortcut.is_empty() {
        return None;
    }
    let (font_size_bits, font_fam) = font_sig(font_id);
    let text_sig = str_sig(shortcut);
    if let Some((hit, _)) = with_menu_layout_cache(ui.ctx(), |cache, ep, ppp| {
        let key = MenuRowCacheKey {
            ppp_bits: ppp,
            epoch: ep,
            font_size_bits,
            font_fam,
            color_rgba: color.to_array(),
            max_w_bits: u32::MAX,
            middle_elide: false,
            text_sig,
        };
        cache.row_galleys.get(&key).cloned()
    }) {
        return Some(hit);
    }
    let built = ui.fonts_mut(|f| f.layout_no_wrap(shortcut.to_owned(), font_id.clone(), color));
    with_menu_layout_cache(ui.ctx(), |cache, ep, ppp| {
        if cache.row_galleys.len() >= 1024 {
            cache.row_galleys.clear();
        }
        let key = MenuRowCacheKey {
            ppp_bits: ppp,
            epoch: ep,
            font_size_bits,
            font_fam,
            color_rgba: color.to_array(),
            max_w_bits: u32::MAX,
            middle_elide: false,
            text_sig,
        };
        cache.row_galleys.insert(key, (Arc::clone(&built), false));
        #[cfg(test)]
        {
            cache.misses += 1;
        }
    });
    Some(built)
}

/// Restores theme borders and backgrounds for inputs/buttons embedded inside an egui menu.
pub(crate) fn restore_submenu_control_visuals(
    ui: &mut Ui,
    border_col: Color32,
    focus_col: Color32,
) {
    let global = ui.ctx().global_style();
    let style = ui.style_mut();
    style.visuals.widgets = global.visuals.widgets.clone();
    style.visuals.extreme_bg_color = global.visuals.extreme_bg_color;
    style.spacing.button_padding = Vec2::new(6.0, 2.0);
    let base_stroke = Stroke::new(1.0, border_col);
    let hover_stroke = Stroke::new(1.2, focus_col);
    if style.visuals.widgets.inactive.bg_stroke == Stroke::NONE
        || style.visuals.widgets.inactive.bg_stroke.width < 1.0
    {
        style.visuals.widgets.inactive.bg_stroke = base_stroke;
    }
    if style.visuals.widgets.hovered.bg_stroke == Stroke::NONE
        || style.visuals.widgets.hovered.bg_stroke.width < 1.0
    {
        style.visuals.widgets.hovered.bg_stroke = hover_stroke;
    }
    if style.visuals.widgets.active.bg_stroke == Stroke::NONE
        || style.visuals.widgets.active.bg_stroke.width < 1.0
    {
        style.visuals.widgets.active.bg_stroke = hover_stroke;
    }
}

#[allow(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    clippy::fn_params_excessive_bools
)]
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
    middle_elide: bool,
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
    let text_left = MENU_TEXT_LEFT;

    let shortcut_galley = cached_shortcut_galley(ui, shortcut, &font_id, shortcut_col);

    let icon_check_w = if checked.is_some() && has_icon && !is_submenu {
        16.0
    } else {
        0.0
    };
    let trailing_w = if is_submenu {
        12.0
    } else if let Some(ref sg) = shortcut_galley {
        sg.size().x
            + if icon_check_w > 0.0 {
                4.0 + icon_check_w
            } else {
                0.0
            }
    } else {
        icon_check_w
    };
    let trailing_gap = if trailing_w > 0.0 {
        MENU_SHORTCUT_GAP
    } else {
        MENU_RIGHT_PAD
    };

    let (label_galley, was_elided) = if let Some(cap_w) = max_width {
        let max_lbl_w = (cap_w - text_left - trailing_gap - trailing_w - MENU_RIGHT_PAD).max(16.0);
        cached_elide_label_to_width(ui, label, &font_id, text_col, Some(max_lbl_w), middle_elide)
    } else {
        cached_elide_label_to_width(ui, label, &font_id, text_col, None, false)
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
    let (rect, mut resp) = ui.allocate_exact_size(Vec2::new(alloc_w, MENU_ROW_HEIGHT), sense);
    if checked.is_some() && enabled {
        resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    }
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
            if checked == Some(true)
                && !matches!(ic, MenuIcon::LanguageEnglish | MenuIcon::LanguageVietnamese)
            {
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
            painter.image(
                tid,
                icon_rect,
                FileMenuState::menu_icon_uv(ic, ui.ctx().pixels_per_point()),
                tint,
            );
        } else if let Some(chk) = checked {
            let box_center = Pos2::new(
                rect.left() + MENU_LEFT_PAD + MENU_ICON_SIZE * 0.5,
                rect.center().y,
            );
            let hovered_chk = enabled && (resp.hovered() || resp.has_focus());
            let pressed_chk = enabled && resp.is_pointer_button_down_on();
            let mut box_rect = Rect::from_center_size(box_center, Vec2::splat(14.0));
            if pressed_chk {
                box_rect = box_rect.shrink(0.6);
            }
            let accent = ui.visuals().selection.bg_fill;
            let focus = ui.visuals().hyperlink_color;
            let hover_accent = mix_c32(accent, focus, 1, 3);
            if hovered_chk {
                painter.rect_filled(
                    box_rect.expand(2.5),
                    CornerRadius::same(4),
                    Color32::from_rgba_unmultiplied(focus.r(), focus.g(), focus.b(), 45),
                );
            }
            if chk {
                let fill = if !enabled {
                    Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), 110)
                } else if hovered_chk {
                    hover_accent
                } else {
                    accent
                };
                painter.rect_filled(box_rect, CornerRadius::same(2), fill);
                if hovered_chk {
                    painter.rect_stroke(
                        box_rect,
                        CornerRadius::same(2),
                        Stroke::new(1.25, focus),
                        egui::StrokeKind::Inside,
                    );
                }
                let tick_base = checked_checkbox_tick_color(fill, ui.visuals());
                let tick_alpha = if !enabled {
                    150
                } else if hovered_chk {
                    215
                } else {
                    255
                };
                let tick_stroke = Stroke::new(
                    1.75,
                    Color32::from_rgba_unmultiplied(
                        tick_base.r(),
                        tick_base.g(),
                        tick_base.b(),
                        tick_alpha,
                    ),
                );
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
                let base_fill = ui.visuals().extreme_bg_color;
                let fill = if !enabled {
                    Color32::from_rgba_unmultiplied(
                        base_fill.r(),
                        base_fill.g(),
                        base_fill.b(),
                        140,
                    )
                } else if hovered_chk {
                    ui.visuals().widgets.hovered.bg_fill
                } else {
                    base_fill
                };
                let base_border = ui.visuals().widgets.noninteractive.bg_stroke.color;
                let (border_w, border_col) = if hovered_chk {
                    (1.5, focus)
                } else if enabled {
                    (1.3, base_border)
                } else {
                    (
                        1.1,
                        Color32::from_rgba_unmultiplied(
                            base_border.r(),
                            base_border.g(),
                            base_border.b(),
                            110,
                        ),
                    )
                };
                painter.rect_filled(box_rect, CornerRadius::same(2), fill);
                painter.rect_stroke(
                    box_rect,
                    CornerRadius::same(2),
                    Stroke::new(border_w, border_col),
                    egui::StrokeKind::Inside,
                );
                if hovered_chk {
                    let ghost_stroke = Stroke::new(
                        1.55,
                        Color32::from_rgba_unmultiplied(focus.r(), focus.g(), focus.b(), 95),
                    );
                    painter.line_segment(
                        [
                            Pos2::new(box_rect.left() + 3.2, box_rect.center().y + 0.3),
                            Pos2::new(box_rect.center().x - 0.4, box_rect.bottom() - 3.3),
                        ],
                        ghost_stroke,
                    );
                    painter.line_segment(
                        [
                            Pos2::new(box_rect.center().x - 0.4, box_rect.bottom() - 3.3),
                            Pos2::new(box_rect.right() - 3.0, box_rect.top() + 3.3),
                        ],
                        ghost_stroke,
                    );
                }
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
        } else {
            let check_reserve = if checked.is_some() && has_icon {
                if checked == Some(true) {
                    let cx = rect.right() - MENU_RIGHT_PAD - 6.0;
                    let cy = rect.center().y;
                    let tick_col = checked_icon_row_tick_color(ui.visuals());
                    painter.line_segment(
                        [Pos2::new(cx - 4.0, cy), Pos2::new(cx - 1.2, cy + 3.2)],
                        Stroke::new(1.65, tick_col),
                    );
                    painter.line_segment(
                        [Pos2::new(cx - 1.2, cy + 3.2), Pos2::new(cx + 4.2, cy - 3.2)],
                        Stroke::new(1.65, tick_col),
                    );
                }
                18.0
            } else {
                0.0
            };
            if let Some(sg) = shortcut_galley {
                let sx = rect.right() - MENU_RIGHT_PAD - check_reserve - sg.size().x;
                let sy = rect.center().y - sg.size().y * 0.5;
                painter.galley(Pos2::new(sx, sy), sg, shortcut_col);
            }
        }
    }

    // Middle-elided MRU rows supply the full path instead of the numbered basename.
    if was_elided && !middle_elide {
        resp.on_hover_text(label)
    } else {
        resp
    }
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
        ui, tex_id, icon, label, shortcut, enabled, None, false, false, None, false,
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
        false,
    )
}

#[inline]
fn styled_menu_item_middle_elided_w(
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
        true,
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
        false,
    );
    let changed = if enabled && resp.clicked() {
        *checked = !*checked;
        true
    } else {
        false
    };
    (changed, resp)
}

/// Dynamic lists need a live side budget: their previous width can be stale after a resize.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SideMenu {
    Standard,
    Interactive,
    FitSide,
}

const RECENT_MAX_INNER_W: f32 = 460.0;

/// Horizontal-only submenu popup (`RIGHT_START` / `LEFT_START`) so submenus never fall back
/// vertically on top of sibling menu items below or above.
#[allow(clippy::too_many_lines)]
fn show_side_submenu<R>(
    ui: &Ui,
    button_response: &Response,
    mode: SideMenu,
    pal: &theme::Palette,
    content: impl FnOnce(&mut Ui) -> R,
) {
    let measurement_frame = Frame::menu(ui.style());
    let id = SubMenu::id_from_widget_id(button_response.id);
    let (open_item, menu_id) =
        MenuState::from_ui(ui, |state, stack| (state.open_item, stack.unique_id));
    MenuState::mark_shown(ui.ctx(), menu_id);

    let parent_config = MenuConfig::find(ui);
    let menu_config = MenuConfig::new()
        .close_behavior(if mode == SideMenu::Interactive {
            PopupCloseBehavior::CloseOnClickOutside
        } else {
            parent_config.close_behavior
        })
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

    let is_any_open = open_item.is_some();
    let mut is_open = open_item == Some(id);
    let was_open = is_open;
    let mut set_open = None;

    let button_rect = button_response
        .rect
        .expand2(ui.style().spacing.item_spacing / 2.0);
    let is_hovered = hover_pos.is_some_and(|pos| button_rect.contains(pos));

    let clicked = button_response.clicked();
    let clicked_by_pointer = button_response.clicked_by(PointerButton::Primary);
    let clicked_by_keyboard_or_access = clicked && !clicked_by_pointer;
    let focused = button_response.enabled() && button_response.has_focus();
    let arrow_right = focused && ui.input(|i| i.key_pressed(egui::Key::ArrowRight));
    if arrow_right {
        ui.memory_mut(|mem| mem.move_focus(FocusDirection::None));
    }
    let enter = arrow_right || (focused && clicked_by_keyboard_or_access);
    let keyboard_open = enter || (!was_open && clicked_by_keyboard_or_access);
    let kbd_id = id.with("side_kbd");
    let pointer_changed = ui.input(|i| i.pointer.delta() != Vec2::ZERO || i.pointer.any_click());
    let ignore_hover = ui.ctx().data_mut(|d| {
        let cur = if keyboard_open {
            true
        } else if !was_open || pointer_changed {
            false
        } else {
            d.get_temp::<bool>(kbd_id).unwrap_or(false)
        };
        d.insert_temp(kbd_id, cur);
        cur
    });

    if is_open && clicked_by_keyboard_or_access && !enter {
        set_open = Some(false);
        is_open = false;
    }

    let should_open = button_response.enabled()
        && (enter || (!was_open && clicked) || (is_hovered && !is_any_open));
    if should_open {
        set_open = Some(true);
        is_open = true;
        MenuState::from_id(ui.ctx(), menu_id, |state| {
            state.open_item = None;
        });
    }

    let gap = measurement_frame.total_margin().sum().x * 0.5 + menu_config.submenu_gap;
    let mut response = button_response.clone();
    let expand = Vec2::new(0.0, measurement_frame.total_margin().sum().y * 0.5);
    response.interact_rect = response.interact_rect.expand2(expand);

    let content_rect = ui.ctx().content_rect();
    let client_h = ui_theme::modal::client_rect(ui.ctx()).height();
    let btn_global = ui
        .ctx()
        .layer_transform_to_global(response.layer_id)
        .map_or(response.interact_rect, |t| t * response.interact_rect);
    let margin = measurement_frame.total_margin().sum().x;
    let est_sub_w = if mode == SideMenu::FitSide {
        RECENT_MAX_INNER_W + margin
    } else {
        Popup::from_response(&response)
            .id(id)
            .get_expected_size()
            .map_or(210.0, |sz| sz.x)
    };
    let right_space = content_rect.right() - btn_global.right() - gap;
    let left_space = btn_global.left() - content_rect.left() - gap;
    let open_right = right_space >= est_sub_w || right_space >= left_space;
    let side_w = if open_right { right_space } else { left_space };
    let (primary_align, horiz_alts): (RectAlign, &[RectAlign]) = if open_right {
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
    };

    let popup_response = Popup::from_response(&response)
        .id(id)
        .kind(PopupKind::Menu)
        .open(is_open)
        .align(primary_align)
        // Keep the chosen horizontal side even when egui has a stale size from a wider viewport.
        .align_alternatives(match (mode, open_right) {
            (SideMenu::FitSide, true) => &[RectAlign::RIGHT_END],
            (SideMenu::FitSide, false) => &[RectAlign::LEFT_END],
            _ => horiz_alts,
        })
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
            let open_t = ui_theme::eval_popup_open_spring(ui.ctx(), id, true);
            if open_t < 0.999 {
                ui.set_opacity(0.65 + 0.35 * open_t);
            }
            if button_response.clicked() || button_response.is_pointer_button_down_on() {
                ui.ctx().move_to_top(ui.layer_id());
            }
            if mode == SideMenu::FitSide {
                // Reserve a point for pixel snapping at fractional DPI.
                ui.set_max_width((side_w - margin - 1.0).max(0.0));
            }
            // W22 K1: a submenu taller than the client area scrolls; egui then shifts it up or
            // down so it fits, and it can never cover the caption bar.
            let max_h = menu_body_max_height(ui, client_h);
            let out = menu_scroll_body(ui, max_h, content);
            let menu_rect = ui_theme::snap_rect_px(ui.min_rect(), ui.ctx().pixels_per_point());
            ui_theme::paint_cyber_elevation_edges(ui.painter(), menu_rect, pal, 3, 4.0);
            out
        });

    if let Some(popup_response) = &popup_response {
        let is_deepest_submenu = MenuState::is_deepest_open_sub_menu(ui.ctx(), id);
        let clicked_outside = is_deepest_submenu
            && popup_response.response.clicked_elsewhere()
            && menu_root_response.clicked_elsewhere();
        let submenu_button_clicked = button_response.clicked();
        let clicked_inside = is_deepest_submenu
            && !submenu_button_clicked
            && response.ctx.input(|i| i.pointer.any_click())
            && hover_pos.is_some_and(|pos| popup_response.response.interact_rect.contains(pos));

        let click_close = match menu_config.close_behavior {
            PopupCloseBehavior::CloseOnClick => clicked_outside || clicked_inside,
            PopupCloseBehavior::CloseOnClickOutside => clicked_outside,
            PopupCloseBehavior::IgnoreClicks => false,
        };
        if click_close {
            set_open = Some(false);
            ui.close();
        }

        let is_moving_towards_rect = ui.input(|i| {
            i.pointer
                .is_moving_towards_rect(&popup_response.response.rect)
        });
        if is_moving_towards_rect {
            ui.request_repaint();
        }
        let hovering_other_menu_entry = is_open
            && !ignore_hover
            && !is_hovered
            && !popup_response.response.contains_pointer()
            && !is_moving_towards_rect
            && is_hovering_menu;

        if popup_response.response.should_close() {
            ui.close();
        }
        if hovering_other_menu_entry {
            set_open = Some(false);
        }
        if ui.will_parent_close() {
            ui.data_mut(egui::util::IdTypeMap::remove_by_type::<MenuState>);
        }
    }

    if let Some(set_open) = set_open {
        MenuState::from_id(ui.ctx(), menu_id, |state| {
            state.open_item = set_open.then_some(id);
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn styled_submenu_button_impl(
    ui: &mut Ui,
    pal: &theme::Palette,
    tex_id: Option<TextureId>,
    icon: Option<MenuIcon>,
    label: &str,
    enabled: bool,
    max_width: Option<f32>,
    mode: SideMenu,
    add_contents: impl FnOnce(&mut Ui),
) {
    let next_id = ui.next_auto_id();
    let is_open = enabled
        && MenuState::from_ui(ui, |state, _| {
            state.open_item == Some(SubMenu::id_from_widget_id(next_id))
        });
    let resp = paint_menu_row_constrained(
        ui, tex_id, icon, label, "", enabled, None, is_open, true, max_width, false,
    );
    if enabled {
        show_side_submenu(ui, &resp, mode, pal, add_contents);
    }
}

#[allow(clippy::too_many_arguments)]
fn styled_submenu_button_w(
    ui: &mut Ui,
    pal: &theme::Palette,
    tex_id: Option<TextureId>,
    icon: Option<MenuIcon>,
    label: &str,
    enabled: bool,
    max_width: Option<f32>,
    add_contents: impl FnOnce(&mut Ui),
) {
    styled_submenu_button_impl(
        ui,
        pal,
        tex_id,
        icon,
        label,
        enabled,
        max_width,
        SideMenu::Standard,
        add_contents,
    );
}

#[allow(clippy::too_many_arguments)]
fn styled_submenu_button_interactive_w(
    ui: &mut Ui,
    pal: &theme::Palette,
    tex_id: Option<TextureId>,
    icon: Option<MenuIcon>,
    label: &str,
    enabled: bool,
    max_width: f32,
    add_contents: impl FnOnce(&mut Ui),
) {
    styled_submenu_button_impl(
        ui,
        pal,
        tex_id,
        icon,
        label,
        enabled,
        Some(max_width),
        SideMenu::Interactive,
        add_contents,
    );
}

#[inline]
fn styled_submenu_button(
    ui: &mut Ui,
    pal: &theme::Palette,
    tex_id: Option<TextureId>,
    icon: Option<MenuIcon>,
    label: &str,
    enabled: bool,
    add_contents: impl FnOnce(&mut Ui),
) {
    styled_submenu_button_w(ui, pal, tex_id, icon, label, enabled, None, add_contents);
}

/// Height a menu popup body may use so the popup frame stays inside `space` (W22 K1).
#[inline]
fn menu_body_max_height(ui: &Ui, space: f32) -> f32 {
    let margin = Frame::menu(ui.style()).total_margin().sum().y;
    (space - margin).max(ui.spacing().interact_size.y * 2.0)
}

/// Menu body that scrolls when it is taller than `max_h`, so every item stays reachable in a
/// short window instead of being cut at the window bottom (W22 K1). Each opening starts at the
/// first item: the offset of a previous opening is not kept (W22 GUI QA).
#[inline]
fn menu_scroll_body<R>(ui: &mut Ui, max_h: f32, add_contents: impl FnOnce(&mut Ui) -> R) -> R {
    let pass = ui.ctx().cumulative_pass_nr();
    let seen_id = ui.scope_id().with("hlouis_menu_scroll_pass");
    let just_opened = ui.ctx().data_mut(|d| {
        let last = d.get_temp_mut_or(seen_id, 0_u64);
        let opened = pass.saturating_sub(*last) > 1;
        *last = pass;
        opened
    });
    let mut area = egui::ScrollArea::vertical();
    if just_opened {
        area = area.vertical_scroll_offset(0.0);
    }
    area.id_salt("hlouis_menu_scroll")
        // Wheel and scroll bar only: a press on a menu item must stay a click, never a drag.
        .scroll_source(egui::containers::scroll_area::ScrollSource {
            scroll_bar: true,
            drag: egui::containers::scroll_area::DragScroll::Never,
            mouse_wheel: true,
        })
        .max_height(max_h)
        // The popup area's first (sizing) pass caps the available height at egui's default area
        // size (400 pt); later frames reuse that size. Without this floor a tall menu in a large
        // window stayed 400 pt high and its lower items sat outside the clip (clicks missed).
        // `auto_shrink` still fits a short menu to its content.
        .min_scrolled_height(max_h)
        .auto_shrink([true, true])
        .show(ui, add_contents)
        .inner
}

/// `space_below` is the height from the menu bar bottom to the bottom of the client area.
fn wrap_top_menu_popup(
    ui: &mut Ui,
    pal: &theme::Palette,
    space_below: f32,
    add_contents: impl FnOnce(&mut Ui),
) {
    let open_t = ui_theme::eval_popup_open_spring(ui.ctx(), ui.scope_id(), true);
    if open_t < 0.999 {
        ui.set_opacity(0.65 + 0.35 * open_t);
    }
    let max_h = menu_body_max_height(ui, space_below);
    menu_scroll_body(ui, max_h, add_contents);
    let menu_rect = ui_theme::snap_rect_px(ui.min_rect(), ui.ctx().pixels_per_point());
    ui_theme::paint_cyber_elevation_edges(ui.painter(), menu_rect, pal, 3, 4.0);
}

#[inline]
fn flush_submenu_inner_w(ui: &Ui, target_right_x: f32, min_outer_w: f32) -> f32 {
    let ml = f32::from(ui.style().spacing.menu_margin.left);
    let mr = f32::from(ui.style().spacing.menu_margin.right);
    let sub_left = ui.available_rect_before_wrap().left() - ml;
    (target_right_x - sub_left - ml - mr)
        .max((min_outer_w - ml - mr).max(120.0))
        .min(ui.available_width())
}

/// Tight content-fit submenu inner width with symmetric left/right margins (`pad_right == pad_left`).
fn tight_submenu_inner_w(ui: &Ui, labels: &[&str], inline_checkbox: bool) -> f32 {
    let font_id = TextStyle::Button.resolve(ui.style());
    let (font_size_bits, font_fam) = font_sig(&font_id);
    let mut h1: u64 = 0xcbf2_9ce4_8422_2325 ^ (labels.len() as u64);
    let mut h2: u64 = 0x8422_2325_cbf2_9ce4 ^ (labels.len() as u64);
    for &lbl in labels {
        let (a, b, len) = str_sig(lbl);
        h1 = h1.wrapping_mul(0x0100_0000_01b3) ^ a ^ (len as u64);
        h2 = h2.wrapping_mul(0x0000_0100_0000_01b3) ^ b;
    }
    let mode = u8::from(inline_checkbox);
    let labels_sig = (h1, h2, labels.len());
    if let Some(hit) = with_menu_layout_cache(ui.ctx(), |cache, ep, ppp| {
        let key = SubmenuWidthCacheKey {
            ppp_bits: ppp,
            epoch: ep,
            font_size_bits,
            font_fam,
            mode,
            labels_sig,
        };
        cache.submenu_widths.get(&key).copied()
    }) {
        return hit;
    }

    let color = ui.visuals().widgets.inactive.text_color();
    let mut max_label_w = 0.0_f32;
    ui.fonts_mut(|f| {
        for &lbl in labels {
            let w = f
                .layout_no_wrap(lbl.to_owned(), font_id.clone(), color)
                .size()
                .x;
            if w > max_label_w {
                max_label_w = w;
            }
        }
    });
    let _ = inline_checkbox;
    let text_left_pad = MENU_TEXT_LEFT;
    let equal_right_pad = MENU_TEXT_LEFT;
    let width = (text_left_pad + max_label_w + equal_right_pad)
        .ceil()
        .max(120.0);
    with_menu_layout_cache(ui.ctx(), |cache, ep, ppp| {
        if cache.submenu_widths.len() >= 256 {
            cache.submenu_widths.clear();
        }
        let key = SubmenuWidthCacheKey {
            ppp_bits: ppp,
            epoch: ep,
            font_size_bits,
            font_fam,
            mode,
            labels_sig,
        };
        cache.submenu_widths.insert(key, width);
        #[cfg(test)]
        {
            cache.misses += 1;
        }
    });
    width
}

/// Computes dynamic inner width (`320.0..=460.0 dp`, bounded by the current side) for
/// `Video -> Recent` and `Audio -> Recent` submenus (`W18-UI-08`), cached with 0 steady allocs.
fn recent_submenu_inner_w(
    ui: &Ui,
    entries: &[crate::file_menu_state::RecentMenuEntry],
    empty_lbl: &str,
) -> f32 {
    let side_cap = ui.available_width();
    let font_id = TextStyle::Button.resolve(ui.style());
    let (font_size_bits, font_fam) = font_sig(&font_id);
    let len = if entries.is_empty() { 1 } else { entries.len() };
    let mut h1: u64 = 0xcbf2_9ce4_8422_2325 ^ (len as u64);
    let mut h2: u64 = 0x8422_2325_cbf2_9ce4 ^ (len as u64);
    if entries.is_empty() {
        let (a, b, l) = str_sig(empty_lbl);
        h1 = h1.wrapping_mul(0x0100_0000_01b3) ^ a ^ (l as u64);
        h2 = h2.wrapping_mul(0x0000_0100_0000_01b3) ^ b;
    } else {
        for entry in entries {
            let (a, b, l) = str_sig(&entry.label);
            h1 = h1.wrapping_mul(0x0100_0000_01b3) ^ a ^ (l as u64);
            h2 = h2.wrapping_mul(0x0000_0100_0000_01b3) ^ b;
        }
    }
    let labels_sig = (h1, h2, len);
    if let Some(hit) = with_menu_layout_cache(ui.ctx(), |cache, ep, ppp| {
        let key = SubmenuWidthCacheKey {
            ppp_bits: ppp,
            epoch: ep,
            font_size_bits,
            font_fam,
            mode: 2,
            labels_sig,
        };
        cache.submenu_widths.get(&key).copied()
    }) {
        return hit.min(side_cap);
    }

    let color = ui.visuals().widgets.inactive.text_color();
    let mut max_label_w = 0.0_f32;
    ui.fonts_mut(|f| {
        if entries.is_empty() {
            max_label_w = f
                .layout_no_wrap(empty_lbl.to_owned(), font_id.clone(), color)
                .size()
                .x;
        } else {
            for entry in entries {
                let w = f
                    .layout_no_wrap(entry.label.clone(), font_id.clone(), color)
                    .size()
                    .x;
                if w > max_label_w {
                    max_label_w = w;
                }
            }
        }
    });
    let width = (MENU_TEXT_LEFT + max_label_w + MENU_RIGHT_PAD * 2.0)
        .ceil()
        .clamp(320.0, RECENT_MAX_INNER_W);
    with_menu_layout_cache(ui.ctx(), |cache, ep, ppp| {
        if cache.submenu_widths.len() >= 256 {
            cache.submenu_widths.clear();
        }
        let key = SubmenuWidthCacheKey {
            ppp_bits: ppp,
            epoch: ep,
            font_size_bits,
            font_fam,
            mode: 2,
            labels_sig,
        };
        cache.submenu_widths.insert(key, width);
        #[cfg(test)]
        {
            cache.misses += 1;
        }
    });
    width.min(side_cap)
}

#[cfg(test)]
pub(crate) fn menu_cache_misses(ctx: &egui::Context) -> usize {
    with_menu_layout_cache(ctx, |cache, _, _| cache.misses)
}

#[derive(Clone, Copy)]
enum RecentMenuKind {
    Subtitle,
    Video,
    Timecodes,
    Keyframes,
    Audio,
}

fn render_recent_entries_list(
    ui: &mut Ui,
    catalog: &Catalog,
    kind: RecentMenuKind,
    entries: &[crate::file_menu_state::RecentMenuEntry],
    empty_lbl: &str,
    width: f32,
) -> Option<(RecentMenuKind, PathBuf, bool)> {
    let mut clicked = None;
    ui.set_min_width(width);
    ui.set_max_width(width);
    ui.spacing_mut().item_spacing.y = 1.0;
    if entries.is_empty() {
        let _ = styled_menu_item_w(ui, None, None, empty_lbl, "", false, width);
    } else {
        for entry in entries {
            let response = styled_menu_item_middle_elided_w(
                ui,
                None,
                None,
                &entry.label,
                "",
                entry.exists,
                width,
            );
            let response = if entry.exists {
                response.on_hover_text(entry.path.to_string_lossy().as_ref())
            } else {
                response.on_hover_ui(|ui| {
                    ui.label(entry.path.to_string_lossy().as_ref());
                    ui.label(catalog.get("menu-file-recent-unavailable-hint").unwrap_or(
                        "Not available at the saved path. Use Open to choose the new location.",
                    ));
                })
            };
            if response.clicked() {
                clicked = Some((kind, entry.path.clone(), entry.exists));
                ui.close();
            }
        }
    }
    clicked
}

fn grid_ctx_min_inner_w(ui: &Ui, catalog: &Catalog) -> f32 {
    let font_id = TextStyle::Button.resolve(ui.style());
    let (font_size_bits, font_fam) = font_sig(&font_id);
    let split_after = catalog
        .get("grid-ctx-split-after")
        .unwrap_or("Split lines after current frame");
    let split_before = catalog
        .get("grid-ctx-split-before")
        .unwrap_or("Split lines before current frame");
    let paste_over = catalog
        .get("grid-ctx-paste-over")
        .unwrap_or("Paste Lines Over...");
    let cont_start = catalog
        .get("grid-ctx-cont-start")
        .unwrap_or("Make times continuous (change start)");
    let cont_end = catalog
        .get("grid-ctx-cont-end")
        .unwrap_or("Make times continuous (change end)");
    let rows: [(&str, &str); 5] = [
        (split_after, "Ctrl+Shift+D"),
        (split_before, "Ctrl+D"),
        (paste_over, "Ctrl+Shift+V"),
        (cont_start, ""),
        (cont_end, ""),
    ];
    let mut h1: u64 = 0xcbf2_9ce4_8422_2325;
    let mut h2: u64 = 0x8422_2325_cbf2_9ce4;
    for &(lbl, sc) in &rows {
        let (a, b, len) = str_sig(lbl);
        h1 = h1.wrapping_mul(0x0100_0000_01b3) ^ a ^ (len as u64);
        h2 = h2.wrapping_mul(0x0000_0100_0000_01b3) ^ b;
        let (sa, sb, slen) = str_sig(sc);
        h1 = h1.wrapping_mul(0x0100_0000_01b3) ^ sa ^ (slen as u64);
        h2 = h2.wrapping_mul(0x0000_0100_0000_01b3) ^ sb;
    }
    let labels_sig = (h1, h2, rows.len());
    if let Some(hit) = with_menu_layout_cache(ui.ctx(), |cache, ep, ppp| {
        let key = SubmenuWidthCacheKey {
            ppp_bits: ppp,
            epoch: ep,
            font_size_bits,
            font_fam,
            mode: 3,
            labels_sig,
        };
        cache.submenu_widths.get(&key).copied()
    }) {
        return hit;
    }

    let color = ui.visuals().widgets.inactive.text_color();
    let mut min_w = 0.0_f32;
    ui.fonts_mut(|f| {
        for &(lbl, sc) in &rows {
            let lw = f
                .layout_no_wrap(lbl.to_owned(), font_id.clone(), color)
                .size()
                .x;
            let trailing = if sc.is_empty() {
                0.0
            } else {
                12.0 + f
                    .layout_no_wrap(sc.to_owned(), font_id.clone(), color)
                    .size()
                    .x
            };
            min_w = min_w.max(35.0 + lw + trailing + 8.0);
        }
    });
    let width = min_w.ceil();
    with_menu_layout_cache(ui.ctx(), |cache, ep, ppp| {
        if cache.submenu_widths.len() >= 256 {
            cache.submenu_widths.clear();
        }
        let key = SubmenuWidthCacheKey {
            ppp_bits: ppp,
            epoch: ep,
            font_size_bits,
            font_fam,
            mode: 3,
            labels_sig,
        };
        cache.submenu_widths.insert(key, width);
        #[cfg(test)]
        {
            cache.misses += 1;
        }
    });
    width
}

/// Measures the exact minimum inner width needed for an arbitrary list of `(label, shortcut,
/// is_submenu)` menu rows so neither dynamic Undo/Redo labels nor VI submenu labels truncate
/// with ellipsis, cached in `MENU_LAYOUT_CACHE` for zero allocations on steady-state frames.
fn measure_menu_rows_inner_w(ui: &Ui, rows: &[(&str, &str, bool)], min_w: f32, max_w: f32) -> f32 {
    let font_id = TextStyle::Button.resolve(ui.style());
    let (font_size_bits, font_fam) = font_sig(&font_id);
    let mut h1: u64 = 0xcbf2_9ce4_8422_2325;
    let mut h2: u64 = 0x8422_2325_cbf2_9ce4;
    for &(lbl, sc, is_sub) in rows {
        let (a, b, len) = str_sig(lbl);
        h1 = h1.wrapping_mul(0x0100_0000_01b3) ^ a ^ (len as u64);
        h2 = h2.wrapping_mul(0x0000_0100_0000_01b3) ^ b;
        let (sa, sb, slen) = str_sig(sc);
        h1 = h1.wrapping_mul(0x0100_0000_01b3) ^ sa ^ (slen as u64) ^ u64::from(is_sub);
        h2 = h2.wrapping_mul(0x0000_0100_0000_01b3) ^ sb;
    }
    let labels_sig = (h1, h2, rows.len());
    let measured = if let Some(hit) = with_menu_layout_cache(ui.ctx(), |cache, ep, ppp| {
        let key = SubmenuWidthCacheKey {
            ppp_bits: ppp,
            epoch: ep,
            font_size_bits,
            font_fam,
            mode: 4,
            labels_sig,
        };
        cache.submenu_widths.get(&key).copied()
    }) {
        hit
    } else {
        let color = ui.visuals().widgets.inactive.text_color();
        let mut need = 0.0_f32;
        ui.fonts_mut(|f| {
            for &(lbl, sc, is_sub) in rows {
                let lw = f
                    .layout_no_wrap(lbl.to_owned(), font_id.clone(), color)
                    .size()
                    .x;
                let trailing_w = if !sc.is_empty() {
                    f.layout_no_wrap(sc.to_owned(), font_id.clone(), color)
                        .size()
                        .x
                } else if is_sub {
                    12.0
                } else {
                    0.0
                };
                let trailing_gap = if trailing_w > 0.0 {
                    MENU_SHORTCUT_GAP
                } else {
                    MENU_RIGHT_PAD
                };
                need = need
                    .max(MENU_TEXT_LEFT + lw + trailing_gap + trailing_w + MENU_RIGHT_PAD + 2.0);
            }
        });
        let w = need.ceil();
        with_menu_layout_cache(ui.ctx(), |cache, ep, ppp| {
            if cache.submenu_widths.len() >= 256 {
                cache.submenu_widths.clear();
            }
            let key = SubmenuWidthCacheKey {
                ppp_bits: ppp,
                epoch: ep,
                font_size_bits,
                font_fam,
                mode: 4,
                labels_sig,
            };
            cache.submenu_widths.insert(key, w);
            #[cfg(test)]
            {
                cache.misses += 1;
            }
        });
        w
    };
    measured.max(min_w).min(max_w.max(min_w))
}

impl AppShell {
    #[inline]
    fn dropdown_w_from_grid_min(&self, ui: &Ui, grid_min_w: f32) -> f32 {
        let popup_margin_h =
            f32::from(ui.style().spacing.menu_margin.left + ui.style().spacing.menu_margin.right);
        let file_btn_left = self.menu_bar_btn_rects[0].map_or(4.0, |r| r.left());
        let auto_mid_x = self.menu_bar_btn_rects[6].map_or(file_btn_left + 250.0, |r| r.center().x);
        let file_w = (auto_mid_x - file_btn_left).max(210.0);
        (file_w - popup_margin_h).max(grid_min_w).max(180.0)
    }

    /// Returns the exact inner width of the `File` dropdown popup (shared with the Grid context
    /// menu in `W18-UI-13` so right-click menus match the top `File` menu width while never
    /// clipping `"Split lines after current frame"` + `"Ctrl+Shift+D"`).
    #[cfg(test)]
    #[must_use]
    pub(crate) fn file_dropdown_inner_w(&self, ui: &Ui) -> f32 {
        let grid_min_w = grid_ctx_min_inner_w(ui, &self.catalog);
        self.dropdown_w_from_grid_min(ui, grid_min_w)
    }

    #[allow(clippy::too_many_lines)]
    pub(crate) fn show_menu_bar(
        &mut self,
        ui: &mut Ui,
        theme_rev: u64,
        menu_h: f32,
        ppp: f32,
        second_sub: Option<&SecondSubController>,
    ) {
        let ppp_bits = ppp.to_bits();
        self.cached_menu_labels.sync(&self.catalog);
        self.cached_menu_labels
            .sync_file_shortcuts(self.catalog.locale(), &self.commands);
        let epoch = self
            .cached_menu_labels
            .ensure_galleys(ui, theme_rev, menu_h, ppp_bits);
        let grid_min_w =
            self.cached_menu_labels
                .ensure_grid_ctx_min_w(ui, &self.catalog, epoch, ppp_bits);
        let precomputed_file_inner_w = self.dropdown_w_from_grid_min(ui, grid_min_w);
        self.cached_file_dropdown_inner_w = precomputed_file_inner_w;
        self.automation_menu_opened_this_frame = false;

        ui.allocate_ui_with_layout(
            Vec2::new(ui.available_width(), menu_h),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                // W18-UI-01 / W18-UI-06: Tier 0 recessed well sandwiched between Caption Bar & Toolbar.
                let bar_rect = ui_theme::snap_rect_px(ui.max_rect(), ppp);
                let menu_pal = Arc::clone(&self.cached_palette);
                self.chrome_shapes_buf.clear();
                self.chrome_shapes_buf.push(egui::Shape::rect_filled(
                    bar_rect,
                    CornerRadius::ZERO,
                    ui_theme::rgba(menu_pal.well_bg),
                ));
                ui_theme::push_cyber_elevation_edges_ppp(
                    &mut self.chrome_shapes_buf,
                    bar_rect,
                    ppp,
                    &menu_pal,
                    0,
                    0.0,
                );
                ui.painter().extend(self.chrome_shapes_buf.drain(..));
                // Match Aegisub 3.5.1 menu bar spacing inside exact `(2/3)*H` height.
                // Slight leading inset (`W17b-02`) aligns "File" start with Toolbar Icon 1 below.
                ui.spacing_mut().item_spacing = Vec2::new(10.0, 0.0);
                ui.spacing_mut().button_padding = Vec2::new(6.0, 0.0);
                ui.spacing_mut().interact_size.y = menu_h;
                ui.add_space(3.0);
                // W22 K1: a top menu opens below the bar and scrolls inside the client area.
                // W22 D2: measured from the lowest menu title (last frame) and one point plus one
                // pixel short of the bottom: egui places the popup below its title only when it
                // fits the window there, and a popup that missed it by a rounding fraction went
                // beside its title, over the menu bar row.
                let titles_bottom = self
                    .menu_bar_btn_rects
                    .iter()
                    .flatten()
                    .fold(bar_rect.bottom(), |b, r| b.max(r.bottom()));
                let top_menu_space = ui_theme::modal::client_rect(ui.ctx()).bottom()
                    - titles_bottom
                    - (1.0 + 1.0 / ppp);
                egui::MenuBar::new().ui(ui, |ui| {
            let mut cmd_to_run: Option<&'static str> = None;
            let mut sort_second_clicked = false;
            let mut chosen_auto_macro: Option<String> = None;
            let mut auto_menu_open = false;
            let mut recent_host_menu_open = false;
            let mut recent_submenu_open = false;
            let mut recent_clicked: Option<(RecentMenuKind, PathBuf, bool)> = None;
            let mut next_help: Option<HelpTopic> = None;
            let btn_rects = self.menu_bar_btn_rects;
            let file_btn_left = btn_rects[0].map_or(4.0, |r| r.left());
            let auto_mid_x = btn_rects[6].map_or(file_btn_left + 250.0, |r| r.center().x);
            let file_inner_w = precomputed_file_inner_w;
            let help_right_x = btn_rects[8].map_or(file_btn_left + 290.0, |r| r.right());
            let edit_box_comment_right_x = self.editbox.comment_label_right_x.unwrap_or(help_right_x);
            let edit_inner_w = file_inner_w;
            let sub_inner_w = file_inner_w;
            let timing_inner_w = file_inner_w;
            let video_inner_w = file_inner_w;
            let audio_inner_w = file_inner_w;
            let auto_inner_w = file_inner_w;
            let view_inner_w = file_inner_w;
            let help_inner_w = file_inner_w;

            // 1. FILE MENU (Exact 14 items matching FILE-MENU-SPEC)
            self.menu_bar_btn_rects[0] = Some(
                ui.menu_button(self.cached_menu_labels.title(0), |ui| {
                    let pal = Arc::clone(&self.cached_palette);
                    wrap_top_menu_popup(ui, &pal, top_menu_space, |ui| {
                    recent_host_menu_open = true;
                    self.file_menu.ensure_recent_session_probe(ui.ctx());
                    ui.set_min_width(file_inner_w);
                    ui.set_max_width(file_inner_w);
                    ui.spacing_mut().item_spacing.y = 1.0;
                    let tex_id = Some(self.file_menu.ensure_menu_icon_atlas(ui, theme_rev, &pal));
                    let can_open_from_video = self.can_open_subtitles_from_video();
                    let can_save = self.can_save_subtitles();

                    let sc_new = self.cached_menu_labels.file_shortcut(0);
                    let lbl_new = self.catalog.get("menu-file-new").unwrap_or("New Subtitles");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::NewSubtitles),
                        lbl_new,
                        sc_new,
                        true,
                        file_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("subtitle/new");
                        ui.close();
                    }

                    let sc_open = self.cached_menu_labels.file_shortcut(1);
                    let lbl_open = self
                        .catalog
                        .get("menu-file-open")
                        .unwrap_or("Open Subtitles...");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::OpenSubtitles),
                        lbl_open,
                        sc_open,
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

                    let sc_save = self.cached_menu_labels.file_shortcut(2);
                    let lbl_save = self.catalog.get("menu-file-save").unwrap_or("Save Subtitles");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::SaveSubtitles),
                        lbl_save,
                        sc_save,
                        can_save,
                        file_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("subtitle/save");
                        ui.close();
                    }

                    let sc_save_as = self.cached_menu_labels.file_shortcut(3);
                    let lbl_save_as = self
                        .catalog
                        .get("menu-file-save-as")
                        .unwrap_or("Save Subtitles as...");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::SaveSubtitlesAs),
                        lbl_save_as,
                        sc_save_as,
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
                    styled_submenu_button_impl(
                        ui,
                        &pal,
                        tex_id,
                        None,
                        lbl_recent,
                        true,
                        Some(file_inner_w),
                        SideMenu::FitSide,
                        |ui| {
                            recent_submenu_open = true;
                            let def_right_x = self
                                .default_video_pane_right_x
                                .unwrap_or(auto_mid_x + 220.0);
                            let recent_w = flush_submenu_inner_w(ui, def_right_x, 180.0);
                            let empty_lbl = self
                                .catalog
                                .get("menu-file-recent-empty")
                                .unwrap_or("(No recent files)");
                            if let Some(hit) = self.file_menu.with_recent_kind(0, |entries| {
                                render_recent_entries_list(
                                    ui,
                                    &self.catalog,
                                    RecentMenuKind::Subtitle,
                                    entries,
                                    empty_lbl,
                                    recent_w,
                                )
                            }) {
                                recent_clicked = Some(hit);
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

                    let sc_exit = self.cached_menu_labels.file_shortcut(4);
                    let lbl_exit = self.catalog.get("menu-file-exit").unwrap_or("Exit");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        None,
                        lbl_exit,
                        sc_exit,
                        true,
                        file_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("app/exit");
                        ui.close();
                    }
                    });
                })
                .response
                .rect,
            );

            // 2. EDIT MENU (Exact 5 groups)
            self.menu_bar_btn_rects[1] = Some(
                ui.menu_button(self.cached_menu_labels.title(1), |ui| {
                    let pal = Arc::clone(&self.cached_palette);
                    wrap_top_menu_popup(ui, &pal, top_menu_space, |ui| {
                    ui.spacing_mut().item_spacing.y = 1.0;
                    let tex_id = Some(self.file_menu.ensure_menu_icon_atlas(ui, theme_rev, &pal));

                    // Group 1: Undo / Redo with dynamic localized description
                    let target_second = second_sub.is_some_and(|sec| {
                        sec.mode == SecondSubMode::Editable && sec.edit_target == EditTarget::Second
                    });
                    let (can_undo, undo_desc, can_redo, redo_desc) = if target_second
                        && let Some(sec) = second_sub
                    {
                        (
                            sec.doc.can_undo(),
                            sec.doc.undo_description(),
                            sec.doc.can_redo(),
                            sec.doc.redo_description(),
                        )
                    } else {
                        let c_undo = self.cross_doc_undo_desc.is_some() || self.doc.can_undo();
                        let u_desc = self
                            .cross_doc_undo_desc
                            .or_else(|| self.doc.undo_description());
                        let c_redo = self.cross_doc_redo_desc.is_some() || self.doc.can_redo();
                        let r_desc = self
                            .cross_doc_redo_desc
                            .or_else(|| self.doc.redo_description());
                        (c_undo, u_desc, c_redo, r_desc)
                    };
                    let mut undo_buf = String::new();
                    if let Some(desc) = undo_desc {
                        let loc = crate::undo_i18n::localize_undo_description(desc, &self.catalog);
                        if !self.catalog.format_into(
                            "menu-edit-undo-named",
                            &[("action", loc.as_ref())],
                            &mut undo_buf,
                        ) {
                            undo_buf = format!("Undo {loc}");
                        }
                    } else {
                        self.catalog
                            .get("menu-edit-nothing-undo")
                            .unwrap_or("Nothing to undo")
                            .clone_into(&mut undo_buf);
                    }
                    let mut redo_buf = String::new();
                    if let Some(desc) = redo_desc {
                        let loc = crate::undo_i18n::localize_undo_description(desc, &self.catalog);
                        if !self.catalog.format_into(
                            "menu-edit-redo-named",
                            &[("action", loc.as_ref())],
                            &mut redo_buf,
                        ) {
                            redo_buf = format!("Redo {loc}");
                        }
                    } else {
                        self.catalog
                            .get("menu-edit-nothing-redo")
                            .unwrap_or("Nothing to redo")
                            .clone_into(&mut redo_buf);
                    }
                    let find_lbl = self
                        .catalog
                        .get("menu-edit-find-next")
                        .unwrap_or("Find / Find Next");
                    let replace_lbl = self
                        .catalog
                        .get("menu-edit-find-replace")
                        .unwrap_or("Find and Replace...");
                    let norm_all_lbl = self
                        .catalog
                        .get("menu-edit-normalize-tones")
                        .unwrap_or("Normalize tone marks");
                    let norm_sel_lbl = self
                        .catalog
                        .get("menu-edit-normalize-tones-sel")
                        .unwrap_or("Normalize tone marks (selected lines)");
                    let sel_style_dlg_lbl = self
                        .catalog
                        .get("menu-sub-hlouis-select-dlg")
                        .unwrap_or("Select Lines by Style...");
                    let sel_style_quick_lbl = self
                        .catalog
                        .get("menu-sub-hlouis-select-quick")
                        .unwrap_or("Select Lines by Style (Quick)");
                    let clean_ws_lbl = self
                        .catalog
                        .get("menu-sub-hlouis-clean")
                        .unwrap_or("Clean Text & Punctuation...");
                    let auto_save_lbl = self
                        .catalog
                        .get("menu-file-auto-save")
                        .unwrap_or("Auto-Save on Close");

                    // W24 #L2: dynamically widen Edit menu only when dynamic Undo/Redo labels or
                    // localized VI items exceed `file_inner_w`, keeping default EN width flush.
                    let edit_w = if undo_desc.is_some()
                        || redo_desc.is_some()
                        || self.catalog.locale() == Locale::Vi
                    {
                        measure_menu_rows_inner_w(
                            ui,
                            &[
                                (undo_buf.as_str(), "Ctrl+Z", false),
                                (redo_buf.as_str(), "Ctrl+Y", false),
                                (find_lbl, "Ctrl+F / F3", false),
                                (replace_lbl, "Ctrl+H", false),
                                (norm_all_lbl, "", false),
                                (norm_sel_lbl, "", false),
                                (sel_style_dlg_lbl, "", false),
                                (sel_style_quick_lbl, "", false),
                                (clean_ws_lbl, "", false),
                                (auto_save_lbl, "", false),
                            ],
                            edit_inner_w,
                            460.0,
                        )
                    } else {
                        edit_inner_w
                    };
                    ui.set_min_width(edit_w);
                    ui.set_max_width(edit_w);

                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::Undo),
                        &undo_buf,
                        "Ctrl+Z",
                        can_undo,
                        edit_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("edit/undo");
                        ui.close();
                    }

                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::Redo),
                        &redo_buf,
                        "Ctrl+Y",
                        can_redo,
                        edit_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("edit/redo");
                        ui.close();
                    }

                    ui.separator();

                    // Group 2: Find / Find Next & Find and Replace...
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::Find),
                        find_lbl,
                        "Ctrl+F / F3",
                        true,
                        edit_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("edit/find_next");
                        ui.close();
                    }
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::FindReplace),
                        replace_lbl,
                        "Ctrl+H",
                        true,
                        edit_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("edit/find_replace");
                        ui.close();
                    }

                    ui.separator();

                    // Group 3: Tone Marks
                    let has_active_sel = if target_second {
                        second_sub.is_some_and(|s| !s.doc.selection().is_empty())
                    } else {
                        !self.doc.selection().is_empty() && !self.is_filtered_empty()
                    };
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::NormalizeToneMarks),
                        norm_all_lbl,
                        "",
                        target_second || !self.is_filtered_empty(),
                        edit_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("edit/normalize_tone_marks");
                        ui.close();
                    }
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::NormalizeToneMarksSelected),
                        norm_sel_lbl,
                        "",
                        has_active_sel,
                        edit_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("edit/normalize_tone_marks_selection");
                        ui.close();
                    }

                    ui.separator();

                    // Group 4: Select Lines by Style / Quick / Clean Text & Punctuation
                    let has_visible_active =
                        self.doc.active_line().is_some() && !self.is_filtered_empty();
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::SelectByStyle),
                        sel_style_dlg_lbl,
                        "",
                        true,
                        edit_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("hlouis/select_by_style_dialog");
                        ui.close();
                    }
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::SelectByStyleQuick),
                        sel_style_quick_lbl,
                        "",
                        has_visible_active,
                        edit_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("hlouis/select_by_style");
                        ui.close();
                    }
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::CleanWhitespace),
                        clean_ws_lbl,
                        "",
                        true,
                        edit_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("hlouis/clean_whitespace");
                        ui.close();
                    }

                    ui.separator();

                    // Group 5: Auto-Save on Close alone at bottom (iconless checkbox aligned at gutter)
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
                        &mut self.settings.general.save_on_close,
                        auto_save_lbl,
                        true,
                        Some(edit_w),
                    );
                    let _ = as_resp.on_hover_text(auto_save_tip);
                    if as_changed {
                        ui.close();
                    }
                    });
                })
                .response
                .rect,
            );

            // 3. SUBTITLE MENU (Exact 3 groups; dynamically widens for VI items if needed)
            self.menu_bar_btn_rects[2] = Some(
                ui.menu_button(self.cached_menu_labels.title(2), |ui| {
                    let pal = Arc::clone(&self.cached_palette);
                    wrap_top_menu_popup(ui, &pal, top_menu_space, |ui| {
                    ui.spacing_mut().item_spacing.y = 1.0;
                    let tex_id = Some(self.file_menu.ensure_menu_icon_atlas(ui, theme_rev, &pal));
                    let can_open_from_video = self.can_open_subtitles_from_video();
                    let can_trans_asst = self.can_open_translation_assistant();
                    let has_visible_rows = !self.is_filtered_empty();
                    let has_visible_sel = !self.doc.selection().is_empty() && has_visible_rows;

                    let styles_mgr_lbl = self
                        .catalog
                        .get("menu-sub-styles-manager")
                        .unwrap_or("Styles Manager...");
                    let styling_asst_lbl = self
                        .catalog
                        .get("menu-sub-styling-assistant")
                        .unwrap_or("Styling Assistant...");
                    let trans_asst_lbl = self
                        .catalog
                        .get("menu-sub-translation-assistant")
                        .unwrap_or("Translation Assistant...");
                    let res_lbl = self
                        .catalog
                        .get("menu-sub-resample")
                        .unwrap_or("Resample Resolution...");
                    let split_kara_lbl = self
                        .catalog
                        .get("menu-sub-split-karaoke")
                        .unwrap_or("Split Lines (by karaoke)");
                    let sort_all_lbl = self
                        .catalog
                        .get("menu-sub-sort-all")
                        .unwrap_or("Sort All Lines");
                    let sort_sel_lbl = self
                        .catalog
                        .get("menu-sub-sort-selected")
                        .unwrap_or("Sort Selected Lines");
                    let select_all_lbl = self
                        .catalog
                        .get("menu-sub-select-all")
                        .unwrap_or("Select All");
                    let select_vis_lbl = self
                        .catalog
                        .get("menu-sub-select-visible")
                        .unwrap_or("Select Visible");
                    let select_lines_lbl = self
                        .catalog
                        .get("menu-sub-select-lines")
                        .unwrap_or("Select Lines...");
                    let sec_open_lbl = self
                        .catalog
                        .get("menu-sub-second-open-full")
                        .unwrap_or("Open Second Subtitles...");
                    let sec_vid_lbl = self
                        .catalog
                        .get("menu-sub-second-open-video-full")
                        .unwrap_or("Open Second Subtitles from Video...");
                    let save_sec_lbl = self
                        .catalog
                        .get("menu-sub-second-save-full")
                        .unwrap_or("Save Second Subtitles");
                    let sec_mode_lbl = self
                        .catalog
                        .get("menu-sub-second-mode-full")
                        .unwrap_or("Mode Second Subtitles");
                    let sec_arrange_lbl = self
                        .catalog
                        .get("menu-sub-arrange-lines")
                        .unwrap_or("Arrange Lines...");
                    let sec_tools_lbl = self
                        .catalog
                        .get("menu-sub-second-tools")
                        .unwrap_or("Second Subtitles Tools");
                    let sec_close_lbl = self
                        .catalog
                        .get("menu-sub-second-close-full")
                        .unwrap_or("Close Second Subtitles");

                    let sub_w = if self.catalog.locale() == Locale::Vi {
                        measure_menu_rows_inner_w(
                            ui,
                            &[
                                (styles_mgr_lbl, "", false),
                                (styling_asst_lbl, "", false),
                                (trans_asst_lbl, "", false),
                                (res_lbl, "", false),
                                (split_kara_lbl, "", false),
                                (sort_all_lbl, "", true),
                                (sort_sel_lbl, "", true),
                                (select_all_lbl, "Ctrl+A", false),
                                (select_vis_lbl, "", false),
                                (select_lines_lbl, "", false),
                                (sec_open_lbl, "", false),
                                (sec_vid_lbl, "", false),
                                (save_sec_lbl, "", false),
                                (sec_mode_lbl, "", true),
                                (sec_arrange_lbl, "", false),
                                (sec_tools_lbl, "", true),
                                (sec_close_lbl, "", false),
                            ],
                            sub_inner_w,
                            440.0,
                        )
                    } else {
                        sub_inner_w
                    };
                    ui.set_min_width(sub_w);
                    ui.set_max_width(sub_w);

                    // Group 1: Styles Manager, Styling Assistant, Translation Assistant, Resample Resolution
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::StylesManager),
                        styles_mgr_lbl,
                        "",
                        true,
                        sub_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("tool/styles_manager");
                        ui.close();
                    }
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::StylingAssistant),
                        styling_asst_lbl,
                        "",
                        has_visible_rows,
                        sub_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("tool/styling_assistant");
                        ui.close();
                    }
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::TranslationAssistant),
                        trans_asst_lbl,
                        "",
                        can_trans_asst,
                        sub_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("tool/translation_assistant");
                        ui.close();
                    }
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::ResampleResolution),
                        res_lbl,
                        "",
                        true,
                        sub_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("tool/resample");
                        ui.close();
                    }

                    ui.separator();

                    // Group 2: Split Lines (by karaoke), Sort All Lines >, Sort Selected Lines >, Select All
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::SplitKaraoke),
                        split_kara_lbl,
                        "",
                        has_visible_sel,
                        sub_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("edit/line/split/by_karaoke");
                        ui.close();
                    }

                    styled_submenu_button_w(
                        ui,
                        &pal,
                        tex_id,
                        Some(MenuIcon::SortAllLines),
                        sort_all_lbl,
                        true,
                        Some(sub_w),
                        |ui| {
                            let items = [
                                ("menu-sort-start", "Start Time", "subtitle/sort/start"),
                                ("menu-sort-end", "End Time", "subtitle/sort/end"),
                                ("menu-sort-style", "Style Name", "subtitle/sort/style"),
                                ("menu-sort-actor", "Actor Name", "subtitle/sort/actor"),
                                ("menu-sort-effect", "Effect", "subtitle/sort/effect"),
                                ("menu-sort-layer", "Layer", "subtitle/sort/layer"),
                            ];
                            let labels: [&str; 6] =
                                std::array::from_fn(|i| self.catalog.get(items[i].0).unwrap_or(items[i].1));
                            let inner_sub_w = tight_submenu_inner_w(ui, &labels, false);
                            ui.set_min_width(inner_sub_w);
                            ui.set_max_width(inner_sub_w);
                            ui.spacing_mut().item_spacing.y = 1.0;
                            for (i, &(_, _, cmd)) in items.iter().enumerate() {
                                if styled_menu_item_w(ui, tex_id, None, labels[i], "", true, inner_sub_w)
                                    .clicked()
                                {
                                    cmd_to_run = Some(cmd);
                                    ui.close();
                                }
                            }
                        },
                    );

                    styled_submenu_button_w(
                        ui,
                        &pal,
                        tex_id,
                        None,
                        sort_sel_lbl,
                        has_visible_sel,
                        Some(sub_w),
                        |ui| {
                            let items = [
                                ("menu-sort-start", "Start Time", "subtitle/sort/selected/start"),
                                ("menu-sort-end", "End Time", "subtitle/sort/selected/end"),
                                ("menu-sort-style", "Style Name", "subtitle/sort/selected/style"),
                                ("menu-sort-actor", "Actor Name", "subtitle/sort/selected/actor"),
                                ("menu-sort-effect", "Effect", "subtitle/sort/selected/effect"),
                                ("menu-sort-layer", "Layer", "subtitle/sort/selected/layer"),
                            ];
                            let labels: [&str; 6] =
                                std::array::from_fn(|i| self.catalog.get(items[i].0).unwrap_or(items[i].1));
                            let inner_sub_w = tight_submenu_inner_w(ui, &labels, false);
                            ui.set_min_width(inner_sub_w);
                            ui.set_max_width(inner_sub_w);
                            ui.spacing_mut().item_spacing.y = 1.0;
                            for (i, &(_, _, cmd)) in items.iter().enumerate() {
                                if styled_menu_item_w(ui, tex_id, None, labels[i], "", true, inner_sub_w)
                                    .clicked()
                                {
                                    cmd_to_run = Some(cmd);
                                    ui.close();
                                }
                            }
                        },
                    );

                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::SelectAll),
                        select_all_lbl,
                        "Ctrl+A",
                        true,
                        sub_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("subtitle/select/all");
                        ui.close();
                    }

                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        None,
                        select_vis_lbl,
                        "",
                        true,
                        sub_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("subtitle/select/visible");
                        ui.close();
                    }

                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::SelectLines),
                        select_lines_lbl,
                        "",
                        true,
                        sub_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("tool/line/select");
                        ui.close();
                    }

                    ui.separator();

                    // Group 3: Flattened Second Subtitles items
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::SecondSubOpen),
                        sec_open_lbl,
                        "",
                        true,
                        sub_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("subtitle/second/open");
                        ui.close();
                    }

                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        None,
                        sec_vid_lbl,
                        "",
                        can_open_from_video,
                        sub_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("subtitle/second/open_video");
                        ui.close();
                    }

                    let sec_open = self.second_sub_ui.open;
                    let sec_editable = sec_open && self.second_sub_ui.editable;

                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::SecondSubSave),
                        save_sec_lbl,
                        "",
                        sec_editable,
                        sub_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("subtitle/second/save");
                        ui.close();
                    }

                    styled_submenu_button_w(
                        ui,
                        &pal,
                        tex_id,
                        Some(MenuIcon::SecondSubMode),
                        sec_mode_lbl,
                        true,
                        Some(sub_w),
                        |ui| {
                            let second_ref_lbl = self
                                .catalog
                                .get("menu-sub-second-ref")
                                .unwrap_or("Reference only");
                            let edit_lbl = self
                                .catalog
                                .get("menu-sub-second-edit")
                                .unwrap_or("Editable");
                            let inner_sub_w =
                                tight_submenu_inner_w(ui, &[second_ref_lbl, edit_lbl], true);
                            ui.set_min_width(inner_sub_w);
                            ui.set_max_width(inner_sub_w);
                            ui.spacing_mut().item_spacing.y = 1.0;
                            let mut ref_checked = !self.second_sub_ui.editable;
                            if styled_menu_checkbox_w(
                                ui,
                                tex_id,
                                None,
                                &mut ref_checked,
                                second_ref_lbl,
                                true,
                                Some(inner_sub_w),
                            )
                            .0
                            {
                                cmd_to_run = Some("subtitle/second/mode_reference");
                                ui.close();
                            }
                            let mut edit_checked = self.second_sub_ui.editable;
                            if styled_menu_checkbox_w(
                                ui,
                                tex_id,
                                None,
                                &mut edit_checked,
                                edit_lbl,
                                true,
                                Some(inner_sub_w),
                            )
                            .0
                            {
                                cmd_to_run = Some("subtitle/second/mode_editable");
                                ui.close();
                            }
                        },
                    );

                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::ArrangeLines),
                        sec_arrange_lbl,
                        "",
                        sec_editable,
                        sub_w,
                    )
                    .clicked()
                    {
                        sort_second_clicked = true;
                        cmd_to_run = Some("subtitle/sort/dialog");
                        ui.close();
                    }

                    styled_submenu_button_impl(
                        ui,
                        &pal,
                        tex_id,
                        Some(MenuIcon::SecondSubTools),
                        sec_tools_lbl,
                        true,
                        Some(sub_w),
                        SideMenu::FitSide,
                        |ui| {
                            let copy_txt_lbl = self
                                .catalog
                                .get("menu-sub-second-copy-text")
                                .unwrap_or("Copy Text from Second Subtitles");
                            let use_sec_t_lbl = self
                                .catalog
                                .get("menu-sub-second-use-second-timing")
                                .unwrap_or("Apply Second Timing to Main");
                            let use_main_t_lbl = self
                                .catalog
                                .get("menu-sub-second-use-main-timing")
                                .unwrap_or("Apply Main Timing to Second");
                            let show_col_lbl = self
                                .catalog
                                .get("menu-sub-second-show-col")
                                .unwrap_or("Show Second Column in Grid");
                            let preview_sec_lbl = self
                                .catalog
                                .get("menu-sub-second-preview-video")
                                .unwrap_or("Preview Second Subtitles on Video");
                            let def_right_x =
                                self.default_video_pane_right_x.unwrap_or(help_right_x + 180.0);
                            let base_w = flush_submenu_inner_w(ui, def_right_x, 220.0);
                            let tools_w = if self.catalog.locale() == Locale::Vi {
                                measure_menu_rows_inner_w(
                                    ui,
                                    &[
                                        (copy_txt_lbl, "Alt+Shift+1", false),
                                        (use_sec_t_lbl, "Alt+Shift+2", false),
                                        (use_main_t_lbl, "Alt+Shift+3", false),
                                        (show_col_lbl, "", false),
                                        (preview_sec_lbl, "", false),
                                    ],
                                    base_w,
                                    500.0,
                                )
                            } else {
                                base_w
                            };
                            ui.set_min_width(tools_w);
                            ui.set_max_width(tools_w);
                            ui.spacing_mut().item_spacing.y = 1.0;

                            if styled_menu_item_w(
                                ui,
                                tex_id,
                                Some(MenuIcon::SecondSubCopyText),
                                copy_txt_lbl,
                                "Alt+Shift+1",
                                sec_open && has_visible_rows,
                                tools_w,
                            )
                            .clicked()
                            {
                                cmd_to_run = Some("subtitle/second/copy_text");
                                ui.close();
                            }

                            if styled_menu_item_w(
                                ui,
                                tex_id,
                                Some(MenuIcon::SecondSubApplyTimingToMain),
                                use_sec_t_lbl,
                                "Alt+Shift+2",
                                sec_open && has_visible_rows,
                                tools_w,
                            )
                            .clicked()
                            {
                                cmd_to_run = Some("subtitle/second/use_second_timing");
                                ui.close();
                            }

                            if styled_menu_item_w(
                                ui,
                                tex_id,
                                Some(MenuIcon::SecondSubApplyMainToSecond),
                                use_main_t_lbl,
                                "Alt+Shift+3",
                                sec_editable && has_visible_rows,
                                tools_w,
                            )
                            .clicked()
                            {
                                cmd_to_run = Some("subtitle/second/use_main_timing");
                                ui.close();
                            }

                            ui.separator();

                            let mut show_col_chk = self.grid.model.columns.second;
                            if styled_menu_checkbox_w(
                                ui,
                                tex_id,
                                None,
                                &mut show_col_chk,
                                show_col_lbl,
                                true,
                                Some(tools_w),
                            )
                            .0
                            {
                                cmd_to_run = Some("subtitle/second/toggle_column");
                                ui.close();
                            }

                            let mut preview_sec_chk = self.video.show_second_sub_on_video;
                            if styled_menu_checkbox_w(
                                ui,
                                tex_id,
                                None,
                                &mut preview_sec_chk,
                                preview_sec_lbl,
                                sec_editable,
                                Some(tools_w),
                            )
                            .0
                            {
                                cmd_to_run = Some("subtitle/second/toggle_video_target");
                                ui.close();
                            }
                        },
                    );

                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        None,
                        sec_close_lbl,
                        "",
                        self.second_sub_ui.open,
                        sub_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("subtitle/second/close");
                        ui.close();
                    }
                    });
                })
                .response
                .rect,
            );

            // 4. TIMING MENU (Equal width to File/Edit/Subtitle; W11 redesigned 3 groups + Cyber-HUD icons)
            self.menu_bar_btn_rects[3] = Some(
                ui.menu_button(self.cached_menu_labels.title(3), |ui| {
                    let pal = Arc::clone(&self.cached_palette);
                    wrap_top_menu_popup(ui, &pal, top_menu_space, |ui| {
                    ui.set_min_width(timing_inner_w);
                    ui.set_max_width(timing_inner_w);
                    ui.spacing_mut().item_spacing.y = 1.0;
                    let tex_id = Some(self.file_menu.ensure_menu_icon_atlas(ui, theme_rev, &pal));
                    let has_video = self.has_loaded_video() || self.playback.is_some();
                    let has_active = self.doc.active_line().is_some();
                    let has_keyframes = !self.loaded_keyframes.is_empty();
                    let can_snap_scene = has_active && (has_video || has_keyframes);
                    let has_selection = !self.doc.selection().is_empty();

                    // Group 1: Shift Times, Timing Post-Processor, Kanji Timer
                    let shift_lbl = self
                        .catalog
                        .get("menu-time-shift")
                        .unwrap_or("Shift Times...");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::ShiftTimes),
                        shift_lbl,
                        "Ctrl+I",
                        true,
                        timing_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("time/shift");
                        ui.close();
                    }
                    let tpp_lbl = self
                        .catalog
                        .get("menu-time-tpp")
                        .unwrap_or("Timing Post-Processor...");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::TimingPostProcessor),
                        tpp_lbl,
                        "",
                        true,
                        timing_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("tool/timing_processor");
                        ui.close();
                    }
                    let kanji_lbl = self
                        .catalog
                        .get("menu-time-kanji-timer")
                        .unwrap_or("Kanji Timer...");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::KanjiTimer),
                        kanji_lbl,
                        "",
                        true,
                        timing_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("tool/kanji_timer");
                        ui.close();
                    }

                    ui.separator();

                    // Group 2: Video/Keyframe timing snaps + Shift to Current Frame
                    let snap_start_lbl = self
                        .catalog
                        .get("menu-time-snap-start")
                        .unwrap_or("Snap Start to Video");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::SnapStartToVideo),
                        snap_start_lbl,
                        "Ctrl+3",
                        has_video && has_active,
                        timing_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("time/snap/start_video");
                        ui.close();
                    }
                    let snap_end_lbl = self
                        .catalog
                        .get("menu-time-snap-end")
                        .unwrap_or("Snap End to Video");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::SnapEndToVideo),
                        snap_end_lbl,
                        "Ctrl+4",
                        has_video && has_active,
                        timing_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("time/snap/end_video");
                        ui.close();
                    }
                    let snap_kf_lbl = self
                        .catalog
                        .get("menu-time-snap-scene")
                        .unwrap_or("Snap to Scene");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::SnapToScene),
                        snap_kf_lbl,
                        "Ctrl+5",
                        can_snap_scene,
                        timing_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("time/snap/scene");
                        ui.close();
                    }
                    let shift_cur_lbl = self
                        .catalog
                        .get("menu-time-shift-current-frame")
                        .unwrap_or("Shift to Current Frame");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::ShiftToCurrentFrame),
                        shift_cur_lbl,
                        "Ctrl+6",
                        has_video && has_active,
                        timing_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("time/frame/current");
                        ui.close();
                    }

                    ui.separator();

                    // Group 3: Make Times Continuous > (iconless, >= 1 selected) & Jump to Next Speech
                    let cont_lbl = self
                        .catalog
                        .get("menu-time-make-continuous")
                        .unwrap_or("Make Times Continuous");
                    styled_submenu_button_w(
                        ui,
                        &pal,
                        tex_id,
                        None,
                        cont_lbl,
                        has_selection,
                        Some(timing_inner_w),
                        |ui| {
                            let cont_start_lbl = self
                                .catalog
                                .get("menu-time-continuous-start")
                                .unwrap_or("Change Start");
                            let cont_end_lbl = self
                                .catalog
                                .get("menu-time-continuous-end")
                                .unwrap_or("Change End");
                            let sub_w =
                                tight_submenu_inner_w(ui, &[cont_start_lbl, cont_end_lbl], false);
                            ui.set_min_width(sub_w);
                            ui.set_max_width(sub_w);
                            ui.spacing_mut().item_spacing.y = 1.0;
                            if styled_menu_item_w(
                                ui,
                                tex_id,
                                None,
                                cont_start_lbl,
                                "",
                                true,
                                sub_w,
                            )
                            .clicked()
                            {
                                cmd_to_run = Some("time/continuous/start");
                                ui.close();
                            }
                            if styled_menu_item_w(
                                ui,
                                tex_id,
                                None,
                                cont_end_lbl,
                                "",
                                true,
                                sub_w,
                            )
                            .clicked()
                            {
                                cmd_to_run = Some("time/continuous/end");
                                ui.close();
                            }
                        },
                    );

                    let jump_lbl = self
                        .catalog
                        .get("menu-time-jump-speech")
                        .unwrap_or("Jump to Next Speech");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::JumpToNextSpeech),
                        jump_lbl,
                        "Ctrl+Alt+J",
                        true,
                        timing_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("timing/jump_to_next_speech");
                        ui.close();
                    }
                    });
                })
                .response
                .rect,
            );

            // 5. VIDEO MENU (6 groups, 21 top-level items, matching VIDEO-MENU-SPEC)
            self.menu_bar_btn_rects[4] = Some(
                ui.menu_button(self.cached_menu_labels.title(4), |ui| {
                    let pal = Arc::clone(&self.cached_palette);
                    wrap_top_menu_popup(ui, &pal, top_menu_space, |ui| {
                    recent_host_menu_open = true;
                    self.file_menu.ensure_recent_session_probe(ui.ctx());
                    ui.set_min_width(video_inner_w);
                    ui.set_max_width(video_inner_w);
                    ui.spacing_mut().item_spacing.y = 1.0;
                    let tex_id = Some(self.file_menu.ensure_menu_icon_atlas(ui, theme_rev, &pal));
                    let has_video = self.has_loaded_video() || self.playback.is_some();
                    let has_active = self.doc.active_line().is_some();
                    let empty_recent_lbl = self
                        .catalog
                        .get("menu-file-recent-empty")
                        .unwrap_or("(No recent files)");

                    // Group 1: Open Video, Close Video, Recent >, Use Dummy Video, Show Video Details, Video Track >
                    let vopen_lbl = self.catalog.get("menu-vid-open").unwrap_or("Open Video...");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::OpenVideo),
                        vopen_lbl,
                        "",
                        true,
                        video_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("video/open");
                        ui.close();
                    }
                    let vclose_lbl = self.catalog.get("menu-vid-close").unwrap_or("Close Video");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::CloseVideo),
                        vclose_lbl,
                        "",
                        has_video,
                        video_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("video/close");
                        ui.close();
                    }
                    let vrecent_lbl = self.catalog.get("menu-vid-recent").unwrap_or("Recent");
                    styled_submenu_button_impl(
                        ui,
                        &pal,
                        tex_id,
                        None,
                        vrecent_lbl,
                        true,
                        Some(video_inner_w),
                        SideMenu::FitSide,
                        |ui| {
                            recent_submenu_open = true;
                            if let Some(hit) = self.file_menu.with_recent_kind(1, |entries| {
                                let recent_w =
                                    recent_submenu_inner_w(ui, entries, empty_recent_lbl);
                                render_recent_entries_list(
                                    ui,
                                    &self.catalog,
                                    RecentMenuKind::Video,
                                    entries,
                                    empty_recent_lbl,
                                    recent_w,
                                )
                            }) {
                                recent_clicked = Some(hit);
                            }
                        },
                    );
                    let vdummy_lbl = self
                        .catalog
                        .get("menu-vid-dummy")
                        .unwrap_or("Use Dummy Video...");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::UseDummyVideo),
                        vdummy_lbl,
                        "",
                        true,
                        video_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("video/open/dummy");
                        ui.close();
                    }
                    let vdet_lbl = self
                        .catalog
                        .get("menu-vid-details")
                        .unwrap_or("Show Video Details");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::ShowVideoDetails),
                        vdet_lbl,
                        "",
                        has_video,
                        video_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("video/details");
                        ui.close();
                    }
                    let vtrack_menu_lbl = self
                        .catalog
                        .get("menu-vid-track")
                        .unwrap_or("Video Track");
                    styled_submenu_button_w(
                        ui,
                        &pal,
                        tex_id,
                        Some(MenuIcon::VideoTrack),
                        vtrack_menu_lbl,
                        self.video_tracks.len() > 1,
                        Some(video_inner_w),
                        |ui| {
                            let track_labels: Vec<&str> =
                                self.video_tracks.iter().map(|(_, l)| l.as_str()).collect();
                            let sub_w = tight_submenu_inner_w(ui, &track_labels, true);
                            ui.set_min_width(sub_w);
                            ui.set_max_width(sub_w);
                            ui.spacing_mut().item_spacing.y = 1.0;
                            for (idx, (stream_idx, label)) in self.video_tracks.iter().enumerate() {
                                let mut checked = self.active_video_track == Some(*stream_idx)
                                    || (self.active_video_track.is_none() && idx == 0);
                                if styled_menu_checkbox_w(
                                    ui,
                                    tex_id,
                                    None,
                                    &mut checked,
                                    label,
                                    true,
                                    Some(sub_w),
                                )
                                .0
                                {
                                    self.pending_video_track_select = Some(*stream_idx);
                                    ui.close();
                                }
                            }
                        },
                    );

                    ui.separator();

                    // Group 2: Jump to..., Jump Video to Start, Jump Video to End
                    let vjump_lbl = self.catalog.get("menu-vid-jump").unwrap_or("Jump to...");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::JumpTo),
                        vjump_lbl,
                        "Ctrl+G",
                        has_video,
                        video_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("video/jump");
                        ui.close();
                    }
                    let jstart_lbl = self
                        .catalog
                        .get("menu-vid-jump-start")
                        .unwrap_or("Jump Video to Start");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        None,
                        jstart_lbl,
                        "Ctrl+1",
                        has_video && has_active,
                        video_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("video/jump/start");
                        ui.close();
                    }
                    let jend_lbl = self
                        .catalog
                        .get("menu-vid-jump-end")
                        .unwrap_or("Jump Video to End");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        None,
                        jend_lbl,
                        "Ctrl+2",
                        has_video && has_active,
                        video_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("video/jump/end");
                        ui.close();
                    }

                    ui.separator();

                    // Group 3: Timecodes >, Keyframes >, Check Frame Accuracy..., Check YCbCr Matrix...
                    let tc_menu_lbl = self
                        .catalog
                        .get("menu-vid-timecodes")
                        .unwrap_or("Timecodes");
                    styled_submenu_button_w(
                        ui,
                        &pal,
                        tex_id,
                        Some(MenuIcon::Timecodes),
                        tc_menu_lbl,
                        true,
                        Some(video_inner_w),
                        |ui| {
                            let tc_open_lbl = self
                                .catalog
                                .get("menu-vid-tc-open")
                                .unwrap_or("Open Timecodes File...");
                            let tc_save_lbl = self
                                .catalog
                                .get("menu-vid-tc-save")
                                .unwrap_or("Save Timecodes File...");
                            let tc_close_lbl = self
                                .catalog
                                .get("menu-vid-tc-close")
                                .unwrap_or("Close Timecodes File");
                            let sub_w = tight_submenu_inner_w(
                                ui,
                                &[tc_open_lbl, tc_save_lbl, tc_close_lbl, vrecent_lbl],
                                false,
                            );
                            ui.set_min_width(sub_w);
                            ui.set_max_width(sub_w);
                            ui.spacing_mut().item_spacing.y = 1.0;
                            if styled_menu_item_w(
                                ui,
                                tex_id,
                                Some(MenuIcon::OpenTimecodes),
                                tc_open_lbl,
                                "",
                                true,
                                sub_w,
                            )
                            .clicked()
                            {
                                cmd_to_run = Some("video/timecodes/open");
                                ui.close();
                            }
                            if styled_menu_item_w(
                                ui,
                                tex_id,
                                Some(MenuIcon::SaveTimecodes),
                                tc_save_lbl,
                                "",
                                self.loaded_timecodes.is_some(),
                                sub_w,
                            )
                            .clicked()
                            {
                                cmd_to_run = Some("video/timecodes/save");
                                ui.close();
                            }
                            if styled_menu_item_w(
                                ui,
                                tex_id,
                                None,
                                tc_close_lbl,
                                "",
                                self.loaded_timecodes.is_some() || self.timecodes_path.is_some(),
                                sub_w,
                            )
                            .clicked()
                            {
                                cmd_to_run = Some("video/timecodes/close");
                                ui.close();
                            }
                            styled_submenu_button_impl(
                                ui,
                                &pal,
                                tex_id,
                                None,
                                vrecent_lbl,
                                true,
                                Some(sub_w),
                                SideMenu::FitSide,
                                |ui| {
                                    recent_submenu_open = true;
                                    let tc_rec_w =
                                        flush_submenu_inner_w(ui, edit_box_comment_right_x, 220.0);
                                    if let Some(hit) = self.file_menu.with_recent_kind(2, |entries| {
                                        render_recent_entries_list(
                                            ui,
                                            &self.catalog,
                                            RecentMenuKind::Timecodes,
                                            entries,
                                            empty_recent_lbl,
                                            tc_rec_w,
                                        )
                                    }) {
                                        recent_clicked = Some(hit);
                                    }
                                },
                            );
                        },
                    );
                    let kf_menu_lbl = self
                        .catalog
                        .get("menu-vid-keyframes")
                        .unwrap_or("Keyframes");
                    styled_submenu_button_w(
                        ui,
                        &pal,
                        tex_id,
                        Some(MenuIcon::Keyframes),
                        kf_menu_lbl,
                        true,
                        Some(video_inner_w),
                        |ui| {
                            let kf_open_lbl = self
                                .catalog
                                .get("menu-vid-kf-open")
                                .unwrap_or("Open Keyframes...");
                            let kf_save_lbl = self
                                .catalog
                                .get("menu-vid-kf-save")
                                .unwrap_or("Save Keyframes...");
                            let kf_close_lbl = self
                                .catalog
                                .get("menu-vid-kf-close")
                                .unwrap_or("Close Keyframes");
                            let sub_w = tight_submenu_inner_w(
                                ui,
                                &[kf_open_lbl, kf_save_lbl, kf_close_lbl, vrecent_lbl],
                                false,
                            );
                            ui.set_min_width(sub_w);
                            ui.set_max_width(sub_w);
                            ui.spacing_mut().item_spacing.y = 1.0;
                            if styled_menu_item_w(
                                ui,
                                tex_id,
                                Some(MenuIcon::OpenKeyframes),
                                kf_open_lbl,
                                "",
                                true,
                                sub_w,
                            )
                            .clicked()
                            {
                                cmd_to_run = Some("video/keyframes/open");
                                ui.close();
                            }
                            if styled_menu_item_w(
                                ui,
                                tex_id,
                                Some(MenuIcon::SaveKeyframes),
                                kf_save_lbl,
                                "",
                                !self.loaded_keyframes.is_empty(),
                                sub_w,
                            )
                            .clicked()
                            {
                                cmd_to_run = Some("video/keyframes/save");
                                ui.close();
                            }
                            if styled_menu_item_w(
                                ui,
                                tex_id,
                                None,
                                kf_close_lbl,
                                "",
                                !self.loaded_keyframes.is_empty() || self.keyframes_path.is_some(),
                                sub_w,
                            )
                            .clicked()
                            {
                                cmd_to_run = Some("video/keyframes/close");
                                ui.close();
                            }
                            styled_submenu_button_impl(
                                ui,
                                &pal,
                                tex_id,
                                None,
                                vrecent_lbl,
                                true,
                                Some(sub_w),
                                SideMenu::FitSide,
                                |ui| {
                                    recent_submenu_open = true;
                                    let kf_rec_w =
                                        flush_submenu_inner_w(ui, edit_box_comment_right_x, 220.0);
                                    if let Some(hit) = self.file_menu.with_recent_kind(3, |entries| {
                                        render_recent_entries_list(
                                            ui,
                                            &self.catalog,
                                            RecentMenuKind::Keyframes,
                                            entries,
                                            empty_recent_lbl,
                                            kf_rec_w,
                                        )
                                    }) {
                                        recent_clicked = Some(hit);
                                    }
                                },
                            );
                        },
                    );
                    let frame_check_lbl = self
                        .catalog
                        .get("menu-vid-frame-check")
                        .unwrap_or("Check Frame Accuracy...");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::CheckFrameAccuracy),
                        frame_check_lbl,
                        "",
                        true,
                        video_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("video/frame_check");
                        ui.close();
                    }
                    let ycbcr_lbl = self
                        .catalog
                        .get("menu-vid-ycbcr")
                        .unwrap_or("Check YCbCr Matrix...");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::CheckYcbcrMatrix),
                        ycbcr_lbl,
                        "",
                        has_video,
                        video_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("video/ycbcr_check");
                        ui.close();
                    }

                    ui.separator();

                    // Group 4: Detach/Re-attach Video, Override Aspect Ratio >, Show Overscan Mask, Reset Video Pan
                    let detach_lbl = if self.layout_state.detached_video.detached {
                        self.catalog
                            .get("menu-vid-reattach")
                            .unwrap_or("Re-attach Video")
                    } else {
                        self.catalog
                            .get("menu-vid-detach")
                            .unwrap_or("Detach Video")
                    };
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::DetachVideo),
                        detach_lbl,
                        "",
                        true,
                        video_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("video/detach");
                        ui.close();
                    }
                    let ar_lbl = self
                        .catalog
                        .get("menu-vid-override-ar")
                        .unwrap_or("Override Aspect Ratio");
                    styled_submenu_button_w(
                        ui,
                        &pal,
                        tex_id,
                        Some(MenuIcon::OverrideAspectRatio),
                        ar_lbl,
                        true,
                        Some(video_inner_w),
                        |ui| {
                            let lbl_def =
                                self.catalog.get("menu-vid-ar-default").unwrap_or("Default");
                            let lbl_full = self
                                .catalog
                                .get("menu-vid-ar-full")
                                .unwrap_or("Fullscreen (4:3)");
                            let lbl_wide = self
                                .catalog
                                .get("menu-vid-ar-wide")
                                .unwrap_or("Widescreen (16:9)");
                            let lbl_cin = self
                                .catalog
                                .get("menu-vid-ar-cinematic")
                                .unwrap_or("Cinematic (2.35:1)");
                            let lbl_custom =
                                self.catalog.get("menu-vid-ar-custom").unwrap_or("Custom...");
                            let sub_w = tight_submenu_inner_w(
                                ui,
                                &[lbl_def, lbl_full, lbl_wide, lbl_cin, lbl_custom],
                                true,
                            );
                            ui.set_min_width(sub_w);
                            ui.set_max_width(sub_w);
                            ui.spacing_mut().item_spacing.y = 1.0;
                            for (mode, lbl, cmd) in [
                                (AspectRatioMode::Default, lbl_def, "video/opt/ar/default"),
                                (AspectRatioMode::Fullscreen4x3, lbl_full, "video/opt/ar/full"),
                                (AspectRatioMode::Widescreen16x9, lbl_wide, "video/opt/ar/wide"),
                                (
                                    AspectRatioMode::Cinematic235,
                                    lbl_cin,
                                    "video/opt/ar/cinematic",
                                ),
                            ] {
                                let mut checked = self.video.display.aspect_mode == mode;
                                if styled_menu_checkbox_w(
                                    ui,
                                    tex_id,
                                    None,
                                    &mut checked,
                                    lbl,
                                    true,
                                    Some(sub_w),
                                )
                                .0
                                {
                                    cmd_to_run = Some(cmd);
                                    ui.close();
                                }
                            }
                            let mut custom_chk =
                                matches!(self.video.display.aspect_mode, AspectRatioMode::Custom(_));
                            if styled_menu_checkbox_w(
                                ui,
                                tex_id,
                                None,
                                &mut custom_chk,
                                lbl_custom,
                                true,
                                Some(sub_w),
                            )
                            .0
                            {
                                cmd_to_run = Some("video/opt/ar/custom");
                                ui.close();
                            }
                        },
                    );
                    let mut overscan_chk = self.video.show_overscan;
                    let overscan_lbl = self
                        .catalog
                        .get("menu-vid-overscan")
                        .unwrap_or("Show Overscan Mask");
                    if styled_menu_checkbox_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::ShowOverscanMask),
                        &mut overscan_chk,
                        overscan_lbl,
                        true,
                        Some(video_inner_w),
                    )
                    .0
                    {
                        cmd_to_run = Some("video/show_overscan");
                        ui.close();
                    }
                    let pan_reset_lbl = self
                        .catalog
                        .get("menu-vid-pan-reset")
                        .unwrap_or("Reset Video Pan");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        None,
                        pan_reset_lbl,
                        "",
                        true,
                        video_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("video/pan/reset");
                        ui.close();
                    }

                    ui.separator();

                    // Group 5: HDR Mode >, Deinterlaced >
                    let hdr_lbl = self
                        .catalog
                        .get("menu-vid-hdr-mode")
                        .unwrap_or("HDR Mode");
                    styled_submenu_button_w(
                        ui,
                        &pal,
                        tex_id,
                        Some(MenuIcon::HdrMode),
                        hdr_lbl,
                        true,
                        Some(video_inner_w),
                        |ui| {
                            let lbl_auto =
                                self.catalog.get("menu-vid-hdr-auto").unwrap_or("Auto");
                            let lbl_pass = self
                                .catalog
                                .get("menu-vid-hdr-passthrough")
                                .unwrap_or("HDR Passthrough");
                            let lbl_tone = self
                                .catalog
                                .get("menu-vid-hdr-tonemap")
                                .unwrap_or("Tone-map to SDR");
                            let sub_w = tight_submenu_inner_w(
                                ui,
                                &[lbl_auto, lbl_pass, lbl_tone],
                                true,
                            );
                            ui.set_min_width(sub_w);
                            ui.set_max_width(sub_w);
                            ui.spacing_mut().item_spacing.y = 1.0;
                            for (mode, lbl, cmd) in [
                                (HdrDisplayMode::Auto, lbl_auto, "video/hdr_mode/auto"),
                                (
                                    HdrDisplayMode::HdrPassthrough,
                                    lbl_pass,
                                    "video/hdr_mode/passthrough",
                                ),
                                (
                                    HdrDisplayMode::ToneMapSdr,
                                    lbl_tone,
                                    "video/hdr_mode/tone_map",
                                ),
                            ] {
                                let mut checked = self.settings.video.hdr_mode == mode;
                                if styled_menu_checkbox_w(
                                    ui,
                                    tex_id,
                                    None,
                                    &mut checked,
                                    lbl,
                                    true,
                                    Some(sub_w),
                                )
                                .0
                                {
                                    cmd_to_run = Some(cmd);
                                    ui.close();
                                }
                            }
                        },
                    );
                    let deint_lbl = self
                        .catalog
                        .get("menu-vid-deinterlace")
                        .unwrap_or("Deinterlaced");
                    styled_submenu_button_w(
                        ui,
                        &pal,
                        tex_id,
                        Some(MenuIcon::Deinterlaced),
                        deint_lbl,
                        true,
                        Some(video_inner_w),
                        |ui| {
                            let off_label = self.catalog.get("menu-vid-deint-off").unwrap_or("Off");
                            let tff_label = self
                                .catalog
                                .get("menu-vid-deint-tff")
                                .unwrap_or("Top Field First (TFF)");
                            let bff_label = self
                                .catalog
                                .get("menu-vid-deint-bff")
                                .unwrap_or("Bottom Field First (BFF)");
                            let auto_label =
                                self.catalog.get("menu-vid-deint-auto").unwrap_or("Auto");
                            let sub_w = tight_submenu_inner_w(
                                ui,
                                &[off_label, tff_label, bff_label, auto_label],
                                true,
                            );
                            ui.set_min_width(sub_w);
                            ui.set_max_width(sub_w);
                            ui.spacing_mut().item_spacing.y = 1.0;
                            for (mode, lbl, cmd) in [
                                (DeinterlaceMode::Off, off_label, "video/deinterlace/off"),
                                (
                                    DeinterlaceMode::TopFieldFirst,
                                    tff_label,
                                    "video/deinterlace/tff",
                                ),
                                (
                                    DeinterlaceMode::BottomFieldFirst,
                                    bff_label,
                                    "video/deinterlace/bff",
                                ),
                                (DeinterlaceMode::Auto, auto_label, "video/deinterlace/auto"),
                            ] {
                                let mut checked = self.settings.video.deinterlace_mode == mode;
                                if styled_menu_checkbox_w(
                                    ui,
                                    tex_id,
                                    None,
                                    &mut checked,
                                    lbl,
                                    true,
                                    Some(sub_w),
                                )
                                .0
                                {
                                    cmd_to_run = Some(cmd);
                                    ui.close();
                                }
                            }
                        },
                    );

                    ui.separator();

                    // Group 6: Background Scene Detection, Align Subtitle to Video
                    let mut sd_enabled = self.settings.video.scene_detection;
                    let sd_lbl = self
                        .catalog
                        .get("menu-vid-scene-detect")
                        .unwrap_or("Background Scene Detection");
                    if styled_menu_checkbox_w(
                        ui,
                        tex_id,
                        None,
                        &mut sd_enabled,
                        sd_lbl,
                        true,
                        Some(video_inner_w),
                    )
                    .0
                    {
                        cmd_to_run = Some("video/scene_detection/toggle");
                        ui.close();
                    }
                    let align_lbl = self
                        .catalog
                        .get("menu-vid-align")
                        .unwrap_or("Align Subtitle to Video");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::AlignSubtitleToVideo),
                        align_lbl,
                        "",
                        has_video && has_active,
                        video_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("video/align");
                        ui.close();
                    }
                    });
                })
                .response
                .rect,
            );

            // 6. AUDIO MENU (Exact 3 groups matching Video menu layout + live Spatial Sound submenu)
            self.menu_bar_btn_rects[5] = Some(
                ui.menu_button(self.cached_menu_labels.title(5), |ui| {
                    let pal = Arc::clone(&self.cached_palette);
                    wrap_top_menu_popup(ui, &pal, top_menu_space, |ui| {
                    recent_host_menu_open = true;
                    self.file_menu.ensure_recent_session_probe(ui.ctx());
                    ui.set_min_width(audio_inner_w);
                    ui.set_max_width(audio_inner_w);
                    ui.spacing_mut().item_spacing.y = 1.0;
                    let tex_id = Some(self.file_menu.ensure_menu_icon_atlas(ui, theme_rev, &pal));
                    let has_audio = self.has_loaded_audio();
                    let empty_recent_lbl = self
                        .catalog
                        .get("menu-file-recent-empty")
                        .unwrap_or("(No recent files)");

                    // Group 1: Open Audio File..., Open Audio from Video, Close Audio, Recent >, Audio Track >
                    let aopen_lbl = self
                        .catalog
                        .get("menu-aud-open")
                        .unwrap_or("Open Audio File...");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::OpenAudio),
                        aopen_lbl,
                        "",
                        true,
                        audio_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("audio/open");
                        ui.close();
                    }
                    let aopen_vid_lbl = self
                        .catalog
                        .get("menu-aud-open-video")
                        .unwrap_or("Open Audio from Video");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::OpenAudioFromVideo),
                        aopen_vid_lbl,
                        "",
                        self.file_menu.video_path_loaded,
                        audio_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("audio/open/video");
                        ui.close();
                    }
                    let aclose_lbl = self.catalog.get("menu-aud-close").unwrap_or("Close Audio");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::CloseAudio),
                        aclose_lbl,
                        "",
                        has_audio,
                        audio_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("audio/close");
                        ui.close();
                    }
                    let arecent_lbl = self.catalog.get("menu-aud-recent").unwrap_or("Recent");
                    styled_submenu_button_impl(
                        ui,
                        &pal,
                        tex_id,
                        None,
                        arecent_lbl,
                        true,
                        Some(audio_inner_w),
                        SideMenu::FitSide,
                        |ui| {
                            recent_submenu_open = true;
                            if let Some(hit) = self.file_menu.with_recent_kind(4, |entries| {
                                let recent_w =
                                    recent_submenu_inner_w(ui, entries, empty_recent_lbl);
                                render_recent_entries_list(
                                    ui,
                                    &self.catalog,
                                    RecentMenuKind::Audio,
                                    entries,
                                    empty_recent_lbl,
                                    recent_w,
                                )
                            }) {
                                recent_clicked = Some(hit);
                            }
                        },
                    );
                    let track_menu_lbl =
                        self.catalog.get("menu-aud-track").unwrap_or("Audio Track");
                    styled_submenu_button_impl(
                        ui,
                        &pal,
                        tex_id,
                        Some(MenuIcon::AudioTrack),
                        track_menu_lbl,
                        self.audio_tracks.len() > 1,
                        Some(audio_inner_w),
                        SideMenu::FitSide,
                        |ui| {
                            let sub_w = flush_submenu_inner_w(ui, edit_box_comment_right_x, 220.0);
                            ui.set_min_width(sub_w);
                            ui.set_max_width(sub_w);
                            ui.spacing_mut().item_spacing.y = 1.0;
                            for (idx, (stream_idx, label)) in self.audio_tracks.iter().enumerate() {
                                let mut checked = self.active_audio_track == Some(*stream_idx)
                                    || (self.active_audio_track.is_none() && idx == 0);
                                if styled_menu_checkbox_w(
                                    ui,
                                    tex_id,
                                    None,
                                    &mut checked,
                                    label,
                                    true,
                                    Some(sub_w),
                                )
                                .0
                                {
                                    self.pending_audio_track_select = Some(*stream_idx);
                                    ui.close();
                                }
                            }
                        },
                    );

                    ui.separator();

                    // Group 2: Open 2h30 Blank Audio, Open 2h30 Noise Audio
                    let ablank_lbl = self
                        .catalog
                        .get("menu-aud-open-blank")
                        .unwrap_or("Open 2h30 Blank Audio");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::BlankAudio),
                        ablank_lbl,
                        "",
                        true,
                        audio_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("audio/open/blank");
                        ui.close();
                    }
                    let anoise_lbl = self
                        .catalog
                        .get("menu-aud-open-noise")
                        .unwrap_or("Open 2h30 Noise Audio");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::NoiseAudio),
                        anoise_lbl,
                        "",
                        true,
                        audio_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("audio/open/noise");
                        ui.close();
                    }

                    ui.separator();

                    // Group 3: Audio Equalizer..., Spatial Sound >, Playback Speed Up, Playback Speed Down, Reset Playback Speed
                    let eq_lbl = self
                        .catalog
                        .get("menu-audio-equalizer")
                        .unwrap_or("Audio Equalizer...");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::AudioEqualizer),
                        eq_lbl,
                        "",
                        true,
                        audio_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("audio/equalizer");
                        ui.close();
                    }
                    let spatial_menu_lbl = self
                        .catalog
                        .get("menu-aud-spatial-sound")
                        .unwrap_or("Spatial Sound");
                    let cur_spatial = self.settings.audio.effective_spatial_mode();
                    styled_submenu_button_w(
                        ui,
                        &pal,
                        tex_id,
                        Some(MenuIcon::SpatialSound),
                        spatial_menu_lbl,
                        true,
                        Some(audio_inner_w),
                        |ui| {
                            let lbl_auto = self
                                .catalog
                                .get("menu-aud-spatial-auto")
                                .unwrap_or("Auto");
                            let lbl_system = self
                                .catalog
                                .get("menu-aud-spatial-system")
                                .unwrap_or("System Spatial Sound");
                            let lbl_hlouis = self
                                .catalog
                                .get("menu-aud-spatial-hlouis")
                                .unwrap_or("HLouis Spatial Sound");
                            let lbl_off = self
                                .catalog
                                .get("menu-aud-spatial-off")
                                .unwrap_or("Off (Standard Stereo)");
                            let sub_w = tight_submenu_inner_w(
                                ui,
                                &[lbl_auto, lbl_system, lbl_hlouis, lbl_off],
                                true,
                            );
                            ui.set_min_width(sub_w);
                            ui.set_max_width(sub_w);
                            ui.spacing_mut().item_spacing.y = 1.0;
                            for (mode, lbl) in [
                                (settings::SpatialSoundMode::Auto, lbl_auto),
                                (settings::SpatialSoundMode::System, lbl_system),
                                (settings::SpatialSoundMode::HLouis, lbl_hlouis),
                                (settings::SpatialSoundMode::Off, lbl_off),
                            ] {
                                let mut checked = cur_spatial == mode;
                                if styled_menu_checkbox_w(
                                    ui,
                                    tex_id,
                                    None,
                                    &mut checked,
                                    lbl,
                                    true,
                                    Some(sub_w),
                                )
                                .0
                                {
                                    self.settings.audio.set_spatial_mode(mode);
                                    self.pending_spatial_mode = Some(mode);
                                    ui.close();
                                }
                            }
                        },
                    );
                    let up_lbl = self
                        .catalog
                        .get("menu-playback-speed-up")
                        .unwrap_or("Playback Speed Up");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::SpeedUp),
                        up_lbl,
                        "Ctrl+]",
                        true,
                        audio_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("playback/speed_up");
                        ui.close();
                    }
                    let dn_lbl = self
                        .catalog
                        .get("menu-playback-speed-down")
                        .unwrap_or("Playback Speed Down");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::SpeedDown),
                        dn_lbl,
                        "Ctrl+[",
                        true,
                        audio_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("playback/speed_down");
                        ui.close();
                    }
                    let rs_lbl = self
                        .catalog
                        .get("menu-playback-speed-reset")
                        .unwrap_or("Reset Playback Speed");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        None,
                        rs_lbl,
                        "Ctrl+0",
                        true,
                        audio_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("playback/speed_reset");
                        ui.close();
                    }
                    });
                })
                .response
                .rect,
            );

            // 7. AUTOMATION MENU (Uniform 5-group Cyber-HUD layout matching File width)
            self.menu_bar_btn_rects[6] = Some(
                ui.menu_button(self.cached_menu_labels.title(6), |ui| {
                    let pal = Arc::clone(&self.cached_palette);
                    wrap_top_menu_popup(ui, &pal, top_menu_space, |ui| {
                    auto_menu_open = true;
                    ui.set_min_width(auto_inner_w);
                    ui.set_max_width(auto_inner_w);
                    ui.spacing_mut().item_spacing.y = 1.0;
                    let tex_id = Some(self.file_menu.ensure_menu_icon_atlas(ui, theme_rev, &pal));
                    let has_events = self
                        .doc
                        .script()
                        .events_section()
                        .is_some_and(|sec| sec.event_count() > 0);
                    let has_sel = !self.doc.selection().is_empty();
                    let has_kara = crate::dialogs_dispatch::has_karaoke_templates_cached(
                        &self.doc,
                        &mut self.kara_tpl_cache,
                    );
                    let can_leadin =
                        hlouis_tools::can_run_auto_leadin(self.doc.script(), self.doc.selection());

                    // Group 1: Automation Manager + Reload Autoload Scripts
                    let mgr_lbl = self
                        .catalog
                        .get("menu-auto-manager")
                        .unwrap_or("Automation Manager");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::AutomationManager),
                        mgr_lbl,
                        "",
                        true,
                        auto_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("automation/manager");
                        ui.close();
                    }
                    let rel_lbl = self
                        .catalog
                        .get("menu-auto-reload")
                        .unwrap_or("Reload Autoload Scripts");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        None,
                        rel_lbl,
                        "",
                        true,
                        auto_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("automation/reload");
                        ui.close();
                    }
                    ui.separator();

                    // Group 2: Karaoke Templater / Lead-in / Template Doctor
                    let kt_lbl = self
                        .catalog
                        .get("menu-auto-kara-templater")
                        .unwrap_or("Apply Karaoke Template...");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::KaraokeTemplater),
                        kt_lbl,
                        "",
                        has_kara,
                        auto_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("automation/kara_templater");
                        ui.close();
                    }
                    let li_lbl = self
                        .catalog
                        .get("menu-auto-auto-leadin")
                        .unwrap_or("Automatic karaoke lead-in");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        None,
                        li_lbl,
                        "",
                        can_leadin,
                        auto_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("automation/auto_leadin");
                        ui.close();
                    }
                    let td_lbl = self
                        .catalog
                        .get("menu-auto-doctor")
                        .unwrap_or("Template Doctor");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::TemplateDoctor),
                        td_lbl,
                        "",
                        true,
                        auto_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("automation/template_doctor");
                        ui.close();
                    }
                    ui.separator();

                    // Group 3: Clean Tags / Select overlaps / Strip tags
                    let clean_tags_lbl = self
                        .catalog
                        .get("menu-auto-clean-tags")
                        .unwrap_or("Clean Tags");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::CleanTags),
                        clean_tags_lbl,
                        "",
                        has_sel,
                        auto_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("automation/clean_tags");
                        ui.close();
                    }
                    let ov_lbl = self
                        .catalog
                        .get("menu-auto-select-overlaps")
                        .unwrap_or("Select overlaps");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::SelectOverlaps),
                        ov_lbl,
                        "",
                        has_events,
                        auto_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("automation/select_overlaps");
                        ui.close();
                    }
                    let st_lbl = self
                        .catalog
                        .get("menu-auto-strip-tags")
                        .unwrap_or("Strip tags");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::StripTags),
                        st_lbl,
                        "",
                        has_sel,
                        auto_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("automation/strip_tags");
                        ui.close();
                    }
                    ui.separator();

                    // Group 4: FadeWorks / Blur & Glow / Motion Data Tracker / Clip <-> Shape / SVG -> ASS Drawing
                    let fw_lbl = self
                        .catalog
                        .get("menu-auto-fadeworks")
                        .unwrap_or("FadeWorks");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::FadeWorks),
                        fw_lbl,
                        "",
                        has_events,
                        auto_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("automation/fadeworks");
                        ui.close();
                    }
                    let bg_lbl = self
                        .catalog
                        .get("menu-auto-blur-glow")
                        .unwrap_or("Blur & Glow");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::BlurGlow),
                        bg_lbl,
                        "",
                        has_events,
                        auto_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("automation/blur_glow");
                        ui.close();
                    }
                    let mt_lbl = self
                        .catalog
                        .get("menu-auto-motion-tracker")
                        .unwrap_or("Motion Data Tracker");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::MotionTracker),
                        mt_lbl,
                        "",
                        true,
                        auto_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("automation/motion_tracker");
                        ui.close();
                    }
                    let clip_shape_lbl = self
                        .catalog
                        .get("menu-auto-clip-shape")
                        .unwrap_or("Clip <-> Shape");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::ClipShape),
                        clip_shape_lbl,
                        "",
                        has_sel,
                        auto_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("automation/clip_shape");
                        ui.close();
                    }
                    let svg_lbl = self
                        .catalog
                        .get("menu-auto-svg-import")
                        .unwrap_or("SVG -> ASS Drawing");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::SvgImport),
                        svg_lbl,
                        "",
                        true,
                        auto_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("automation/svg_import");
                        ui.close();
                    }

                    // Group 5: External autoload / manual Lua scripts only (omit when empty).
                    if self.automation_macros.iter().any(|e| !e.is_bundled) {
                        ui.separator();
                        render_automation_macro_menu_tree(
                            ui,
                            &pal,
                            tex_id,
                            &self.automation_macros,
                            &mut chosen_auto_macro,
                        );
                    }
                    });
                })
                .response
                .rect,
            );
            self.automation_menu_opened_this_frame = auto_menu_open;

            // 8. VIEW MENU (3 clean groups matching File width)
            let mut next_theme: Option<ThemeSpec> = None;
            let mut next_locale: Option<Locale> = None;
            self.menu_bar_btn_rects[7] = Some(
                ui.menu_button(self.cached_menu_labels.title(7), |ui| {
                    let pal = Arc::clone(&self.cached_palette);
                    wrap_top_menu_popup(ui, &pal, top_menu_space, |ui| {
                    ui.set_min_width(view_inner_w);
                    ui.set_max_width(view_inner_w);
                    ui.spacing_mut().item_spacing.y = 1.0;
                    let tex_id = Some(self.file_menu.ensure_menu_icon_atlas(ui, theme_rev, &pal));

                    let border_col = Color32::from_rgba_unmultiplied(
                        pal.border.r,
                        pal.border.g,
                        pal.border.b,
                        pal.border.a,
                    );
                    let focus_col = Color32::from_rgba_unmultiplied(
                        pal.focus_ring.r,
                        pal.focus_ring.g,
                        pal.focus_ring.b,
                        pal.focus_ring.a,
                    );

                    // Group 1: Theme, Language, Layout Presets
                    let theme_lbl = self.catalog.get("menu-view-theme").unwrap_or("Theme");
                    styled_submenu_button_interactive_w(
                        ui,
                        &pal,
                        tex_id,
                        Some(MenuIcon::Theme),
                        theme_lbl,
                        true,
                        view_inner_w,
                        |ui| {
                            let sys_lbl = self
                                .catalog
                                .get("menu-view-theme-system")
                                .unwrap_or("Follow Windows System theme");
                            let light_lbl = self.catalog.get("theme-light").unwrap_or("Light");
                            let dark_lbl = self.catalog.get("theme-dark").unwrap_or("Dark");
                            let aqua_lbl = self
                                .catalog
                                .get("theme-aqua-splash")
                                .unwrap_or("Aqua Splash");
                            let eye_chk_lbl = self
                                .catalog
                                .get("theme-eye-comfort-mode")
                                .unwrap_or("Eye Comfort");
                            let sub_w = tight_submenu_inner_w(
                                ui,
                                &[sys_lbl, light_lbl, dark_lbl, aqua_lbl, eye_chk_lbl],
                                true,
                            )
                            .max(210.0);
                            ui.set_min_width(sub_w);
                            ui.set_max_width(sub_w);
                            ui.spacing_mut().item_spacing.y = 1.0;

                            let (active_base, mut eye_on) = match self.settings.appearance.theme_mode
                            {
                                ThemeMode::Dark => (BaseTheme::Dark, false),
                                ThemeMode::AquaSplash => (BaseTheme::AquaSplash, false),
                                ThemeMode::EyeComfortLight => (BaseTheme::Light, true),
                                ThemeMode::EyeComfortDark => (BaseTheme::Dark, true),
                                ThemeMode::EyeComfortAquaSplash => (BaseTheme::AquaSplash, true),
                                ThemeMode::Light => (BaseTheme::Light, false),
                                ThemeMode::System => (
                                    if self.system_is_dark {
                                        BaseTheme::Dark
                                    } else {
                                        BaseTheme::Light
                                    },
                                    matches!(self.theme.spec(), ThemeSpec::EyeComfort { .. }),
                                ),
                            };
                            let strength = self.settings.appearance.eye_comfort_strength;
                            let spec_for = |base: BaseTheme, warm: bool, st: u8| {
                                if warm {
                                    ThemeSpec::EyeComfort { base, strength: st }
                                } else {
                                    match base {
                                        BaseTheme::Light => ThemeSpec::Light,
                                        BaseTheme::Dark => ThemeSpec::Dark,
                                        BaseTheme::AquaSplash => ThemeSpec::AquaSplash,
                                    }
                                }
                            };

                            let is_sys = self.settings.appearance.theme_mode == ThemeMode::System;
                            let mut sys_chk = is_sys;
                            if styled_menu_checkbox_w(
                                ui,
                                tex_id,
                                None,
                                &mut sys_chk,
                                sys_lbl,
                                true,
                                Some(sub_w),
                            )
                            .0
                            {
                                self.settings.appearance.theme_mode = ThemeMode::System;
                                self.theme.sync_from_prefs(
                                    &self.settings.appearance,
                                    self.system_is_dark,
                                    self.effective_now_minutes(),
                                );
                                self.sync_grid_theme_overrides();
                                ui.close();
                            }

                            for (base, lbl) in [
                                (BaseTheme::Light, light_lbl),
                                (BaseTheme::Dark, dark_lbl),
                                (BaseTheme::AquaSplash, aqua_lbl),
                            ] {
                                let mut chk = !is_sys && active_base == base;
                                if styled_menu_checkbox_w(
                                    ui,
                                    tex_id,
                                    None,
                                    &mut chk,
                                    lbl,
                                    true,
                                    Some(sub_w),
                                )
                                .0
                                {
                                    next_theme = Some(spec_for(base, eye_on, strength));
                                    ui.close();
                                }
                            }

                            ui.separator();

                            if styled_menu_checkbox_w(
                                ui,
                                tex_id,
                                None,
                                &mut eye_on,
                                eye_chk_lbl,
                                true,
                                Some(sub_w),
                            )
                            .0
                            {
                                next_theme = Some(spec_for(active_base, eye_on, strength));
                            }

                            let mut slider_val = strength;
                            ui.add_enabled_ui(eye_on, |ui| {
                                let slider_lbl = self
                                    .catalog
                                    .get("menu-view-eye-comfort-strength")
                                    .unwrap_or("Strength");
                                if ui
                                    .add(
                                        egui::Slider::new(&mut slider_val, 0..=100)
                                            .text(slider_lbl)
                                            .suffix("%"),
                                    )
                                    .changed()
                                {
                                    self.settings.appearance.eye_comfort_strength = slider_val;
                                    if eye_on {
                                        next_theme =
                                            Some(spec_for(active_base, true, slider_val));
                                    }
                                }
                            });
                        },
                    );

                    let lang_lbl = self.catalog.get("menu-view-language").unwrap_or("Language");
                    styled_submenu_button_w(
                        ui,
                        &pal,
                        tex_id,
                        Some(MenuIcon::Language),
                        lang_lbl,
                        true,
                        Some(view_inner_w),
                        |ui| {
                            let sub_w =
                                tight_submenu_inner_w(ui, &["English", "Tiếng Việt"], true) + 22.0;
                            ui.set_min_width(sub_w);
                            ui.set_max_width(sub_w);
                            ui.spacing_mut().item_spacing.y = 1.0;
                            let mut en_chk = self.catalog.locale() == Locale::En;
                            if styled_menu_checkbox_w(
                                ui,
                                tex_id,
                                Some(MenuIcon::LanguageEnglish),
                                &mut en_chk,
                                "English",
                                true,
                                Some(sub_w),
                            )
                            .0
                            {
                                next_locale = Some(Locale::En);
                                ui.close();
                            }
                            let mut vi_chk = self.catalog.locale() == Locale::Vi;
                            if styled_menu_checkbox_w(
                                ui,
                                tex_id,
                                Some(MenuIcon::LanguageVietnamese),
                                &mut vi_chk,
                                "Tiếng Việt",
                                true,
                                Some(sub_w),
                            )
                            .0
                            {
                                next_locale = Some(Locale::Vi);
                                ui.close();
                            }
                        },
                    );

                    let presets_lbl = self
                        .catalog
                        .get("menu-view-layout-presets")
                        .unwrap_or("Layout Presets");
                    styled_submenu_button_interactive_w(
                        ui,
                        &pal,
                        tex_id,
                        Some(MenuIcon::LayoutPresets),
                        presets_lbl,
                        true,
                        view_inner_w,
                        |ui| {
                            let sub_w = 224.0_f32;
                            ui.set_min_width(sub_w);
                            ui.set_max_width(sub_w);
                            ui.spacing_mut().item_spacing.y = 1.0;
                            let presets: Vec<(String, bool)> = self
                                .layout_presets
                                .presets
                                .iter()
                                .map(|p| (p.name.clone(), p.builtin))
                                .collect();
                            let del_lbl = self.catalog.get("btn-delete").unwrap_or("Delete");
                            let btn_stroke = Stroke::new(1.0, border_col);
                            for (raw_name, builtin) in presets {
                                if builtin {
                                    let disp = match raw_name.as_str() {
                                        crate::layout_presets::BUILTIN_CLASSIC => self
                                            .catalog
                                            .get("menu-view-preset-classic")
                                            .unwrap_or("Classic"),
                                        crate::layout_presets::BUILTIN_TIMING_FOCUS => self
                                            .catalog
                                            .get("menu-view-preset-timing")
                                            .unwrap_or("Timing Focus"),
                                        crate::layout_presets::BUILTIN_TYPESETTING_FOCUS => self
                                            .catalog
                                            .get("menu-view-preset-typesetting")
                                            .unwrap_or("Typesetting Focus"),
                                        crate::layout_presets::BUILTIN_SUBS_ONLY => self
                                            .catalog
                                            .get("menu-view-preset-subs-only")
                                            .unwrap_or("Subs Only"),
                                        other => other,
                                    };
                                    if styled_menu_item_w(ui, tex_id, None, disp, "", true, sub_w)
                                        .clicked()
                                    {
                                        let _ = self.apply_layout_preset(&raw_name);
                                        ui.close();
                                    }
                                } else {
                                    ui.horizontal(|ui| {
                                        let item_w = (sub_w - 66.0).max(100.0);
                                        if styled_menu_item_w(
                                            ui,
                                            tex_id,
                                            None,
                                            &raw_name,
                                            "",
                                            true,
                                            item_w,
                                        )
                                        .clicked()
                                        {
                                            let _ = self.apply_layout_preset(&raw_name);
                                            ui.close();
                                        }
                                        ui.scope(|ui| {
                                            restore_submenu_control_visuals(
                                                ui, border_col, focus_col,
                                            );
                                            if ui
                                                .add(egui::Button::new(del_lbl).stroke(btn_stroke))
                                                .clicked()
                                                && self.layout_presets.delete_preset(&raw_name)
                                            {
                                                self.sync_layout_presets_to_settings();
                                            }
                                        });
                                    });
                                }
                            }
                            ui.separator();
                            ui.scope(|ui| {
                                restore_submenu_control_visuals(ui, border_col, focus_col);
                                ui.horizontal(|ui| {
                                    ui.add(
                                        egui::TextEdit::singleline(
                                            &mut self.layout_presets.new_preset_name,
                                        )
                                        .hint_text(
                                            self.catalog
                                                .get("menu-view-preset-hint")
                                                .unwrap_or("Preset name..."),
                                        )
                                        .desired_width(140.0),
                                    );
                                    let save_lbl =
                                        self.catalog.get("btn-save").unwrap_or("Save");
                                    if ui
                                        .add(egui::Button::new(save_lbl).stroke(btn_stroke))
                                        .clicked()
                                    {
                                        let n = self.layout_presets.new_preset_name.clone();
                                        if self.layout_presets.save_preset(&n, self.layout_state) {
                                            self.layout_presets.new_preset_name.clear();
                                            self.sync_layout_presets_to_settings();
                                        }
                                    }
                                });
                            });
                        },
                    );

                    ui.separator();

                    // Group 2: View Mode, Tags Mode, Show Main Toolbar, Line Filter
                    let view_mode_lbl = self
                        .catalog
                        .get("menu-view-mode")
                        .unwrap_or("View Mode");
                    styled_submenu_button_w(
                        ui,
                        &pal,
                        tex_id,
                        Some(MenuIcon::ViewMode),
                        view_mode_lbl,
                        true,
                        Some(view_inner_w),
                        |ui| {
                            let full_lbl = self
                                .catalog
                                .get("menu-view-full")
                                .unwrap_or("Full View");
                            let vid_subs_lbl = self
                                .catalog
                                .get("menu-view-standard")
                                .unwrap_or("Video & Subs");
                            let aud_subs_lbl = self
                                .catalog
                                .get("menu-view-audio-subs")
                                .unwrap_or("Audio & Subs");
                            let subs_lbl = self
                                .catalog
                                .get("menu-view-subs")
                                .unwrap_or("Subs Only");
                            let sub_w = tight_submenu_inner_w(
                                ui,
                                &[full_lbl, vid_subs_lbl, aud_subs_lbl, subs_lbl],
                                true,
                            );
                            ui.set_min_width(sub_w);
                            ui.set_max_width(sub_w);
                            ui.spacing_mut().item_spacing.y = 1.0;
                            for (mode, lbl, cmd) in [
                                (layout::ViewMode::Full, full_lbl, "app/display/full"),
                                (
                                    layout::ViewMode::VideoAndSubs,
                                    vid_subs_lbl,
                                    "app/display/standard",
                                ),
                                (
                                    layout::ViewMode::AudioAndSubs,
                                    aud_subs_lbl,
                                    "app/display/audio_subs",
                                ),
                                (layout::ViewMode::SubsOnly, subs_lbl, "app/display/subs"),
                            ] {
                                let mut chk = self.layout_state.mode == mode;
                                if styled_menu_checkbox_w(
                                    ui,
                                    tex_id,
                                    None,
                                    &mut chk,
                                    lbl,
                                    true,
                                    Some(sub_w),
                                )
                                .0
                                {
                                    cmd_to_run = Some(cmd);
                                    ui.close();
                                }
                            }
                        },
                    );

                    let tags_lbl = self
                        .catalog
                        .get("menu-view-tags-mode")
                        .unwrap_or("Tags Mode");
                    styled_submenu_button_w(
                        ui,
                        &pal,
                        tex_id,
                        Some(MenuIcon::TagsMode),
                        tags_lbl,
                        true,
                        Some(view_inner_w),
                        |ui| {
                            let s_lbl = self
                                .catalog
                                .get("menu-view-tags-show")
                                .unwrap_or("Show Tags");
                            let simp_lbl = self
                                .catalog
                                .get("menu-view-tags-simplify")
                                .unwrap_or("Simplify Tags");
                            let hide_lbl = self
                                .catalog
                                .get("menu-view-tags-hide")
                                .unwrap_or("Hide Tags");
                            let sub_w =
                                tight_submenu_inner_w(ui, &[s_lbl, simp_lbl, hide_lbl], true)
                                    + 22.0;
                            ui.set_min_width(sub_w);
                            ui.set_max_width(sub_w);
                            ui.spacing_mut().item_spacing.y = 1.0;
                            for (mode, icon, lbl, cmd) in [
                                (
                                    TagDisplayMode::Show,
                                    MenuIcon::TagsShow,
                                    s_lbl,
                                    "grid/tags/show",
                                ),
                                (
                                    TagDisplayMode::Simplify,
                                    MenuIcon::TagsSimplify,
                                    simp_lbl,
                                    "grid/tags/simplify",
                                ),
                                (
                                    TagDisplayMode::Hide,
                                    MenuIcon::TagsHide,
                                    hide_lbl,
                                    "grid/tags/hide",
                                ),
                            ] {
                                let mut chk = self.grid.display_cfg.mode == mode;
                                if styled_menu_checkbox_w(
                                    ui,
                                    tex_id,
                                    Some(icon),
                                    &mut chk,
                                    lbl,
                                    true,
                                    Some(sub_w),
                                )
                                .0
                                {
                                    cmd_to_run = Some(cmd);
                                    ui.close();
                                }
                            }
                        },
                    );

                    let mut tb_chk = self.show_main_toolbar;
                    let tb_lbl = self
                        .catalog
                        .get("menu-view-show-toolbar")
                        .unwrap_or("Show Main Toolbar");
                    if styled_menu_checkbox_w(
                        ui,
                        tex_id,
                        None,
                        &mut tb_chk,
                        tb_lbl,
                        true,
                        Some(view_inner_w),
                    )
                    .0
                    {
                        cmd_to_run = Some("app/toggle/toolbar");
                        ui.close();
                    }

                    let cur_filter = self.grid.model.line_filter();
                    let filter_menu_lbl = self
                        .catalog
                        .get("menu-view-line-filter")
                        .unwrap_or("Line Filter");
                    styled_submenu_button_w(
                        ui,
                        &pal,
                        tex_id,
                        Some(MenuIcon::LineFilter),
                        filter_menu_lbl,
                        true,
                        Some(view_inner_w),
                        |ui| {
                            let all_lbl = self
                                .catalog
                                .get("menu-view-line-filter-all")
                                .unwrap_or("All Lines");
                            let dlg_lbl = self
                                .catalog
                                .get("menu-view-line-filter-dialogue")
                                .unwrap_or("Dialogue Only");
                            let kara_lbl = self
                                .catalog
                                .get("menu-view-line-filter-karaoke")
                                .unwrap_or("Karaoke Only");
                            let sub_w = tight_submenu_inner_w(ui, &[all_lbl, dlg_lbl, kara_lbl], true);
                            ui.set_min_width(sub_w);
                            ui.set_max_width(sub_w);
                            ui.spacing_mut().item_spacing.y = 1.0;
                            for (flt, lbl, cmd) in [
                                (ui_grid::LineFilter::All, all_lbl, "view/filter/all"),
                                (
                                    ui_grid::LineFilter::Dialogue,
                                    dlg_lbl,
                                    "view/filter/dialogue",
                                ),
                                (ui_grid::LineFilter::Karaoke, kara_lbl, "view/filter/karaoke"),
                            ] {
                                let mut chk = cur_filter == flt;
                                if styled_menu_checkbox_w(
                                    ui,
                                    tex_id,
                                    None,
                                    &mut chk,
                                    lbl,
                                    true,
                                    Some(sub_w),
                                )
                                .0
                                {
                                    cmd_to_run = Some(cmd);
                                    ui.close();
                                }
                            }
                        },
                    );

                    ui.separator();

                    // Group 3: Command Palette..., Hotkeys, Preferences
                    let cp_lbl = self
                        .catalog
                        .get("menu-view-command-palette")
                        .unwrap_or("Command Palette...");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        None,
                        cp_lbl,
                        "Ctrl+Shift+P",
                        true,
                        view_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("app/command_palette");
                        ui.close();
                    }
                    let hk_lbl = self
                        .catalog
                        .get("menu-view-hotkeys")
                        .unwrap_or("Hotkeys");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::Hotkeys),
                        hk_lbl,
                        "",
                        true,
                        view_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("app/hotkeys");
                        ui.close();
                    }
                    let opt_lbl = self
                        .catalog
                        .get("menu-view-options")
                        .unwrap_or("Preferences");
                    if styled_menu_item_w(
                        ui,
                        tex_id,
                        Some(MenuIcon::Preferences),
                        opt_lbl,
                        "Alt+O",
                        true,
                        view_inner_w,
                    )
                    .clicked()
                    {
                        cmd_to_run = Some("app/options");
                        ui.close();
                    }
                    });
                })
                .response
                .rect,
            );

            // 9. HELP MENU
            self.menu_bar_btn_rects[8] = Some(
                ui.menu_button(self.cached_menu_labels.title(8), |ui| {
                let pal = Arc::clone(&self.cached_palette);
                wrap_top_menu_popup(ui, &pal, top_menu_space, |ui| {
                ui.set_min_width(help_inner_w);
                ui.set_max_width(help_inner_w);
                ui.spacing_mut().item_spacing.y = 1.0;
                let tex_id = Some(self.file_menu.ensure_menu_icon_atlas(ui, theme_rev, &pal));
                let topics_lbl = self
                    .catalog
                    .get("menu-help-topics")
                    .unwrap_or("Help Topics");
                styled_submenu_button_w(
                    ui,
                    &pal,
                    tex_id,
                    Some(MenuIcon::HelpTopics),
                    topics_lbl,
                    true,
                    Some(help_inner_w),
                    |ui| {
                    let ov_lbl = self
                        .catalog
                        .get("menu-help-topic-overview")
                        .unwrap_or("Overview");
                    let kt_lbl = self
                        .catalog
                        .get("menu-help-topic-karaoke")
                        .unwrap_or("Karaoke Templater");
                    let sub_w = tight_submenu_inner_w(ui, &[ov_lbl, kt_lbl], false);
                    ui.set_min_width(sub_w);
                    ui.set_max_width(sub_w);
                    ui.spacing_mut().item_spacing.y = 1.0;
                    for (topic, lbl, ic) in [
                        (HelpTopic::Overview, ov_lbl, MenuIcon::HelpOverview),
                        (HelpTopic::KaraokeTemplater, kt_lbl, MenuIcon::KaraokeTemplater),
                    ] {
                        if styled_menu_item_w(ui, tex_id, Some(ic), lbl, "", true, sub_w).clicked() {
                            next_help = Some(topic);
                            ui.close();
                        }
                    }
                });
                let log_lbl = self.catalog.get("log-title").unwrap_or("Event Log");
                if styled_menu_item_w(
                    ui,
                    tex_id,
                    Some(MenuIcon::EventLog),
                    log_lbl,
                    "",
                    true,
                    help_inner_w,
                )
                .clicked()
                {
                    cmd_to_run = Some("app/log");
                    ui.close();
                }
                ui.separator();
                let upd_lbl = self
                    .catalog
                    .get("menu-help-check-updates")
                    .unwrap_or("Check for Updates...");
                if styled_menu_item_w(
                    ui,
                    tex_id,
                    Some(MenuIcon::CheckUpdates),
                    upd_lbl,
                    "",
                    true,
                    help_inner_w,
                )
                .clicked()
                {
                    cmd_to_run = Some("app/check_updates");
                    ui.close();
                }
                let about_lbl = self.catalog.get("menu-help-about").unwrap_or("About");
                if styled_menu_item_w(
                    ui,
                    tex_id,
                    Some(MenuIcon::About),
                    about_lbl,
                    "",
                    true,
                    help_inner_w,
                )
                .clicked()
                {
                    cmd_to_run = Some("app/about");
                    ui.close();
                }
                });
            })
            .response
            .rect,
        );

            if !recent_submenu_open && !recent_host_menu_open {
                self.file_menu.end_recent_probe_session();
            }
            if let Some(topic) = next_help {
                self.dialogs.open = Some(ActiveDialog::Help(topic));
            }
            if let Some(spec) = next_theme {
                self.set_theme(spec);
            }
            if let Some(loc) = next_locale {
                self.set_locale(loc);
            }
            if let Some((kind, path, exists)) = recent_clicked {
                if exists {
                    match kind {
                        RecentMenuKind::Subtitle => {
                            self.file_menu.pending_recent_open = Some(path);
                            if !self.try_handle_file_menu_command("subtitle/open/recent") {
                                self.pending_commands
                                    .push("subtitle/open/recent".to_owned());
                            }
                        }
                        RecentMenuKind::Video => {
                            self.file_menu.pending_recent_video_open = Some(path);
                            self.pending_commands.push("video/open/recent".to_owned());
                        }
                        RecentMenuKind::Timecodes if self.hosted_by_app_core => {
                            self.file_menu.pending_recent_timecodes_open = Some(path);
                            self.pending_commands.push("video/timecodes/open/recent".to_owned());
                        }
                        RecentMenuKind::Timecodes => {
                            if let Err(err) = self.open_timecodes_from_path(&path) {
                                self.status_message.clone_from(&err);
                                self.pending_error = Some(err);
                            }
                        }
                        RecentMenuKind::Keyframes if self.hosted_by_app_core => {
                            self.file_menu.pending_recent_keyframes_open = Some(path);
                            self.pending_commands.push("video/keyframes/open/recent".to_owned());
                        }
                        RecentMenuKind::Keyframes => {
                            if let Err(err) = self.open_keyframes_from_path(&path) {
                                self.status_message.clone_from(&err);
                                self.pending_error = Some(err);
                            }
                        }
                        RecentMenuKind::Audio => {
                            self.file_menu.pending_recent_audio_open = Some(path);
                            self.pending_commands.push("audio/open/recent".to_owned());
                        }
                    }
                } else {
                    match kind {
                        RecentMenuKind::Subtitle => self.file_menu.remove_recent(&path),
                        RecentMenuKind::Video => self.file_menu.remove_recent_video(&path),
                        RecentMenuKind::Timecodes => self.file_menu.remove_recent_timecodes(&path),
                        RecentMenuKind::Keyframes => self.file_menu.remove_recent_keyframes(&path),
                        RecentMenuKind::Audio => self.file_menu.remove_recent_audio(&path),
                    }
                    let path_str = path.display().to_string();
                    let fallback = format!("File not found on disk: {path_str}");
                    self.set_status_localized(
                        "menu-file-recent-missing",
                        &[("path", &path_str)],
                        &fallback,
                    );
                }
            }
            if sort_second_clicked {
                self.sort_from_second_menu = true;
            }
            if let Some(cmd) = cmd_to_run
                && !self.try_handle_file_menu_command(cmd)
            {
                self.execute_command(cmd);
            }
            if let Some(macro_id) = chosen_auto_macro {
                self.pending_automation_macro_id = Some(macro_id);
                self.execute_command("automation/run_macro");
            }
        });
        });
    }
}

const MAX_AUTO_MENU_DEPTH: usize = 8;

enum AutoMenuNode<'a> {
    Submenu {
        label: &'a str,
        children: Vec<AutoMenuNode<'a>>,
    },
    Leaf {
        label: Cow<'a, str>,
        entry: &'a crate::AutomationMenuEntry,
    },
}

fn insert_auto_menu_path<'a>(
    mut cur: &mut Vec<AutoMenuNode<'a>>,
    menu_path: &'a str,
    entry: &'a crate::AutomationMenuEntry,
) {
    let mut depth = 0usize;
    let mut rest = menu_path.trim_matches('/');
    loop {
        if rest.is_empty() {
            cur.push(AutoMenuNode::Leaf {
                label: Cow::Borrowed(menu_path),
                entry,
            });
            return;
        }
        if depth >= MAX_AUTO_MENU_DEPTH {
            cur.push(AutoMenuNode::Leaf {
                label: Cow::Borrowed(rest),
                entry,
            });
            return;
        }
        let Some(slash) = rest.find('/') else {
            cur.push(AutoMenuNode::Leaf {
                label: Cow::Borrowed(rest.trim()),
                entry,
            });
            return;
        };
        let head = rest[..slash].trim();
        let after = rest[slash + 1..].trim_start_matches('/');
        if after.is_empty() {
            cur.push(AutoMenuNode::Leaf {
                label: Cow::Borrowed(if head.is_empty() { menu_path } else { head }),
                entry,
            });
            return;
        }
        if head.is_empty() {
            rest = after;
            continue;
        }
        let pos = if let Some(existing) = cur
            .iter()
            .position(|n| matches!(n, AutoMenuNode::Submenu { label, .. } if *label == head))
        {
            existing
        } else {
            cur.push(AutoMenuNode::Submenu {
                label: head,
                children: Vec::new(),
            });
            cur.len() - 1
        };
        match &mut cur[pos] {
            AutoMenuNode::Submenu { children, .. } => {
                cur = children;
                rest = after;
                depth += 1;
            }
            AutoMenuNode::Leaf { .. } => return,
        }
    }
}

fn render_auto_menu_nodes(
    ui: &mut Ui,
    pal: &theme::Palette,
    tex_id: Option<TextureId>,
    nodes: &[AutoMenuNode<'_>],
    chosen: &mut Option<String>,
) {
    for node in nodes {
        match node {
            AutoMenuNode::Submenu { label, children } => {
                styled_submenu_button(ui, pal, tex_id, None, label, true, |ui| {
                    ui.set_min_width(210.0);
                    ui.spacing_mut().item_spacing.y = 1.0;
                    render_auto_menu_nodes(ui, pal, tex_id, children, chosen);
                });
            }
            AutoMenuNode::Leaf { label, entry } => {
                let mut resp =
                    styled_menu_item(ui, tex_id, None, label.as_ref(), "", entry.enabled);
                if !entry.description.is_empty() {
                    resp = resp.on_hover_text(&entry.description);
                }
                if resp.clicked() {
                    *chosen = Some(entry.macro_id.clone());
                    ui.close();
                }
            }
        }
    }
}

fn render_automation_macro_menu_tree(
    ui: &mut Ui,
    pal: &theme::Palette,
    tex_id: Option<TextureId>,
    entries: &[crate::AutomationMenuEntry],
    chosen: &mut Option<String>,
) {
    let mut roots = Vec::with_capacity(entries.len());
    for entry in entries.iter().filter(|e| !e.is_bundled) {
        insert_auto_menu_path(&mut roots, &entry.menu_path, entry);
    }
    render_auto_menu_nodes(ui, pal, tex_id, &roots, chosen);
}

#[cfg(test)]
mod w19_n23_menus_tests {
    use super::*;

    fn collect_shapes_recursive(
        clipped: &[egui::epaint::ClippedShape],
        rects_alpha64: &mut usize,
        line_segments: &mut usize,
    ) {
        fn visit(shape: &egui::Shape, rects_alpha64: &mut usize, line_segments: &mut usize) {
            match shape {
                egui::Shape::Rect(r) => {
                    if r.fill.a() == 64 {
                        *rects_alpha64 += 1;
                    }
                }
                egui::Shape::LineSegment { .. } => {
                    *line_segments += 1;
                }
                egui::Shape::Vec(v) => {
                    for s in v {
                        visit(s, rects_alpha64, line_segments);
                    }
                }
                _ => {}
            }
        }
        for cs in clipped {
            visit(&cs.shape, rects_alpha64, line_segments);
        }
    }

    #[test]
    fn w19_n23_language_flag_checkbox_draws_only_tick_no_icon_frame() {
        let ctx = egui::Context::default();
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let mut chk = true;
                let _ = styled_menu_checkbox_w(
                    ui,
                    Some(TextureId::Managed(0)),
                    Some(MenuIcon::LanguageEnglish),
                    &mut chk,
                    "English",
                    true,
                    Some(180.0),
                );
            });
        });
        let mut rects_alpha64 = 0usize;
        let mut line_segments = 0usize;
        out.textures_delta.clear();
        collect_shapes_recursive(&out.shapes, &mut rects_alpha64, &mut line_segments);
        assert_eq!(
            rects_alpha64, 0,
            "Language flag menu row must not draw a selection frame around the flag icon"
        );
        assert!(
            line_segments >= 2,
            "Language flag menu row must still draw the tick on the right"
        );
    }

    #[test]
    fn w19_n23_elide_never_splits_combining_marks_vs_or_zwj() {
        let ctx = egui::Context::default();
        // NFD Vietnamese: "Tie\u{0302}\u{0301}ng Vie\u{0323}\u{0302}t"
        let nfd_vi = "Tie\u{0302}\u{0301}ng Vie\u{0323}\u{0302}t da\u{0300}i qua\u{0301} mu\u{031B}\u{0301}c";
        let vs_str = "A\u{FE0F}B\u{FE0F}C\u{FE0F}D\u{FE0F}E\u{FE0F}F\u{FE0F}G\u{FE0F}H\u{FE0F}";
        let zwj_str = "a\u{200D}b a\u{200D}b a\u{200D}b a\u{200D}b a\u{200D}b";

        let mut out2 = ctx.run_ui(egui::RawInput::default(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let painter = ui.painter();
                let font_id = TextStyle::Button.resolve(ui.style());
                let col = Color32::WHITE;
                for &middle in &[false, true] {
                    for w_step in 10..=160 {
                        let max_w = w_step as f32;
                        for &(name, sample) in &[
                            ("nfd_vi", nfd_vi),
                            ("vs", vs_str),
                            ("zwj", zwj_str),
                        ] {
                            let (galley, elided) = elide_label_to_width_uncached(
                                painter, sample, &font_id, col, max_w, middle,
                            );
                            if !elided {
                                continue;
                            }
                            let text = galley.text();
                            let Some(ell_idx) = text.find('…') else {
                                continue;
                            };
                            let prefix = &text[..ell_idx];
                            let suffix = &text[ell_idx + '…'.len_utf8()..];
                            // Prefix must not end with ZWJ
                            assert!(
                                !prefix.ends_with('\u{200D}'),
                                "{name} (middle={middle}, w={max_w}) cut right after ZWJ: {text:?}"
                            );
                            // In sample, the char immediately following prefix must not be combining mark or VS
                            if let Some(next_ch) = sample[prefix.len()..].chars().next() {
                                assert!(
                                    !('\u{0300}'..='\u{036F}').contains(&next_ch)
                                        && !('\u{FE00}'..='\u{FE0F}').contains(&next_ch),
                                    "{name} (middle={middle}, w={max_w}) split before combining/VS U+{:04X}: {text:?}",
                                    next_ch as u32
                                );
                            }
                            // Suffix must not start with combining mark, VS, or ZWJ
                            if let Some(first_suf) = suffix.chars().next() {
                                assert!(
                                    !('\u{0300}'..='\u{036F}').contains(&first_suf)
                                        && !('\u{FE00}'..='\u{FE0F}').contains(&first_suf)
                                        && first_suf != '\u{200D}',
                                    "{name} (middle={middle}, w={max_w}) suffix starts with U+{:04X}: {text:?}",
                                    first_suf as u32
                                );
                            }
                        }
                    }
                }
            });
        });
        out2.textures_delta.clear();
    }
}
