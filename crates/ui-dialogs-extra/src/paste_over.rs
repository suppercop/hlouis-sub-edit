//! Aegisub Paste-Over dialog (`src/dialog_paste_over.cpp`) backed by [`edit_ops::PasteOverMask`].

use edit_ops::PasteOverMask;
use egui::{Color32, Galley, Role, Sense, TextStyle, Ui, Vec2, WidgetInfo};
use i18n_catalog::{Catalog, Locale};
use std::cell::RefCell;
use std::fmt::Write as _;
use std::sync::Arc;
use ui_theme::GalleyEpoch;

/// Outcome emitted by [`show_paste_over`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasteOverAction {
    None,
    Apply(PasteOverMask),
    Cancel,
}

/// Persistent UI state for the Paste-Over dialog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PasteOverState {
    pub mask: PasteOverMask,
}

impl Default for PasteOverState {
    fn default() -> Self {
        Self {
            mask: PasteOverMask::text_only(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct StaticPasteKey {
    epoch: u64,
    locale: Locale,
    body_size_bits: u32,
    btn_size_bits: u32,
    strong_color: Color32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct SummaryKey {
    epoch: u64,
    locale: Locale,
    small_size_bits: u32,
    weak_color: Color32,
    clipboard_line_count: usize,
    selected_line_count: usize,
}

struct StaticPasteGalleys {
    heading: Arc<Galley>,
    kind: Arc<Galley>,
    layer: Arc<Galley>,
    start: Arc<Galley>,
    end: Arc<Galley>,
    style: Arc<Galley>,
    actor: Arc<Galley>,
    margin_l: Arc<Galley>,
    margin_r: Arc<Galley>,
    margin_v: Arc<Galley>,
    effect: Arc<Galley>,
    text: Arc<Galley>,
    btn_all: Arc<Galley>,
    btn_none: Arc<Galley>,
    btn_times: Arc<Galley>,
    btn_text: Arc<Galley>,
    btn_ok: Arc<Galley>,
    btn_cancel: Arc<Galley>,
}

#[derive(Default)]
struct PasteOverUiCache {
    epoch: GalleyEpoch,
    static_key: Option<StaticPasteKey>,
    statics: Option<StaticPasteGalleys>,
    summary_key: Option<SummaryKey>,
    summary: Option<Arc<Galley>>,
    summary_buf: String,
    clip_buf: String,
    sel_buf: String,
}

thread_local! {
    static PASTE_OVER_UI_CACHE: RefCell<PasteOverUiCache> =
        RefCell::new(PasteOverUiCache::default());
}

fn build_static_paste_galleys(
    mut layout: impl FnMut(&str, &egui::FontId, Color32) -> Arc<Galley>,
    catalog: &Catalog,
    body_font: &egui::FontId,
    btn_font: &egui::FontId,
    strong_color: Color32,
) -> StaticPasteGalleys {
    let mut build = |key: &str, fb: &str, font: &egui::FontId, col: Color32| {
        layout(catalog.get(key).unwrap_or(fb), font, col)
    };
    let ph = Color32::PLACEHOLDER;
    StaticPasteGalleys {
        heading: build(
            "dlg-paste-over-heading",
            "Select fields to overwrite from clipboard:",
            body_font,
            strong_color,
        ),
        kind: build("dlg-paste-over-kind", "Comment / Dialogue", body_font, ph),
        layer: build("dlg-paste-over-layer", "Layer", body_font, ph),
        start: build("dlg-paste-over-start", "Start Time", body_font, ph),
        end: build("dlg-paste-over-end", "End Time", body_font, ph),
        style: build("dlg-paste-over-style", "Style", body_font, ph),
        actor: build("dlg-paste-over-actor", "Actor", body_font, ph),
        margin_l: build("dlg-paste-over-margin-l", "Margin Left", body_font, ph),
        margin_r: build("dlg-paste-over-margin-r", "Margin Right", body_font, ph),
        margin_v: build("dlg-paste-over-margin-v", "Margin Vertical", body_font, ph),
        effect: build("dlg-paste-over-effect", "Effect", body_font, ph),
        text: build("dlg-paste-over-text", "Text", body_font, ph),
        btn_all: build("dlg-paste-over-btn-all", "All", btn_font, ph),
        btn_none: build("dlg-paste-over-btn-none", "None", btn_font, ph),
        btn_times: build("dlg-paste-over-btn-times", "Times", btn_font, ph),
        btn_text: build("dlg-paste-over-btn-text", "Text", btn_font, ph),
        btn_ok: build("btn-ok", "OK", btn_font, ph),
        btn_cancel: build("btn-cancel", "Cancel", btn_font, ph),
    }
}

impl PasteOverUiCache {
    fn sync(
        &mut self,
        ui: &Ui,
        clipboard_line_count: usize,
        selected_line_count: usize,
        catalog: &Catalog,
    ) {
        let epoch_gen = self.epoch.sync(ui.ctx());
        let style = ui.style();
        let body_font = TextStyle::Body.resolve(style);
        let small_font = TextStyle::Small.resolve(style);
        let btn_font = TextStyle::Button.resolve(style);
        let visuals = ui.visuals();
        let strong_color = visuals.strong_text_color();
        let weak_color = visuals.weak_text_color();

        let sk = StaticPasteKey {
            epoch: epoch_gen,
            locale: catalog.locale(),
            body_size_bits: body_font.size.to_bits(),
            btn_size_bits: btn_font.size.to_bits(),
            strong_color,
        };
        let sum_k = SummaryKey {
            epoch: epoch_gen,
            locale: catalog.locale(),
            small_size_bits: small_font.size.to_bits(),
            weak_color,
            clipboard_line_count,
            selected_line_count,
        };
        let static_dirty = self.static_key != Some(sk) || self.statics.is_none();
        let summary_dirty = self.summary_key != Some(sum_k) || self.summary.is_none();
        if !static_dirty && !summary_dirty {
            return;
        }

        ui.ctx().fonts_mut(|f| {
            if static_dirty {
                self.statics = Some(build_static_paste_galleys(
                    |text, font, color| f.layout_no_wrap(text.to_owned(), font.clone(), color),
                    catalog,
                    &body_font,
                    &btn_font,
                    strong_color,
                ));
                self.static_key = Some(sk);
            }
            if summary_dirty {
                self.clip_buf.clear();
                self.sel_buf.clear();
                let _ = write!(self.clip_buf, "{clipboard_line_count}");
                let _ = write!(self.sel_buf, "{selected_line_count}");
                self.summary_buf.clear();
                if !catalog.format_into(
                    "dlg-paste-over-summary",
                    &[("clipboard", &self.clip_buf), ("selected", &self.sel_buf)],
                    &mut self.summary_buf,
                ) {
                    let _ = write!(
                        self.summary_buf,
                        "Clipboard: {clipboard_line_count} line(s) | Target selection: {selected_line_count} line(s)"
                    );
                }
                self.summary = Some(f.layout_no_wrap(
                    self.summary_buf.clone(),
                    small_font.clone(),
                    weak_color,
                ));
                self.summary_key = Some(sum_k);
            }
        });
    }
}

#[inline]
fn paint_galley_label(ui: &mut Ui, galley: &Arc<Galley>, color: Color32) {
    let (rect, resp) = ui.allocate_exact_size(galley.size(), Sense::hover());
    resp.widget_info(|| WidgetInfo::labeled(Role::Label, true, galley.text()));
    if ui.is_rect_visible(rect) {
        ui.painter().galley(rect.min, Arc::clone(galley), color);
    }
}

fn fast_checkbox(ui: &mut Ui, checked: &mut bool, galley: &Arc<Galley>) {
    let icon_w = ui.spacing().icon_width;
    let icon_gap = ui.spacing().icon_spacing;
    let size = Vec2::new(
        icon_w + icon_gap + galley.size().x,
        galley
            .size()
            .y
            .max(icon_w)
            .max(ui.spacing().interact_size.y),
    );
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    if resp.clicked() {
        *checked = !*checked;
    }
    resp.widget_info(|| {
        WidgetInfo::selected(Role::CheckBox, ui.is_enabled(), *checked, galley.text())
    });
    if ui.is_rect_visible(rect) {
        let visuals = ui.style().interact(&resp);
        let painter = ui.painter();
        let box_rect = egui::Rect::from_center_size(
            egui::pos2(rect.min.x + icon_w * 0.5, rect.center().y),
            Vec2::splat(icon_w),
        );
        painter.rect(
            box_rect,
            visuals.corner_radius,
            visuals.bg_fill,
            visuals.bg_stroke,
            egui::StrokeKind::Inside,
        );
        if *checked {
            let s = box_rect.shrink(3.0);
            painter.line_segment(
                [
                    egui::pos2(s.min.x, s.center().y),
                    egui::pos2(s.center().x - 1.0, s.max.y),
                ],
                visuals.fg_stroke,
            );
            painter.line_segment(
                [
                    egui::pos2(s.center().x - 1.0, s.max.y),
                    egui::pos2(s.max.x, s.min.y),
                ],
                visuals.fg_stroke,
            );
        }
        let text_pos = egui::pos2(
            rect.min.x + icon_w + icon_gap,
            rect.center().y - galley.size().y * 0.5,
        );
        painter.galley(text_pos, Arc::clone(galley), visuals.text_color());
    }
}

#[inline]
fn fast_button(ui: &mut Ui, galley: &Arc<Galley>) -> bool {
    let pad = ui.spacing().button_padding;
    let size = Vec2::new(
        galley.size().x + pad.x * 2.0,
        (galley.size().y + pad.y * 2.0).max(ui.spacing().interact_size.y),
    );
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    resp.widget_info(|| WidgetInfo::labeled(Role::Button, ui.is_enabled(), galley.text()));
    if ui.is_rect_visible(rect) {
        let visuals = ui.style().interact(&resp);
        let painter = ui.painter();
        painter.rect(
            rect,
            visuals.corner_radius,
            visuals.weak_bg_fill,
            visuals.bg_stroke,
            egui::StrokeKind::Inside,
        );
        let pos = egui::pos2(
            rect.center().x - galley.size().x * 0.5,
            rect.center().y - galley.size().y * 0.5,
        );
        painter.galley(pos, Arc::clone(galley), visuals.text_color());
    }
    resp.clicked()
}

fn show_paste_over_fields(ui: &mut Ui, mask: &mut PasteOverMask, st: &StaticPasteGalleys) {
    let gap = ui.spacing().item_spacing.x;
    let col_w = ((ui.available_width() - gap) * 0.5).max(140.0);
    ui.horizontal_top(|ui| {
        ui.vertical(|ui| {
            ui.set_width(col_w);
            fast_checkbox(ui, &mut mask.kind, &st.kind);
            fast_checkbox(ui, &mut mask.layer, &st.layer);
            fast_checkbox(ui, &mut mask.start, &st.start);
            fast_checkbox(ui, &mut mask.end, &st.end);
            fast_checkbox(ui, &mut mask.style, &st.style);
            fast_checkbox(ui, &mut mask.name, &st.actor);
        });
        ui.vertical(|ui| {
            ui.set_width(col_w);
            fast_checkbox(ui, &mut mask.margin_l, &st.margin_l);
            fast_checkbox(ui, &mut mask.margin_r, &st.margin_r);
            fast_checkbox(ui, &mut mask.margin_v, &st.margin_v);
            fast_checkbox(ui, &mut mask.effect, &st.effect);
            fast_checkbox(ui, &mut mask.text, &st.text);
        });
    });
}

/// Renders the Paste-Over dialog into `ui`.
pub fn show_paste_over(
    ui: &mut Ui,
    state: &mut PasteOverState,
    clipboard_line_count: usize,
    selected_line_count: usize,
    catalog: &Catalog,
) -> PasteOverAction {
    PASTE_OVER_UI_CACHE.with(|cell| {
        let mut cache = cell.borrow_mut();
        cache.sync(ui, clipboard_line_count, selected_line_count, catalog);
        let (Some(st), Some(sum_g)) = (cache.statics.as_ref(), cache.summary.as_ref()) else {
            return PasteOverAction::None;
        };

        let mut action = PasteOverAction::None;
        let weak_color = ui.visuals().weak_text_color();
        let hud_colors = crate::hud::hud_colors_from_visuals(ui.visuals());
        let popup_was_open = egui::Popup::is_any_open(ui.ctx());
        let a11y = cfg!(debug_assertions) || ui.ctx().has_accesskit_node(egui::accesskit_root_id());
        let avail_w = ui.available_width();

        let bg_slot = ui.painter().add(egui::Shape::Noop);
        let top = ui.cursor().min;
        ui.add_space(4.0);
        let _ = crate::hud::fast_paint_visuals_section_header(ui, &st.heading, &hud_colors, a11y);
        paint_galley_label(ui, sum_g, weak_color);
        ui.add_space(4.0);
        show_paste_over_fields(ui, &mut state.mask, st);
        ui.add_space(4.0);
        let card_rect = egui::Rect::from_min_max(
            top - Vec2::new(4.0, 0.0),
            egui::pos2(top.x + avail_w, ui.cursor().min.y),
        );
        crate::hud::finish_no_alloc_card_slot(ui, bg_slot, card_rect, &hud_colors, 4.0);

        ui.add_space(6.0);
        ui.horizontal(|ui| {
            if fast_button(ui, &st.btn_all) {
                state.mask = PasteOverMask::all();
            }
            if fast_button(ui, &st.btn_none) {
                state.mask = PasteOverMask::none();
            }
            if fast_button(ui, &st.btn_times) {
                state.mask = PasteOverMask::times_only();
            }
            if fast_button(ui, &st.btn_text) {
                state.mask = PasteOverMask::text_only();
            }
        });

        let can_apply = clipboard_line_count > 0
            && selected_line_count > 0
            && state.mask != PasteOverMask::none();
        ui_theme::fast_dialog_footer_right(ui, &[&st.btn_ok, &st.btn_cancel], |ui| {
            if ui_theme::fast_dialog_button(ui, can_apply, &st.btn_ok, true).clicked() {
                action = PasteOverAction::Apply(state.mask);
            }
            if ui_theme::fast_dialog_button(ui, true, &st.btn_cancel, false).clicked() {
                action = PasteOverAction::Cancel;
            }
        });

        if action == PasteOverAction::None && can_apply {
            let non_text_focused =
                ui.ctx().memory(|m| m.focused().is_some()) && !ui.ctx().egui_wants_keyboard_input();
            if !non_text_focused
                && ui_theme::modal::consume_dialog_key(ui, popup_was_open, egui::Key::Enter)
            {
                action = PasteOverAction::Apply(state.mask);
            }
        }

        action
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable;
    use std::cell::Cell;
    use std::rc::Rc;

    #[test]
    fn paste_over_cache_updates_on_counts_and_locale_switch_and_applies_presets() {
        let clip_n = Rc::new(Cell::new(0usize));
        let sel_n = Rc::new(Cell::new(3usize));
        let locale = Rc::new(Cell::new(Locale::En));
        let st_rc = Rc::new(RefCell::new((
            PasteOverState::default(),
            PasteOverAction::None,
        )));

        let clip_ui = Rc::clone(&clip_n);
        let sel_ui = Rc::clone(&sel_n);
        let loc_ui = Rc::clone(&locale);
        let st_ui = Rc::clone(&st_rc);
        let cat_en = Catalog::for_locale(Locale::En);
        let cat_vi = Catalog::for_locale(Locale::Vi);
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
        let mut inited = false;

        let mut harness = Harness::builder()
            .with_size(Vec2::new(420.0, 320.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                if !inited {
                    ui.ctx().set_fonts(fonts.clone());
                    inited = true;
                }
                let mut g = st_ui.borrow_mut();
                let (ref mut po, ref mut act) = *g;
                let cat = match loc_ui.get() {
                    Locale::Vi => &cat_vi,
                    Locale::En => &cat_en,
                };
                let res = show_paste_over(ui, po, clip_ui.get(), sel_ui.get(), cat);
                if res != PasteOverAction::None {
                    *act = res;
                }
            });
        harness.run();

        // When clipboard_line_count == 0, OK is disabled and does not emit Apply.
        harness.get_by_label("OK").click();
        harness.run();
        assert_eq!(st_rc.borrow().1, PasteOverAction::None);

        // Switching counts refreshes summary galley and enables OK.
        clip_n.set(4);
        sel_n.set(7);
        harness.run();
        assert!(harness.query_by_label_contains("4").is_some());
        assert!(harness.query_by_label_contains("7").is_some());

        harness.get_by_label("All").click();
        harness.run();
        assert_eq!(st_rc.borrow().0.mask, PasteOverMask::all());

        // Switching locale invalidates cached galleys with zero stale English labels.
        locale.set(Locale::Vi);
        harness.run();
        assert!(harness.query_by_label("All").is_none());
        assert!(harness.query_by_label("Giờ bắt đầu").is_some());
    }
}
