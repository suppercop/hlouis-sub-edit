//! Second-subtitle panel rendered above the main edit box.
//!
//! Displays matched second-subtitle line(s) (`"start -> end"`, `"{n} CPS"`, and text in muted
//! `palette.text_secondary`, or `"—"` in `palette.text_disabled` when unmatched), action buttons
//! with shortcut hints, and in Mode B (`SecondSubMode::Editable`) the `Use main timing` button
//! plus a clearly highlighted `Main` / `Second` edit-target switch.
//!
//! Pre-shaped `egui::Galley`s are cached behind a [`ui_theme::GalleyEpoch`] generation key so
//! steady-state frames perform zero heap allocations for panel data and text formatting.

use ass_core::ScriptFile;
use egui::{Color32, CornerRadius, FontId, Frame, Galley, Margin, Stroke, Ui, Vec2};
use i18n_catalog::{Catalog, Locale};
use second_sub::{
    CachedMatchRow, EditTarget, SecondSubController, SecondSubMode, SecondSubPanelCache,
};
use std::sync::{Arc, LazyLock};
use theme::Palette;
use ui_theme::rgba;

static DEFAULT_EN_CATALOG: LazyLock<Catalog> = LazyLock::new(|| Catalog::for_locale(Locale::En));

/// User action emitted by [`show_second_sub_panel`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SecondSubPanelAction {
    #[default]
    None,
    CopyText,
    UseSecondTiming,
    UseMainTiming,
    SetEditTarget(EditTarget),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RowGalleyKey {
    main_row: Option<usize>,
    main_non_text_rev: u64,
    second_commit_id: u64,
    index_rev: u64,
    cache_gen: u64,
    mode: SecondSubMode,
    edit_target: EditTarget,
    generation: u64,
    text_secondary_rgba: u32,
    wrap_width_bits: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ChromeGalleyKey {
    generation: u64,
    locale: u8,
    text_primary_rgba: u32,
    text_secondary_rgba: u32,
    text_disabled_rgba: u32,
    selection_text_rgba: u32,
}

#[derive(Clone)]
struct CachedRowGalley {
    time: Arc<Galley>,
    cps: Arc<Galley>,
    text: Arc<Galley>,
}

impl std::fmt::Debug for CachedRowGalley {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CachedRowGalley").finish_non_exhaustive()
    }
}

#[derive(Clone)]
struct CachedChromeGalleys {
    key: ChromeGalleyKey,
    no_match: Arc<Galley>,
    copy_enabled: Arc<Galley>,
    copy_disabled: Arc<Galley>,
    use_second_enabled: Arc<Galley>,
    use_second_disabled: Arc<Galley>,
    use_main_enabled: Arc<Galley>,
    use_main_disabled: Arc<Galley>,
    target_main_active: Arc<Galley>,
    target_main_inactive: Arc<Galley>,
    target_second_active: Arc<Galley>,
    target_second_inactive: Arc<Galley>,
}

impl std::fmt::Debug for CachedChromeGalleys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CachedChromeGalleys")
            .field("key", &self.key)
            .finish_non_exhaustive()
    }
}

/// Persistent UI state for the second-subtitle strip above the edit box.
///
/// Holds [`SecondSubPanelCache`] plus cached pre-shaped `egui::Galley`s keyed by
/// [`ui_theme::GalleyEpoch`] generation, palette colours, and cache inputs so steady-state
/// frames perform zero heap allocations for panel data and text formatting.
#[derive(Debug, Clone)]
pub struct SecondSubPanelState {
    pub cache: SecondSubPanelCache,
    galley_epoch: ui_theme::GalleyEpoch,
    chrome_galleys: Option<CachedChromeGalleys>,
    row_galley_key: Option<RowGalleyKey>,
    row_galleys: Vec<CachedRowGalley>,
}

impl Default for SecondSubPanelState {
    fn default() -> Self {
        Self::new()
    }
}

impl SecondSubPanelState {
    /// Creates an empty panel state with pre-reserved scratch capacity.
    #[must_use]
    pub fn new() -> Self {
        Self {
            cache: SecondSubPanelCache::new(),
            galley_epoch: ui_theme::GalleyEpoch::default(),
            chrome_galleys: None,
            row_galley_key: None,
            row_galleys: Vec::with_capacity(4),
        }
    }

    /// Invalidates both the match cache and cached galleys.
    pub fn clear(&mut self) {
        self.cache.clear();
        self.chrome_galleys = None;
        self.row_galley_key = None;
        self.row_galleys.clear();
    }

    /// Returns the currently cached matched rows (zero heap allocations).
    #[inline]
    #[must_use]
    pub fn rows(&self) -> &[CachedMatchRow] {
        self.cache.rows()
    }

    /// Returns `true` if at least one second-subtitle line matched the active main line.
    #[inline]
    #[must_use]
    pub fn has_match(&self) -> bool {
        !self.cache.rows().is_empty()
    }
}

#[inline]
const fn rgba_u32(c: theme::Rgba8) -> u32 {
    u32::from_le_bytes([c.r, c.g, c.b, c.a])
}

fn layout_no_wrap(ui: &Ui, text: &str, font_id: FontId, color: Color32) -> Arc<Galley> {
    ui.fonts_mut(|f| f.layout_no_wrap(text.to_owned(), font_id, color))
}

fn layout_wrapped(
    ui: &Ui,
    text: &str,
    font_id: FontId,
    color: Color32,
    wrap_width: f32,
) -> Arc<Galley> {
    ui.fonts_mut(|f| f.layout(text.to_owned(), font_id, color, wrap_width))
}

fn resolve_label<'a>(
    catalog: &'a Catalog,
    key: &str,
    menu_fallback_key: &str,
    en_fallback: &'a str,
) -> &'a str {
    if let Some(s) = catalog.get(key) {
        return s;
    }
    if catalog.locale() != Locale::En
        && let Some(s) = catalog.get(menu_fallback_key)
    {
        return s;
    }
    en_fallback
}

fn resolve_target_label<'a>(
    catalog: &'a Catalog,
    key: &str,
    shared_key: &str,
    fallback: &'a str,
) -> &'a str {
    catalog
        .get(key)
        .or_else(|| catalog.get(shared_key))
        .unwrap_or(fallback)
}

fn ensure_chrome_galleys<'a>(
    ui: &Ui,
    slot: &'a mut Option<CachedChromeGalleys>,
    generation: u64,
    palette: &Palette,
    catalog: &Catalog,
) -> &'a CachedChromeGalleys {
    let key = ChromeGalleyKey {
        generation,
        locale: catalog.locale() as u8,
        text_primary_rgba: rgba_u32(palette.text_primary),
        text_secondary_rgba: rgba_u32(palette.text_secondary),
        text_disabled_rgba: rgba_u32(palette.text_disabled),
        selection_text_rgba: rgba_u32(palette.selection_text),
    };
    let needs_rebuild = !matches!(slot, Some(c) if c.key == key);
    if needs_rebuild {
        let primary = rgba(palette.text_primary);
        let secondary = rgba(palette.text_secondary);
        let disabled = rgba(palette.text_disabled);
        let sel_text = rgba(palette.selection_text);
        let copy_lbl = resolve_label(
            catalog,
            "second-panel-copy-text",
            "menu-sub-second-copy-text",
            "Copy text",
        );
        let use_sec_lbl = resolve_label(
            catalog,
            "second-panel-use-second",
            "menu-sub-second-use-second-timing",
            "Use 2nd timing",
        );
        let use_main_lbl = resolve_label(
            catalog,
            "second-panel-use-main",
            "menu-sub-second-use-main-timing",
            "Use main timing",
        );
        let main_lbl = resolve_target_label(
            catalog,
            "second-panel-target-main",
            "dlg-styles-main-target",
            "Main",
        );
        let second_lbl = resolve_target_label(
            catalog,
            "second-panel-target-second",
            "dlg-styles-second-target",
            "Second",
        );
        let btn_font = || FontId::proportional(11.5);
        *slot = Some(CachedChromeGalleys {
            key,
            no_match: layout_no_wrap(ui, "—", FontId::proportional(12.0), disabled),
            copy_enabled: layout_no_wrap(ui, copy_lbl, btn_font(), primary),
            copy_disabled: layout_no_wrap(ui, copy_lbl, btn_font(), disabled),
            use_second_enabled: layout_no_wrap(ui, use_sec_lbl, btn_font(), primary),
            use_second_disabled: layout_no_wrap(ui, use_sec_lbl, btn_font(), disabled),
            use_main_enabled: layout_no_wrap(ui, use_main_lbl, btn_font(), primary),
            use_main_disabled: layout_no_wrap(ui, use_main_lbl, btn_font(), disabled),
            target_main_active: layout_no_wrap(ui, main_lbl, btn_font(), sel_text),
            target_main_inactive: layout_no_wrap(ui, main_lbl, btn_font(), secondary),
            target_second_active: layout_no_wrap(ui, second_lbl, btn_font(), sel_text),
            target_second_inactive: layout_no_wrap(ui, second_lbl, btn_font(), secondary),
        });
    }
    match slot.as_ref() {
        Some(cached) => cached,
        None => unreachable!(),
    }
}

fn ensure_row_galleys(
    ui: &Ui,
    panel_state: &mut SecondSubPanelState,
    key: RowGalleyKey,
    palette: &Palette,
    wrap_width: f32,
) {
    if panel_state.row_galley_key == Some(key)
        && panel_state.row_galleys.len() == panel_state.cache.rows().len()
    {
        return;
    }
    panel_state.row_galley_key = Some(key);
    panel_state.row_galleys.clear();
    let secondary = rgba(palette.text_secondary);
    let rows = panel_state.cache.rows();
    for row in rows {
        let time = layout_no_wrap(ui, &row.time_range, FontId::monospace(11.0), secondary);
        let cps = layout_no_wrap(ui, &row.cps_label, FontId::monospace(11.0), secondary);
        let text = layout_wrapped(
            ui,
            &row.text,
            FontId::proportional(12.0),
            secondary,
            wrap_width,
        );
        panel_state
            .row_galleys
            .push(CachedRowGalley { time, cps, text });
    }
}

fn action_button(
    ui: &mut Ui,
    galley: Arc<Galley>,
    enabled: bool,
    tooltip: &str,
    palette: &Palette,
) -> bool {
    let fill = if enabled {
        rgba(palette.toolbar_bg)
    } else {
        rgba(palette.panel_bg)
    };
    let stroke = Stroke::new(1.0, rgba(palette.border));
    let btn = egui::Button::new(galley)
        .fill(fill)
        .stroke(stroke)
        .corner_radius(CornerRadius::same(3))
        .min_size(Vec2::new(0.0, 20.0));
    ui.add_enabled(enabled, btn)
        .on_hover_text(tooltip)
        .clicked()
}

fn target_switch_button(
    ui: &mut Ui,
    galley: Arc<Galley>,
    active: bool,
    tooltip: &str,
    palette: &Palette,
) -> bool {
    let fill = if active {
        rgba(palette.selection_bg)
    } else {
        rgba(palette.panel_bg)
    };
    let stroke = if active {
        Stroke::new(1.0, rgba(palette.focus_ring))
    } else {
        Stroke::new(1.0, rgba(palette.border))
    };
    let btn = egui::Button::new(galley)
        .fill(fill)
        .stroke(stroke)
        .corner_radius(CornerRadius::same(3))
        .min_size(Vec2::new(48.0, 20.0));
    ui.add(btn).on_hover_text(tooltip).clicked()
}

fn render_action_bar(
    ui: &mut Ui,
    chrome: &CachedChromeGalleys,
    has_match: bool,
    editable: bool,
    edit_target: EditTarget,
    palette: &Palette,
    catalog: &Catalog,
) -> SecondSubPanelAction {
    let copy_galley = if has_match {
        Arc::clone(&chrome.copy_enabled)
    } else {
        Arc::clone(&chrome.copy_disabled)
    };
    let use_second_galley = if has_match {
        Arc::clone(&chrome.use_second_enabled)
    } else {
        Arc::clone(&chrome.use_second_disabled)
    };

    let copy_tip = resolve_label(
        catalog,
        "second-panel-copy-tip",
        "menu-sub-second-copy-text",
        "Copy second subtitle text to main line (Alt+Shift+1)",
    );
    let use_second_tip = resolve_label(
        catalog,
        "second-panel-use-second-tip",
        "menu-sub-second-use-second-timing",
        "Apply second subtitle timing to main line (Alt+Shift+2)",
    );
    let use_main_tip = resolve_label(
        catalog,
        "second-panel-use-main-tip",
        "menu-sub-second-use-main-timing",
        "Apply main line timing to second subtitle (Alt+Shift+3)",
    );
    let target_main_tip = resolve_target_label(
        catalog,
        "second-panel-target-main-tip",
        "dlg-styles-main-target",
        "Edit box targets Main subtitle",
    );
    let target_second_tip = resolve_target_label(
        catalog,
        "second-panel-target-second-tip",
        "dlg-styles-second-target",
        "Edit box targets Second subtitle",
    );

    let mut action = SecondSubPanelAction::None;
    let bar_w = ui.available_width().max(1.0);
    ui.allocate_ui_with_layout(
        egui::Vec2::new(bar_w, 0.0),
        egui::Layout::left_to_right(egui::Align::Center).with_main_wrap(true),
        |ui| {
            ui.spacing_mut().item_spacing = egui::Vec2::new(4.0, 4.0);
            if action_button(ui, copy_galley, has_match, copy_tip, palette) {
                action = SecondSubPanelAction::CopyText;
            }
            if action_button(ui, use_second_galley, has_match, use_second_tip, palette) {
                action = SecondSubPanelAction::UseSecondTiming;
            }
            if editable {
                let use_main_galley = if has_match {
                    Arc::clone(&chrome.use_main_enabled)
                } else {
                    Arc::clone(&chrome.use_main_disabled)
                };
                if action_button(ui, use_main_galley, has_match, use_main_tip, palette) {
                    action = SecondSubPanelAction::UseMainTiming;
                }
                ui.add_space(2.0);
                let target_main_galley = if edit_target == EditTarget::Main {
                    Arc::clone(&chrome.target_main_active)
                } else {
                    Arc::clone(&chrome.target_main_inactive)
                };
                if target_switch_button(
                    ui,
                    target_main_galley,
                    edit_target == EditTarget::Main,
                    target_main_tip,
                    palette,
                ) {
                    action = SecondSubPanelAction::SetEditTarget(EditTarget::Main);
                }
                let target_second_galley = if edit_target == EditTarget::Second {
                    Arc::clone(&chrome.target_second_active)
                } else {
                    Arc::clone(&chrome.target_second_inactive)
                };
                if target_switch_button(
                    ui,
                    target_second_galley,
                    edit_target == EditTarget::Second,
                    target_second_tip,
                    palette,
                ) {
                    action = SecondSubPanelAction::SetEditTarget(EditTarget::Second);
                }
            }
        },
    );
    action
}

/// Renders the compact Second Subtitle strip just above the main edit box using the default
/// English catalog.
#[must_use]
pub fn show_second_sub_panel(
    ui: &mut Ui,
    main_script: &ScriptFile,
    main_row: Option<usize>,
    main_non_text_rev: u64,
    second: &SecondSubController,
    panel_state: &mut SecondSubPanelState,
    palette: &Palette,
) -> SecondSubPanelAction {
    show_second_sub_panel_localized(
        ui,
        main_script,
        main_row,
        main_non_text_rev,
        second,
        panel_state,
        palette,
        &DEFAULT_EN_CATALOG,
    )
}

/// Localized variant of [`show_second_sub_panel`] resolving action and target-switch labels from
/// `catalog` (zero allocations on steady frames once `chrome_galleys` is populated for `locale`).
#[allow(clippy::too_many_arguments)]
#[must_use]
pub fn show_second_sub_panel_localized(
    ui: &mut Ui,
    main_script: &ScriptFile,
    main_row: Option<usize>,
    main_non_text_rev: u64,
    second: &SecondSubController,
    panel_state: &mut SecondSubPanelState,
    palette: &Palette,
    catalog: &Catalog,
) -> SecondSubPanelAction {
    panel_state
        .cache
        .refresh(main_script, main_row, main_non_text_rev, second);
    let generation = panel_state.galley_epoch.sync(ui.ctx());

    let wrap_width = (ui.available_width() - 220.0).round().max(120.0);
    let row_key = RowGalleyKey {
        main_row,
        main_non_text_rev,
        second_commit_id: second.doc.commit_id(),
        index_rev: second.index.revision(),
        cache_gen: panel_state.cache.generation(),
        mode: second.mode,
        edit_target: second.edit_target,
        generation,
        text_secondary_rgba: rgba_u32(palette.text_secondary),
        wrap_width_bits: wrap_width.to_bits(),
    };
    ensure_row_galleys(ui, panel_state, row_key, palette, wrap_width);

    let chrome = ensure_chrome_galleys(
        ui,
        &mut panel_state.chrome_galleys,
        generation,
        palette,
        catalog,
    );
    let has_match = !panel_state.row_galleys.is_empty();
    let editable = second.mode == SecondSubMode::Editable;
    let no_match_galley = Arc::clone(&chrome.no_match);

    let mut action = SecondSubPanelAction::None;

    let ppp = ui.ctx().pixels_per_point();
    let frame = Frame::new()
        .fill(rgba(palette.elevated_card_bg))
        .stroke(Stroke::new(1.0, rgba(palette.border)))
        .corner_radius(CornerRadius::same(3))
        .inner_margin(Margin::symmetric(6, 3));

    let resp = frame.show(ui, |ui| {
        ui.spacing_mut().item_spacing = Vec2::new(6.0, 2.0);
        action = render_action_bar(
            ui,
            chrome,
            has_match,
            editable,
            second.edit_target,
            palette,
            catalog,
        );

        if has_match {
            for row_g in &panel_state.row_galleys {
                ui.horizontal(|ui| {
                    ui.label(Arc::clone(&row_g.time));
                    ui.label(Arc::clone(&row_g.cps));
                    ui.label(Arc::clone(&row_g.text));
                });
            }
        } else {
            ui.horizontal(|ui| {
                ui.label(no_match_galley);
            });
        }
    });
    ui_theme::paint_cyber_elevation_edges(
        ui.painter(),
        ui_theme::snap_rect_px(resp.response.rect, ppp),
        palette,
        2,
        3.0,
    );

    action
}

#[cfg(test)]
mod tests {
    use super::*;
    use ass_core::{AssEvent, AssTime};
    use second_sub::SecondSubFormat;
    use theme::ThemeSpec;

    fn make_script(lines: &[(u32, u32, &str)]) -> ScriptFile {
        let mut s = ScriptFile::new_default();
        let sec = s.ensure_events_section_mut();
        for (i, &(st, en, txt)) in lines.iter().enumerate() {
            sec.insert_event(
                i,
                AssEvent::dialogue(AssTime::from_cs(st), AssTime::from_cs(en), txt.to_owned()),
            );
        }
        s
    }

    fn collect_painted_texts(
        ctx: &egui::Context,
        main: &ScriptFile,
        main_row: Option<usize>,
        second: &SecondSubController,
        state: &mut SecondSubPanelState,
        pal: &Palette,
    ) -> Vec<String> {
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            let _ = show_second_sub_panel(ui, main, main_row, 1, second, state, pal);
        });
        out.textures_delta.clear();
        assert_eq!(ui_theme::galley_check::count_stale(ctx, &out.shapes), 0);
        ui_theme::galley_check::text_galleys(&out.shapes)
            .into_iter()
            .map(|g| g.job.text.clone())
            .collect()
    }

    #[test]
    fn no_match_displays_em_dash() {
        let main = make_script(&[(100, 300, "Main line")]);
        let second_script = make_script(&[(500, 700, "Far away line")]);
        let second = SecondSubController::from_script(second_script, None, SecondSubFormat::Ass);
        let mut state = SecondSubPanelState::new();
        let pal = theme::palette(ThemeSpec::Dark);
        let ctx = egui::Context::default();

        let texts = collect_painted_texts(&ctx, &main, Some(0), &second, &mut state, &pal);
        assert!(
            texts.iter().any(|t| t == "—"),
            "expected em-dash when no match, got {texts:?}"
        );
        assert!(!state.has_match());
    }

    #[test]
    fn cache_clear_invalidates_row_galleys_on_second_sub_replacement() {
        let main = make_script(&[(100, 300, "Main line")]);
        let second_a = SecondSubController::from_script(
            make_script(&[(100, 300, "First second file")]),
            None,
            SecondSubFormat::Ass,
        );
        let second_b = SecondSubController::from_script(
            make_script(&[(100, 300, "Replaced second file")]),
            None,
            SecondSubFormat::Ass,
        );
        let mut state = SecondSubPanelState::new();
        let pal = theme::palette(ThemeSpec::Dark);
        let ctx = egui::Context::default();

        let texts_a = collect_painted_texts(&ctx, &main, Some(0), &second_a, &mut state, &pal);
        assert!(texts_a.iter().any(|t| t == "First second file"));

        // Even if caller only clears `state.cache` (as app-core does on open/close),
        // `cache_gen` in RowGalleyKey ensures row galleys rebuild for the new file.
        state.cache.clear();
        let texts_b = collect_painted_texts(&ctx, &main, Some(0), &second_b, &mut state, &pal);
        assert!(
            texts_b.iter().any(|t| t == "Replaced second file"),
            "stale galley painted after cache.clear(): {texts_b:?}"
        );
    }

    #[test]
    fn mode_a_shows_matched_line_and_hides_mode_b_controls() {
        let main = make_script(&[(100, 300, "Main line")]);
        let second_script = make_script(&[(120, 320, "Hello reference")]);
        let second = SecondSubController::from_script(second_script, None, SecondSubFormat::Ass);
        assert_eq!(second.mode, SecondSubMode::ReferenceOnly);

        let mut state = SecondSubPanelState::new();
        let pal = theme::palette(ThemeSpec::Light);
        let ctx = egui::Context::default();

        let texts = collect_painted_texts(&ctx, &main, Some(0), &second, &mut state, &pal);
        assert!(state.has_match());
        assert!(
            texts.iter().any(|t| t == "0:00:01.20 -> 0:00:03.20"),
            "expected formatted time range, got {texts:?}"
        );
        assert!(
            texts.iter().any(|t| t.ends_with(" CPS")),
            "expected CPS label, got {texts:?}"
        );
        assert!(
            texts.iter().any(|t| t == "Hello reference"),
            "expected matched text, got {texts:?}"
        );
        assert!(texts.iter().any(|t| t == "Copy text"));
        assert!(texts.iter().any(|t| t == "Use 2nd timing"));
        assert!(
            !texts.iter().any(|t| t == "Use main timing"),
            "Mode A must hide Use main timing"
        );
        assert!(
            !texts.iter().any(|t| t == "Main"),
            "Mode A must hide Main target switch"
        );
        assert!(
            !texts.iter().any(|t| t == "Second"),
            "Mode A must hide Second target switch"
        );
    }

    #[test]
    fn mode_b_shows_use_main_timing_and_target_switch_and_rebuilds_on_atlas_reset() {
        let main = make_script(&[(100, 300, "Main line")]);
        let second_script = make_script(&[(100, 300, "Editable second")]);
        let mut second =
            SecondSubController::from_script(second_script, None, SecondSubFormat::Ass);
        second.set_mode(SecondSubMode::Editable);
        second.set_edit_target(EditTarget::Second);

        let mut state = SecondSubPanelState::new();
        let pal = theme::palette(ThemeSpec::Dark);
        let ctx = egui::Context::default();

        let texts = collect_painted_texts(&ctx, &main, Some(0), &second, &mut state, &pal);
        assert!(texts.iter().any(|t| t == "Copy text"));
        assert!(texts.iter().any(|t| t == "Use 2nd timing"));
        assert!(texts.iter().any(|t| t == "Use main timing"));
        assert!(texts.iter().any(|t| t == "Main"));
        assert!(texts.iter().any(|t| t == "Second"));
        assert!(texts.iter().any(|t| t == "0:00:01.00 -> 0:00:03.00"));
        assert!(texts.iter().any(|t| t.ends_with(" CPS")));
        assert!(texts.iter().any(|t| t == "Editable second"));

        // Steady-state frame + font atlas rebuild must never produce stale galleys.
        let _ = collect_painted_texts(&ctx, &main, Some(0), &second, &mut state, &pal);
        ctx.set_pixels_per_point(1.5);
        let _ = collect_painted_texts(&ctx, &main, Some(0), &second, &mut state, &pal);
        ctx.set_fonts(egui::FontDefinitions::default());
        let _ = collect_painted_texts(&ctx, &main, Some(0), &second, &mut state, &pal);
    }

    #[test]
    fn localized_panel_renders_vietnamese_labels_without_hardcoded_english() {
        let main = make_script(&[(100, 300, "Main line")]);
        let second_script = make_script(&[(100, 300, "Phụ đề 2")]);
        let mut second =
            SecondSubController::from_script(second_script, None, SecondSubFormat::Ass);
        second.set_mode(SecondSubMode::Editable);

        let mut state = SecondSubPanelState::new();
        let pal = theme::palette(ThemeSpec::Dark);
        let ctx = egui::Context::default();
        let cat_vi = Catalog::for_locale(Locale::Vi);

        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            let _ = show_second_sub_panel_localized(
                ui,
                &main,
                Some(0),
                1,
                &second,
                &mut state,
                &pal,
                &cat_vi,
            );
        });
        out.textures_delta.clear();
        let texts: Vec<String> = ui_theme::galley_check::text_galleys(&out.shapes)
            .into_iter()
            .map(|g| g.job.text.clone())
            .collect();
        assert!(
            texts.iter().any(|t| t == "Chính"),
            "expected localized Main label: {texts:?}"
        );
        assert!(
            texts.iter().any(|t| t == "Phụ đề 2"),
            "expected localized Second label: {texts:?}"
        );
        assert!(!texts.iter().any(|t| t == "Copy text"));
    }

    #[test]
    fn row_galley_key_preserves_arc_ptr_eq_when_main_non_text_rev_unchanged() {
        let mut main_doc =
            document::DocumentController::new(make_script(&[(100, 300, "Main before")]));
        let second = SecondSubController::from_script(
            make_script(&[(100, 300, "Second line text")]),
            None,
            SecondSubFormat::Ass,
        );
        let mut state = SecondSubPanelState::new();
        let pal = theme::palette(ThemeSpec::Dark);
        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));

        let non_text_rev = main_doc.non_text_revision();
        let mut out1 = ctx.run_ui(egui::RawInput::default(), |ui| {
            let _ = show_second_sub_panel(
                ui,
                main_doc.script(),
                Some(0),
                non_text_rev,
                &second,
                &mut state,
                &pal,
            );
        });
        out1.textures_delta.clear();
        let row1 = state.row_galleys[0].clone();

        // Main dialogue typing bumps commit_id, NOT non_text_revision.
        main_doc
            .amend_text(0, "typing", "Main rapidly typing")
            .expect("amend");
        let mut out2 = ctx.run_ui(egui::RawInput::default(), |ui| {
            let _ = show_second_sub_panel(
                ui,
                main_doc.script(),
                Some(0),
                main_doc.non_text_revision(),
                &second,
                &mut state,
                &pal,
            );
        });
        out2.textures_delta.clear();
        let row2 = &state.row_galleys[0];
        assert!(Arc::ptr_eq(&row1.time, &row2.time));
        assert!(Arc::ptr_eq(&row1.cps, &row2.cps));
        assert!(Arc::ptr_eq(&row1.text, &row2.text));
    }
}
