//! Preferences pages 2–6. The dialog owns scrolling and keeps the action bar in view.

use crate::{
    PreferencesDialogState, apply_live_theme, cyber_card_bg_shape, fast_checkbox,
    paint_cyber_card_header_trim, paint_galley, pick_folder, push_cyber_card_shell_and_title,
    push_cyber_well_box, push_gen_check, push_gen_drag, show_cached_hh_mm_row,
    show_cached_tint_row, show_labeled_cached_drag,
};
use egui::{
    Color32, DragValue, Galley, Popup, PopupCloseBehavior, RichText, ScrollArea, Sense, TextStyle,
    Ui, Vec2,
};
use i18n_catalog::{Catalog, Locale};
use settings::{AppSettings, HiddenTagMarker};
use std::sync::Arc;
use ui_theme::{DEFAULT_UI_FONT_NAME, installed_system_font_families};

#[inline]
pub(crate) fn localized_fallback<'a>(
    catalog: &'a Catalog,
    key: &str,
    en: &'a str,
    vi: &'a str,
) -> &'a str {
    catalog
        .get(key)
        .unwrap_or(if catalog.locale() == Locale::Vi {
            vi
        } else {
            en
        })
}

fn cyber_card_group_box_galley<R>(
    ui: &mut Ui,
    palette: &theme::Palette,
    galley: Option<&Arc<Galley>>,
    a11y: bool,
    add_contents: impl FnOnce(&mut Ui) -> R,
) -> R {
    let (title_w, title_h) =
        galley.map_or((0.0, 14.0), |g| (g.size().x, g.size().y.clamp(12.0, 32.0)));
    let top_pad = (title_h + 4.0).ceil();
    let bg_slot = ui.painter().add(egui::Shape::Noop);
    let avail = ui.available_rect_before_wrap();
    let inner_min = egui::pos2(avail.left() + 8.0, avail.top() + top_pad);
    let inner_max = egui::pos2(
        (avail.right() - 8.0).max(inner_min.x),
        (avail.bottom() - 8.0).max(inner_min.y),
    );
    let mut child_ui = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(egui::Rect::from_min_max(inner_min, inner_max))
            .layout(*ui.layout()),
    );
    let min_w = title_w + 22.0;
    if child_ui.available_width() >= min_w {
        child_ui.set_min_width(min_w);
    }
    let result = add_contents(&mut child_ui);
    let used = child_ui.min_rect();
    let outer_w = if !ui.is_sizing_pass() && avail.right().is_finite() {
        avail.width().max(used.width() + 16.0)
    } else {
        used.width() + 16.0
    };
    let outer_size = Vec2::new(outer_w, used.height() + top_pad + 8.0);
    let (_, outer) = ui.allocate_space(outer_size);
    if ui.is_rect_visible(outer) {
        let ppp = ui.ctx().pixels_per_point();
        ui.painter()
            .set(bg_slot, cyber_card_bg_shape(outer, palette, ppp));
        paint_cyber_card_header_trim(ui.painter(), outer, palette, galley, ppp);
    }
    if a11y
        && let Some(title_g) = galley
        && !title_g.text().is_empty()
    {
        let title_a11y_rect = egui::Rect::from_min_size(
            egui::pos2(outer.left() + 14.0, outer.top() + 2.0),
            Vec2::new((title_w).min((outer.width() - 20.0).max(0.0)), title_h),
        );
        ui.interact(
            title_a11y_rect,
            ui.scope_id().with(("cyber_card_title", title_g.text())),
            Sense::hover(),
        )
        .widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, title_g.text()));
    }
    result
}

fn cyber_card_group_box<R>(
    ui: &mut Ui,
    palette: &theme::Palette,
    title: &str,
    add_contents: impl FnOnce(&mut Ui) -> R,
) -> R {
    let text_col = ui_theme::rgba(palette.text_primary);
    let galley =
        ui.painter()
            .layout_no_wrap(title.to_owned(), egui::FontId::proportional(11.5), text_col);
    let a11y = cfg!(debug_assertions) || ui.ctx().has_accesskit_node(egui::accesskit_root_id());
    cyber_card_group_box_galley(ui, palette, Some(&galley), a11y, add_contents)
}

fn two_col_group(
    ui: &mut Ui,
    palette: &theme::Palette,
    title: &str,
    add_cols: impl FnOnce(&mut Ui, &mut Ui),
) {
    let col_gap = 12.0_f32;
    let avail_w = ui.available_width().max(320.0);
    cyber_card_group_box(ui, palette, title, |ui| {
        let inner_w = ui.available_width().max(280.0);
        let col_w = ((inner_w - col_gap) * 0.5).max(120.0);
        let top = ui.cursor().top();
        let left = ui.cursor().left();
        let bottom_limit = (top + 600.0).max(ui.max_rect().bottom());
        let mut left_ui = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(egui::Rect::from_min_max(
                    egui::pos2(left, top),
                    egui::pos2(left + col_w, bottom_limit),
                ))
                .layout(egui::Layout::top_down(egui::Align::Min)),
        );
        left_ui.set_min_width(col_w);
        left_ui.set_max_width(col_w);
        left_ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
        let right_x = left + col_w + col_gap;
        let mut right_ui = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(egui::Rect::from_min_max(
                    egui::pos2(right_x, top),
                    egui::pos2(right_x + col_w, bottom_limit),
                ))
                .layout(egui::Layout::top_down(egui::Align::Min)),
        );
        right_ui.set_min_width(col_w);
        right_ui.set_max_width(col_w);
        right_ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
        add_cols(&mut left_ui, &mut right_ui);
        let used_bottom = left_ui.min_rect().max.y.max(right_ui.min_rect().max.y);
        let used_h = (used_bottom - top).max(0.0);
        let _ = ui.allocate_exact_size(Vec2::new(avail_w.min(inner_w), used_h), Sense::hover());
    });
}

// ---------------------------------------------------------------------------
// Page 2: Audio (wrapping 2-column layout)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_lines)]
pub(crate) fn show_audio_page(
    ui: &mut Ui,
    settings: &mut AppSettings,
    palette: &theme::Palette,
    catalog: &Catalog,
) {
    ui.spacing_mut().item_spacing.y = 4.0;

    // Group 1 — Audio & Spectrum Mode
    let sec_display = catalog
        .get("prefs-audio-section-display")
        .unwrap_or("Audio & Spectrum Mode");
    two_col_group(ui, palette, sec_display, |left, right| {
        left.horizontal_wrapped(|ui| {
            let lbl = ui.label(
                catalog
                    .get("prefs-audio-lead-in")
                    .unwrap_or("Lead-in (ms):"),
            );
            ui.add(DragValue::new(&mut settings.audio.lead_in_ms).range(0..=10_000))
                .labelled_by(lbl.id);
        });
        right.horizontal_wrapped(|ui| {
            let lbl = ui.label(
                catalog
                    .get("prefs-audio-lead-out")
                    .unwrap_or("Lead-out (ms):"),
            );
            ui.add(DragValue::new(&mut settings.audio.lead_out_ms).range(0..=10_000))
                .labelled_by(lbl.id);
        });

        left.horizontal_wrapped(|ui| {
            let lbl = ui.label(
                catalog
                    .get("prefs-audio-cutoff")
                    .unwrap_or("Spectrum cutoff (Hz, 0 = full):"),
            );
            ui.add(DragValue::new(&mut settings.audio.spectrum_cutoff).range(0..=24_000))
                .labelled_by(lbl.id);
        });
        right.horizontal_wrapped(|ui| {
            let lbl = ui.label(
                catalog
                    .get("prefs-audio-spectrum-scheme")
                    .unwrap_or("Spectrum colour scheme:"),
            );
            let schemes = [
                (
                    0u8,
                    catalog
                        .get("prefs-audio-scheme-icy-blue")
                        .unwrap_or("Icy Blue"),
                ),
                (
                    1u8,
                    catalog
                        .get("prefs-audio-scheme-green")
                        .unwrap_or("Emerald Green"),
                ),
                (
                    2u8,
                    catalog
                        .get("prefs-audio-scheme-perceptual")
                        .unwrap_or("Perceptual (Inferno)"),
                ),
                (
                    3u8,
                    catalog
                        .get("prefs-audio-scheme-theme")
                        .unwrap_or("Theme Palette"),
                ),
            ];
            let sel_lbl = schemes
                .iter()
                .find(|(v, _)| *v == settings.audio.spectrum_scheme)
                .map_or(schemes[0].1, |(_, l)| *l);
            egui::ComboBox::from_id_salt("prefs_audio_spectrum_scheme")
                .selected_text(sel_lbl)
                .wrap_mode(egui::TextWrapMode::Extend)
                .width(180.0)
                .show_ui(ui, |ui| {
                    for (val, text) in schemes {
                        ui.selectable_value(&mut settings.audio.spectrum_scheme, val, text);
                    }
                })
                .response
                .labelled_by(lbl.id);
        });

        left.horizontal_wrapped(|ui| {
            let lbl = ui.label(
                catalog
                    .get("prefs-audio-quality")
                    .unwrap_or("Spectrum render quality:"),
            );
            let qualities = [
                (
                    0u8,
                    catalog.get("prefs-audio-quality-fast").unwrap_or("Fast"),
                ),
                (
                    1u8,
                    catalog
                        .get("prefs-audio-quality-normal")
                        .unwrap_or("Normal"),
                ),
                (
                    2u8,
                    catalog.get("prefs-audio-quality-high").unwrap_or("High"),
                ),
                (
                    3u8,
                    catalog.get("prefs-audio-quality-ultra").unwrap_or("Ultra"),
                ),
            ];
            let cur_q = settings.audio.spectrum_quality.min(3);
            let sel_lbl = qualities
                .iter()
                .find(|(v, _)| *v == cur_q)
                .map_or(qualities[1].1, |(_, l)| *l);
            egui::ComboBox::from_id_salt("prefs_audio_spectrum_quality")
                .selected_text(sel_lbl)
                .wrap_mode(egui::TextWrapMode::Extend)
                .width(140.0)
                .show_ui(ui, |ui| {
                    for (val, text) in qualities {
                        ui.selectable_value(&mut settings.audio.spectrum_quality, val, text);
                    }
                })
                .response
                .labelled_by(lbl.id);
        });
        right.add_space(0.0);
    });

    ui.add_space(4.0);

    // Group 2 — Timing & Controls (6x2)
    let sec_timing = catalog
        .get("prefs-audio-section-timing")
        .unwrap_or("Timing & Snapping");
    two_col_group(ui, palette, sec_timing, |left, right| {
        left.checkbox(
            &mut settings.audio.smart_timing,
            catalog
                .get("prefs-audio-smart-timing")
                .unwrap_or("Smart timing"),
        );
        right.horizontal_wrapped(|ui| {
            let lbl = ui.label(
                catalog
                    .get("prefs-timing-default-dur")
                    .unwrap_or("Default new line duration (ms):"),
            );
            ui.add(DragValue::new(&mut settings.timing.default_duration_ms).range(100..=60_000))
                .labelled_by(lbl.id);
        });

        left.checkbox(
            &mut settings.audio.wheel_default_zoom,
            catalog
                .get("prefs-audio-wheel-zoom")
                .unwrap_or("Mouse wheel defaults to zooming"),
        );
        right.checkbox(
            &mut settings.audio.lock_scroll_on_cursor,
            catalog
                .get("prefs-audio-lock-scroll")
                .unwrap_or("Lock scroll on cursor"),
        );

        left.checkbox(
            &mut settings.audio.auto_snap_keyframes,
            catalog
                .get("prefs-audio-snap-keyframes")
                .unwrap_or("Auto-snap to keyframes"),
        );
        right.checkbox(
            &mut settings.audio.snap_to_lines,
            catalog
                .get("prefs-audio-snap-lines")
                .unwrap_or("Auto-snap to neighbouring line boundaries"),
        );

        left.horizontal_wrapped(|ui| {
            let lbl = ui.label(
                catalog
                    .get("prefs-audio-snap-dist")
                    .unwrap_or("Snap distance (px):"),
            );
            ui.add(DragValue::new(&mut settings.audio.snap_distance_px).range(1..=64))
                .labelled_by(lbl.id);
        });
        right.checkbox(
            &mut settings.audio.play_on_video_step,
            catalog
                .get("prefs-audio-play-video-step")
                .unwrap_or("Play audio when stepping video frames"),
        );

        left.checkbox(
            &mut settings.audio.left_drag_moves_end,
            catalog
                .get("prefs-audio-left-drag-end")
                .unwrap_or("Dragging left mouse button moves end time"),
        );
        right.checkbox(
            &mut settings.audio.medusa_hotkeys,
            catalog
                .get("prefs-audio-medusa")
                .unwrap_or("Enable Medusa numpad hotkeys"),
        );

        left.horizontal_wrapped(|ui| {
            let lbl = ui.label(
                catalog
                    .get("prefs-audio-inactive-lines")
                    .unwrap_or("Show inactive lines:"),
            );
            let modes = [
                (
                    0u8,
                    catalog
                        .get("prefs-audio-inactive-none")
                        .unwrap_or("Don't show"),
                ),
                (
                    1u8,
                    catalog
                        .get("prefs-audio-inactive-prev")
                        .unwrap_or("Previous line only"),
                ),
                (
                    2u8,
                    catalog
                        .get("prefs-audio-inactive-prev-next")
                        .unwrap_or("Previous and next lines"),
                ),
                (
                    3u8,
                    catalog
                        .get("prefs-audio-inactive-all")
                        .unwrap_or("All inactive lines"),
                ),
            ];
            let sel_lbl = modes
                .iter()
                .find(|(v, _)| *v == settings.audio.inactive_lines_mode)
                .map_or(modes[1].1, |(_, l)| *l);
            egui::ComboBox::from_id_salt("prefs_audio_inactive_lines")
                .selected_text(sel_lbl)
                .width(138.0)
                .show_ui(ui, |ui| {
                    for (val, text) in modes {
                        ui.selectable_value(&mut settings.audio.inactive_lines_mode, val, text);
                    }
                })
                .response
                .labelled_by(lbl.id);
        });
        right.add_enabled(
            settings.audio.inactive_lines_mode != 0,
            egui::Checkbox::new(
                &mut settings.audio.include_commented_inactive,
                catalog
                    .get("prefs-audio-include-commented")
                    .unwrap_or("Include commented lines in inactive display"),
            ),
        );
    });

    ui.add_space(4.0);

    // Group 3 — Display Visual Options (2x2)
    let sec_overlays = catalog
        .get("prefs-audio-section-overlays")
        .unwrap_or("Timeline Overlays");
    two_col_group(ui, palette, sec_overlays, |left, right| {
        let r1 = left.checkbox(
            &mut settings.audio.draw_keyframes_dialogue,
            catalog
                .get("prefs-audio-draw-kf-dialogue")
                .unwrap_or("Draw keyframes in dialogue mode"),
        );
        crate::clip_offscreen_scroll_a11y(left, &r1);
        let r2 = right.checkbox(
            &mut settings.audio.draw_keyframes_karaoke,
            catalog
                .get("prefs-audio-draw-kf-karaoke")
                .unwrap_or("Draw keyframes in karaoke mode"),
        );
        crate::clip_offscreen_scroll_a11y(right, &r2);
        let r3 = left.checkbox(
            &mut settings.audio.draw_cursor_time,
            catalog
                .get("prefs-audio-draw-cursor-time")
                .unwrap_or("Draw cursor time label"),
        );
        crate::clip_offscreen_scroll_a11y(left, &r3);
        let r4 = right.checkbox(
            &mut settings.audio.draw_video_position,
            catalog
                .get("prefs-audio-draw-video-pos")
                .unwrap_or("Draw current video frame position"),
        );
        crate::clip_offscreen_scroll_a11y(right, &r4);
    });
}

// ---------------------------------------------------------------------------
// Page 3: Video (wrapping 2-column layout; Cache & Indexing moved to Advanced)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_lines)]
pub(crate) fn show_video_page(
    ui: &mut Ui,
    settings: &mut AppSettings,
    palette: &theme::Palette,
    catalog: &Catalog,
) {
    ui.spacing_mut().item_spacing.y = 4.0;

    // Group 1 — Display & Controls (3x2)
    let sec_playback = catalog
        .get("prefs-video-section-playback")
        .unwrap_or("Playback & Viewport");
    two_col_group(ui, palette, sec_playback, |left, right| {
        left.horizontal_wrapped(|ui| {
            let lbl = ui.label(
                catalog
                    .get("prefs-video-default-zoom")
                    .unwrap_or("Default video zoom on open:"),
            );
            let fit_lbl = catalog.get("prefs-video-zoom-fit").unwrap_or("Fit to pane");
            // 12.5% removed in W16; supported range is Fit to pane (8) and 25%..=100% (1..=7).
            let zoom_choices: [(u8, &str); 8] = [
                (8, fit_lbl),
                (1, "25%"),
                (2, "37.5%"),
                (3, "50%"),
                (4, "62.5%"),
                (5, "75%"),
                (6, "87.5%"),
                (7, "100%"),
            ];
            let cur_idx = if settings.video.default_zoom_idx == 0 {
                1
            } else if settings.video.default_zoom_idx > 8 {
                7
            } else {
                settings.video.default_zoom_idx
            };
            let sel_lbl = zoom_choices
                .iter()
                .find(|(idx, _)| *idx == cur_idx)
                .map_or(fit_lbl, |(_, t)| *t);
            egui::ComboBox::from_id_salt("prefs_video_default_zoom")
                .selected_text(sel_lbl)
                .width(105.0)
                .show_ui(ui, |ui| {
                    for (idx, text) in zoom_choices {
                        ui.selectable_value(&mut settings.video.default_zoom_idx, idx, text);
                    }
                })
                .response
                .labelled_by(lbl.id);
        });
        right.horizontal_wrapped(|ui| {
            let lbl = ui.label(
                catalog
                    .get("prefs-video-fast-jump")
                    .unwrap_or("Fast jump step (frames):"),
            );
            ui.add(DragValue::new(&mut settings.video.fast_jump_step).range(1..=1000))
                .labelled_by(lbl.id);
        });

        left.checkbox(
            &mut settings.video.auto_open_audio,
            catalog
                .get("prefs-video-auto-open-audio")
                .unwrap_or("Automatically open audio when opening video"),
        );
        right.checkbox(
            &mut settings.video.show_keyframes_slider,
            catalog
                .get("prefs-video-show-kf-slider")
                .unwrap_or("Show keyframes on video seek slider"),
        );

        left.checkbox(
            &mut settings.video.visual_tools_on_hover_only,
            catalog
                .get("prefs-video-vis-hover-only")
                .unwrap_or("Show editing overlays only on hover"),
        );
        right.horizontal_wrapped(|ui| {
            let lbl = ui.label(
                catalog
                    .get("prefs-video-screenshot-path")
                    .unwrap_or("Screenshot save folder:"),
            );
            let presets = ["?video", "?script", "Desktop", "Pictures"];
            let cur = if settings.video.screenshot_path.is_empty() {
                "?video"
            } else {
                settings.video.screenshot_path.as_str()
            };
            egui::ComboBox::from_id_salt("prefs_video_screenshot_path")
                .selected_text(cur)
                .width(110.0)
                .show_ui(ui, |ui| {
                    for p in presets {
                        ui.selectable_value(&mut settings.video.screenshot_path, p.to_owned(), p);
                    }
                })
                .response
                .labelled_by(lbl.id);
        });
    });

    ui.add_space(6.0);

    // Group 2 — Script Resolution
    let sec_script = catalog
        .get("prefs-video-section-script")
        .unwrap_or("Script Resolution & Capture");
    cyber_card_group_box(ui, palette, sec_script, |ui| {
        ui.checkbox(
            &mut settings.video.use_first_video_res,
            catalog
                .get("prefs-video-use-first-res")
                .unwrap_or("Match new script resolution to first opened video"),
        );
        ui.add_enabled_ui(!settings.video.use_first_video_res, |ui| {
            ui.horizontal_wrapped(|ui| {
                let lbl = ui.label(
                    catalog
                        .get("prefs-video-default-res")
                        .unwrap_or("Default script resolution:"),
                );
                let rx = ui
                    .add(DragValue::new(&mut settings.video.default_res_x).range(64..=16_384))
                    .labelled_by(lbl.id);
                rx.widget_info(|| {
                    let mut info = egui::WidgetInfo::drag_value(
                        !settings.video.use_first_video_res,
                        f64::from(settings.video.default_res_x),
                    );
                    info.label = Some(
                        localized_fallback(
                            catalog,
                            "prefs-video-default-res-w",
                            "Default script width",
                            "Chiều rộng kịch bản mặc định",
                        )
                        .to_owned(),
                    );
                    info
                });
                ui.label("×");
                let ry = ui
                    .add(DragValue::new(&mut settings.video.default_res_y).range(64..=16_384))
                    .labelled_by(lbl.id);
                ry.widget_info(|| {
                    let mut info = egui::WidgetInfo::drag_value(
                        !settings.video.use_first_video_res,
                        f64::from(settings.video.default_res_y),
                    );
                    info.label = Some(
                        localized_fallback(
                            catalog,
                            "prefs-video-default-res-h",
                            "Default script height",
                            "Chiều cao kịch bản mặc định",
                        )
                        .to_owned(),
                    );
                    info
                });
            });
        });
        ui.horizontal_wrapped(|ui| {
            let lbl = ui.label(
                catalog
                    .get("prefs-video-check-res")
                    .unwrap_or("When script & video resolution differ:"),
            );
            let res_choices = [
                (
                    0u8,
                    catalog
                        .get("prefs-video-res-never")
                        .unwrap_or("Never check"),
                ),
                (
                    1u8,
                    catalog
                        .get("prefs-video-res-ask")
                        .unwrap_or("Ask to match or resample"),
                ),
                (
                    2u8,
                    catalog
                        .get("prefs-video-res-auto")
                        .unwrap_or("Auto-set on blank script, ask otherwise"),
                ),
                (
                    3u8,
                    catalog
                        .get("prefs-video-res-resample")
                        .unwrap_or("Auto-resample to video resolution"),
                ),
            ];
            let sel_lbl = res_choices
                .iter()
                .find(|(v, _)| *v == settings.video.check_script_res)
                .map_or(res_choices[2].1, |(_, t)| *t);
            egui::ComboBox::from_id_salt("prefs_video_check_res")
                .selected_text(sel_lbl)
                .width(260.0)
                .show_ui(ui, |ui| {
                    for (val, text) in res_choices {
                        ui.selectable_value(&mut settings.video.check_script_res, val, text);
                    }
                })
                .response
                .labelled_by(lbl.id);
        });
    });
}

// ---------------------------------------------------------------------------
// Page 4: Interface (4 groups, zero-alloc cached galleys on steady frames)
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub(crate) struct InterfaceGalleyCache {
    pub(crate) theme_group: Arc<Galley>,
    pub(crate) eye_schedule: Arc<Galley>,
    pub(crate) eye_from: Arc<Galley>,
    pub(crate) eye_to: Arc<Galley>,
    pub(crate) colon: Arc<Galley>,

    pub(crate) editbox_group: Arc<Galley>,
    pub(crate) call_tips: Arc<Galley>,
    pub(crate) overwrite_time: Arc<Galley>,
    pub(crate) shift_enter_soft: Arc<Galley>,
    pub(crate) syntax_hl: Arc<Galley>,
    pub(crate) editbox_font_lbl: Arc<Galley>,
    pub(crate) editbox_font_size_lbl: Arc<Galley>,
    pub(crate) skip_ws_trans: Arc<Galley>,

    pub(crate) cps_group: Arc<Galley>,
    pub(crate) max_chars_lbl: Arc<Galley>,
    pub(crate) cps_pair_lbl: Arc<Galley>,
    pub(crate) cps_slash: Arc<Galley>,
    pub(crate) ignore_ws: Arc<Galley>,
    pub(crate) ignore_punct: Arc<Galley>,

    pub(crate) grid_group: Arc<Galley>,
    pub(crate) highlight_visible: Arc<Galley>,
    pub(crate) hide_karaoke_markers: Arc<Galley>,
    pub(crate) hidden_marker_lbl: Arc<Galley>,
    pub(crate) marker_labels: [&'static str; 4],
    pub(crate) marker_galleys: [Arc<Galley>; 4],
    pub(crate) grid_font_lbl: Arc<Galley>,
    pub(crate) grid_size_lbl: Arc<Galley>,
    pub(crate) header_tint_lbl: Arc<Galley>,
    pub(crate) linenum_tint_lbl: Arc<Galley>,
    pub(crate) reset_btn: Arc<Galley>,
    pub(crate) bundled_font_galley: Arc<Galley>,
    pub(crate) custom_edit_face: Option<(String, Arc<Galley>)>,
    pub(crate) custom_grid_face: Option<(String, Arc<Galley>)>,
    pub(crate) popup_ids_cache: Option<(egui::Id, InterfacePopupIds)>,
}

impl InterfaceGalleyCache {
    #[allow(clippy::too_many_lines)]
    pub(crate) fn build(ui: &Ui, catalog: &Catalog) -> Self {
        let style = ui.style();
        let body_font = TextStyle::Body.resolve(style);
        let button_font = TextStyle::Button.resolve(style);
        let grp_font = egui::FontId::proportional(11.5);
        let bundled_lbl = catalog
            .get("prefs-iface-font-bundled-default")
            .unwrap_or("HLouis Sans (Bundled)");
        let marker_labels = [
            catalog
                .get("prefs-iface-marker-circle")
                .unwrap_or("Aegisub circle"),
            catalog.get("prefs-iface-marker-dot").unwrap_or("Small dot"),
            catalog
                .get("prefs-iface-marker-sun")
                .unwrap_or("Aegisub sun"),
            catalog.get("prefs-iface-marker-none").unwrap_or("None"),
        ];
        ui.ctx().fonts_mut(|f| {
            let shift_txt = localized_fallback(
                catalog,
                "prefs-iface-shift-enter-soft",
                r"Shift+Enter adds \n",
                r"Shift+Enter thêm \n",
            );
            let skip_ws_txt = localized_fallback(
                catalog,
                "prefs-iface-skip-ws-trans",
                "Skip whitespace in Translation Assistant",
                "Bỏ qua khoảng trắng trong Trợ lý dịch",
            );
            let hl_vis_txt = localized_fallback(
                catalog,
                "prefs-iface-highlight-visible",
                "Highlight visible subtitles",
                "Làm nổi bật dòng đang hiện",
            );
            let hide_kar_txt = localized_fallback(
                catalog,
                "prefs-iface-hide-karaoke-short",
                "Hide markers for karaoke-only blocks",
                "Ẩn ký hiệu khối chỉ có karaoke",
            );
            let shift_enter_soft = f.layout(
                shift_txt.to_owned(),
                body_font.clone(),
                Color32::PLACEHOLDER,
                235.0,
            );
            let skip_ws_trans = f.layout(
                skip_ws_txt.to_owned(),
                body_font.clone(),
                Color32::PLACEHOLDER,
                235.0,
            );
            let highlight_visible = f.layout(
                hl_vis_txt.to_owned(),
                body_font.clone(),
                Color32::PLACEHOLDER,
                222.0,
            );
            let hide_karaoke_markers = f.layout(
                hide_kar_txt.to_owned(),
                body_font.clone(),
                Color32::PLACEHOLDER,
                232.0,
            );

            let mut layout = |text: &str, font: &egui::FontId| {
                f.layout_no_wrap(text.to_owned(), font.clone(), Color32::PLACEHOLDER)
            };
            let font_sz_txt = localized_fallback(
                catalog,
                "prefs-iface-font-size-short",
                "Font size (pt):",
                "Cỡ chữ (pt):",
            );
            let cps_pair_txt = localized_fallback(
                catalog,
                "prefs-iface-cps-pair",
                "CPS warning / error:",
                "Cảnh báo / lỗi CPS:",
            );
            let size_short_txt = localized_fallback(catalog, "dlg-style-ed-size", "Size:", "Cỡ:");
            let cps_group_txt = localized_fallback(
                catalog,
                "prefs-iface-section-cps",
                "Character Counter & CPS",
                "Bộ đếm ký tự & CPS",
            );
            let ignore_ws_txt = localized_fallback(
                catalog,
                "prefs-iface-ignore-ws-short",
                "Ignore whitespace",
                "Bỏ qua khoảng trắng",
            );
            let ignore_punct_txt = localized_fallback(
                catalog,
                "prefs-iface-ignore-punct-short",
                "Ignore punctuation",
                "Bỏ qua dấu câu",
            );

            Self {
                theme_group: layout(
                    localized_fallback(
                        catalog,
                        "prefs-iface-eye-schedule-group",
                        "Eye Comfort Schedule",
                        "Lịch Bảo vệ mắt",
                    ),
                    &grp_font,
                ),
                eye_schedule: layout(
                    catalog
                        .get("prefs-eye-comfort-schedule")
                        .unwrap_or("Schedule Eye Comfort automatically"),
                    &body_font,
                ),
                eye_from: layout(
                    catalog.get("prefs-eye-comfort-from").unwrap_or("From:"),
                    &body_font,
                ),
                eye_to: layout(
                    catalog.get("prefs-eye-comfort-to").unwrap_or("To:"),
                    &body_font,
                ),
                colon: layout(":", &button_font),

                editbox_group: layout(
                    catalog
                        .get("prefs-iface-section-editbox")
                        .unwrap_or("Edit Box"),
                    &grp_font,
                ),
                call_tips: layout(
                    localized_fallback(
                        catalog,
                        "prefs-iface-enable-call-tips",
                        "Show ASS tag call tips while typing",
                        "Hiện gợi ý cú pháp thẻ ASS khi gõ",
                    ),
                    &body_font,
                ),
                overwrite_time: layout(
                    localized_fallback(
                        catalog,
                        "prefs-iface-overwrite-time",
                        "Overwrite digits in time boxes",
                        "Ghi đè chữ số trong ô thời gian",
                    ),
                    &body_font,
                ),
                shift_enter_soft,
                syntax_hl: layout(
                    localized_fallback(
                        catalog,
                        "prefs-iface-syntax-hl",
                        "Enable ASS override syntax highlighting",
                        "Bật tô màu cú pháp thẻ ASS",
                    ),
                    &body_font,
                ),
                editbox_font_lbl: layout(
                    catalog
                        .get("prefs-iface-editbox-font-face")
                        .unwrap_or("Edit Box font:"),
                    &body_font,
                ),
                editbox_font_size_lbl: layout(font_sz_txt, &body_font),
                skip_ws_trans,

                cps_group: layout(cps_group_txt, &grp_font),
                max_chars_lbl: layout(
                    localized_fallback(
                        catalog,
                        "prefs-iface-max-chars",
                        "Target max characters per line:",
                        "Số ký tự tối đa mỗi dòng:",
                    ),
                    &body_font,
                ),
                cps_pair_lbl: layout(cps_pair_txt, &body_font),
                cps_slash: layout("/", &body_font),
                ignore_ws: layout(ignore_ws_txt, &body_font),
                ignore_punct: layout(ignore_punct_txt, &body_font),

                grid_group: layout(
                    catalog.get("prefs-iface-grid").unwrap_or("Subtitle Grid"),
                    &grp_font,
                ),
                highlight_visible,
                hide_karaoke_markers,
                hidden_marker_lbl: layout(
                    catalog
                        .get("prefs-iface-hidden-marker")
                        .unwrap_or("Hidden tag marker:"),
                    &body_font,
                ),
                marker_labels,
                marker_galleys: [
                    layout(marker_labels[0], &button_font),
                    layout(marker_labels[1], &button_font),
                    layout(marker_labels[2], &button_font),
                    layout(marker_labels[3], &button_font),
                ],
                grid_font_lbl: layout(
                    catalog
                        .get("prefs-iface-grid-font-face")
                        .unwrap_or("Grid font:"),
                    &body_font,
                ),
                grid_size_lbl: layout(size_short_txt, &body_font),
                header_tint_lbl: layout(
                    catalog
                        .get("prefs-iface-header-tint")
                        .unwrap_or("Grid header tint:"),
                    &body_font,
                ),
                linenum_tint_lbl: layout(
                    catalog
                        .get("prefs-iface-linenum-tint")
                        .unwrap_or("Line-number column tint:"),
                    &body_font,
                ),
                reset_btn: layout(
                    catalog.get("btn-reset-plain").unwrap_or("Reset"),
                    &button_font,
                ),
                bundled_font_galley: layout(bundled_lbl, &button_font),
                custom_edit_face: None,
                custom_grid_face: None,
                popup_ids_cache: None,
            }
        })
    }

    #[inline]
    fn popup_ids(&mut self, ui: &Ui) -> InterfacePopupIds {
        let uid = ui.scope_id();
        if let Some((cached_uid, ids)) = self.popup_ids_cache
            && cached_uid == uid
        {
            return ids;
        }
        let ids = InterfacePopupIds::from_page_ui(ui);
        self.popup_ids_cache = Some((uid, ids));
        ids
    }

    fn face_galley(&mut self, ui: &Ui, face: &str, is_grid: bool) -> Arc<Galley> {
        if face.is_empty() || face.eq_ignore_ascii_case(DEFAULT_UI_FONT_NAME) {
            return Arc::clone(&self.bundled_font_galley);
        }
        let slot = if is_grid {
            &mut self.custom_grid_face
        } else {
            &mut self.custom_edit_face
        };
        if let Some((ref cached, ref g)) = *slot
            && cached == face
        {
            return Arc::clone(g);
        }
        let btn_font = TextStyle::Button.resolve(ui.style());
        let g = ui
            .ctx()
            .fonts_mut(|f| f.layout_no_wrap(face.to_owned(), btn_font, Color32::PLACEHOLDER));
        *slot = Some((face.to_owned(), Arc::clone(&g)));
        g
    }
}

fn show_cached_closed_combo(
    ui: &mut Ui,
    (id_salt, popup_id): (&str, egui::Id),
    label: &Arc<Galley>,
    selected_galley: &Arc<Galley>,
    max_box_w: f32,
    has_accesskit: bool,
    popup_content: impl FnOnce(&mut Ui, f32),
) {
    let pad = ui.spacing().button_padding;
    let gap = ui.spacing().item_spacing.x;
    let arrow_w = 14.0_f32;
    let box_w = (selected_galley.size().x + pad.x * 2.0 + arrow_w)
        .max(76.0)
        .min(max_box_w);
    let box_h = (selected_galley.size().y + pad.y * 2.0).max(ui.spacing().interact_size.y);
    let row_h = box_h.max(label.size().y);
    let total_w = label.size().x + gap + box_w;

    let (_, row_rect) = ui.allocate_space(Vec2::new(total_w, row_h));
    let lbl_pos = egui::pos2(row_rect.min.x, row_rect.center().y - label.size().y * 0.5);
    let box_rect = egui::Rect::from_min_size(
        egui::pos2(
            row_rect.min.x + label.size().x + gap,
            row_rect.center().y - box_h * 0.5,
        ),
        Vec2::new(box_w, box_h),
    );
    let combo_id = ui.scope_id().with(("pref_combo_box", id_salt));
    let resp = ui.interact(box_rect, combo_id, Sense::click());
    if has_accesskit || resp.clicked() || resp.gained_focus() {
        let lbl_id = ui.scope_id().with(("pref_combo_lbl", id_salt));
        if has_accesskit {
            let lr = ui.interact(
                egui::Rect::from_min_size(lbl_pos, label.size()),
                lbl_id,
                Sense::hover(),
            );
            lr.widget_info(|| {
                egui::WidgetInfo::labeled(egui::Role::Label, ui.is_enabled(), label.text())
            });
        }
        resp.widget_info(|| {
            egui::WidgetInfo::labeled(
                egui::Role::ComboBox,
                ui.is_enabled(),
                selected_galley.text(),
            )
        });
        if has_accesskit {
            crate::clip_offscreen_scroll_a11y(ui, &resp);
        }
    }
    if ui.is_rect_visible(row_rect) {
        let painter = ui.painter();
        painter.galley(lbl_pos, Arc::clone(label), ui.visuals().text_color());
        let visuals = ui.style().interact(&resp);
        painter.rect(
            box_rect,
            visuals.corner_radius,
            visuals.weak_bg_fill,
            visuals.bg_stroke,
            egui::StrokeKind::Inside,
        );
        let text_clip = egui::Rect::from_min_max(
            egui::pos2(box_rect.min.x + pad.x, box_rect.min.y),
            egui::pos2(
                (box_rect.max.x - arrow_w).max(box_rect.min.x + pad.x),
                box_rect.max.y,
            ),
        );
        let text_pos = egui::pos2(
            text_clip.min.x,
            box_rect.center().y - selected_galley.size().y * 0.5,
        );
        painter
            .with_clip_rect(ui.painter().clip_rect().intersect(text_clip))
            .galley(text_pos, Arc::clone(selected_galley), visuals.text_color());
        let cx = box_rect.max.x - arrow_w * 0.5 - 2.0;
        let cy = box_rect.center().y;
        let st = egui::Stroke::new(1.2, visuals.text_color());
        painter.line_segment(
            [egui::pos2(cx - 3.5, cy - 1.5), egui::pos2(cx, cy + 2.0)],
            st,
        );
        painter.line_segment(
            [egui::pos2(cx, cy + 2.0), egui::pos2(cx + 3.5, cy - 1.5)],
            st,
        );
    }
    // Keep the combo popup below the app's caption bar (`client_rect`) by opening on the side
    // with more room and capping the inner scroll list to fit that side (W22 G2).
    let client = ui_theme::modal::client_rect(ui.ctx());
    let room_below = (client.max.y - box_rect.max.y - 16.0).max(0.0);
    let room_above = (box_rect.min.y - client.min.y - 16.0).max(0.0);
    let (popup_align, max_popup_h) = if room_below >= room_above {
        (egui::RectAlign::BOTTOM_START, room_below.clamp(80.0, 240.0))
    } else {
        (egui::RectAlign::TOP_START, room_above.clamp(80.0, 240.0))
    };
    Popup::menu(&resp)
        .id(popup_id)
        .align(popup_align)
        .align_alternatives(&[])
        .close_behavior(PopupCloseBehavior::CloseOnClickOutside)
        .show(|ui| popup_content(ui, max_popup_h));
}

enum IfaceCell<'a> {
    Empty,
    Check {
        label: &'a Arc<Galley>,
        checked: &'a mut bool,
    },
    DragU32 {
        slot: usize,
        label: &'a Arc<Galley>,
        num_galley: Arc<Galley>,
        value: &'a mut u32,
        min: f64,
        max: f64,
    },
    Combo {
        popup_id: egui::Id,
        label: &'a Arc<Galley>,
        sel_galley: &'a Arc<Galley>,
        max_box_w: f32,
    },
    ComboDragU32 {
        popup_id: egui::Id,
        c_label: &'a Arc<Galley>,
        c_sel_galley: &'a Arc<Galley>,
        c_max_box_w: f32,
        slot: usize,
        d_label: &'a Arc<Galley>,
        d_num_galley: Arc<Galley>,
        d_value: &'a mut u32,
        d_min: f64,
        d_max: f64,
    },
    CpsPair {
        label: &'a Arc<Galley>,
        slash: &'a Arc<Galley>,
        g_warn: Arc<Galley>,
        g_err: Arc<Galley>,
        warn: &'a mut u32,
        err: &'a mut u32,
    },
    Tint {
        popup_id: egui::Id,
        label: &'a Arc<Galley>,
        reset_lbl: &'a Arc<Galley>,
        default_rgba: [u8; 4],
        color_opt: &'a mut Option<[u8; 4]>,
    },
}

type ClippedGalley = (egui::Rect, egui::Pos2, Arc<Galley>, Color32);

#[inline]
fn push_clipped_slot(
    slots: &mut [Option<ClippedGalley>; 8],
    count: &mut usize,
    item: Option<ClippedGalley>,
) {
    if let Some(entry) = item
        && *count < slots.len()
    {
        slots[*count] = Some(entry);
        *count += 1;
    }
}

#[allow(clippy::too_many_arguments)]
fn push_iface_combo_clipped(
    out: &mut Vec<egui::Shape>,
    text_col: Color32,
    wv: &egui::style::WidgetVisuals,
    hovered: bool,
    palette: &theme::Palette,
    ppp: f32,
    origin: egui::Pos2,
    row_h: f32,
    gap_x: f32,
    pad_x: f32,
    box_sz: Vec2,
    label: &Arc<Galley>,
    sel: &Arc<Galley>,
) -> Option<ClippedGalley> {
    let lbl_y = origin.y + (row_h - label.size().y) * 0.5;
    out.push(egui::Shape::galley(
        egui::pos2(origin.x, lbl_y),
        Arc::clone(label),
        text_col,
    ));
    let box_rect = egui::Rect::from_min_size(
        egui::pos2(
            origin.x + label.size().x + gap_x,
            origin.y + (row_h - box_sz.y) * 0.5,
        ),
        box_sz,
    );
    push_cyber_well_box(out, box_rect, wv, hovered, true, palette, ppp);
    let arrow_w = 14.0_f32;
    let text_clip = egui::Rect::from_min_max(
        egui::pos2(box_rect.min.x + pad_x, box_rect.min.y),
        egui::pos2(
            (box_rect.max.x - arrow_w).max(box_rect.min.x + pad_x),
            box_rect.max.y,
        ),
    );
    let sel_pos = egui::pos2(text_clip.min.x, box_rect.center().y - sel.size().y * 0.5);
    let clipped = if sel.size().x <= text_clip.width() {
        out.push(egui::Shape::galley(
            sel_pos,
            Arc::clone(sel),
            wv.text_color(),
        ));
        None
    } else {
        Some((text_clip, sel_pos, Arc::clone(sel), wv.text_color()))
    };
    let cx = box_rect.max.x - arrow_w * 0.5 - 2.0;
    let cy = box_rect.center().y;
    let st = egui::Stroke::new(1.2, wv.text_color());
    out.push(egui::Shape::line_segment(
        [egui::pos2(cx - 3.5, cy - 1.5), egui::pos2(cx, cy + 2.0)],
        st,
    ));
    out.push(egui::Shape::line_segment(
        [egui::pos2(cx, cy + 2.0), egui::pos2(cx + 3.5, cy - 1.5)],
        st,
    ));
    clipped
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn drag_update_u32(ui: &Ui, slot: usize, target: &mut u32, min: f64, max: f64, delta: f64) {
    if delta == 0.0 {
        return;
    }
    let id = ui.scope_id().with(("pref_drag_box", slot));
    let precise = ui
        .data_mut(|d| d.get_temp::<f64>(id))
        .unwrap_or(f64::from(*target))
        + delta;
    ui.data_mut(|d| d.insert_temp::<f64>(id, precise));
    *target = precise.round().clamp(min, max).max(0.0) as u32;
}

#[allow(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    clippy::similar_names
)]
fn show_fast_eye_group(
    ui: &mut Ui,
    num_galleys: &mut [Option<(u64, Arc<Galley>)>; 15],
    active_drag_slot: &mut Option<usize>,
    pending_drag_focus_slot: &mut Option<usize>,
    settings: &mut AppSettings,
    palette: &theme::Palette,
    ppp: f32,
    cache: &InterfaceGalleyCache,
    shapes_buf: &mut Vec<egui::Shape>,
    clipped_slots: &mut [Option<ClippedGalley>; 8],
    clipped_n: &mut usize,
) -> bool {
    let spacing = ui.spacing();
    let pad = spacing.button_padding;
    let gap_x = spacing.item_spacing.x;
    let icon_w = spacing.icon_width;
    let icon_gap = spacing.icon_spacing;
    let interact_y = spacing.interact_size.y;

    let from_m = settings.appearance.eye_comfort_from_min;
    let to_m = settings.appearance.eye_comfort_to_min;
    let f_hh = u64::from((from_m / 60).min(23));
    let f_mm = u64::from((from_m % 60).min(59));
    let t_hh = u64::from((to_m / 60).min(23));
    let t_mm = u64::from((to_m % 60).min(59));

    let g_fh = crate::ChromeGalleyCache::numeric_galley_in_slots(num_galleys, ui, 6, f_hh, true);
    let g_fm = crate::ChromeGalleyCache::numeric_galley_in_slots(num_galleys, ui, 7, f_mm, true);
    let g_th = crate::ChromeGalleyCache::numeric_galley_in_slots(num_galleys, ui, 8, t_hh, true);
    let g_tm = crate::ChromeGalleyCache::numeric_galley_in_slots(num_galleys, ui, 9, t_mm, true);

    let box_fh = Vec2::new(
        (g_fh.size().x + pad.x * 2.0).max(28.0),
        (g_fh.size().y + pad.y * 2.0).max(interact_y),
    );
    let box_fm = Vec2::new(
        (g_fm.size().x + pad.x * 2.0).max(28.0),
        (g_fm.size().y + pad.y * 2.0).max(interact_y),
    );
    let box_th = Vec2::new(
        (g_th.size().x + pad.x * 2.0).max(28.0),
        (g_th.size().y + pad.y * 2.0).max(interact_y),
    );
    let box_tm = Vec2::new(
        (g_tm.size().x + pad.x * 2.0).max(28.0),
        (g_tm.size().y + pad.y * 2.0).max(interact_y),
    );

    let chk_w = icon_w + icon_gap + cache.eye_schedule.size().x;
    let from_w =
        cache.eye_from.size().x + gap_x + box_fh.x + 2.0 + cache.colon.size().x + 2.0 + box_fm.x;
    let to_w =
        cache.eye_to.size().x + gap_x + box_th.x + 2.0 + cache.colon.size().x + 2.0 + box_tm.x;
    let avail = ui.available_rect_before_wrap();
    let sizing = ui.is_sizing_pass() || !avail.right().is_finite();
    // Flow checkbox | From | To like a wrapping row: on narrow pages From and To move to the
    // next line(s) instead of running past the card (no allocation, three fixed segments).
    let seg_w = [chk_w, from_w, to_w];
    let seg_gap = [0.0_f32, 14.0, 10.0];
    // A sizing pass asks for the narrowest layout: one segment per line.
    let flow_w = if sizing { 0.0 } else { avail.width() - 16.0 };
    let mut seg_at = [(0.0_f32, 0_u8); 3];
    let mut line = 0_u8;
    let mut line_x = 0.0_f32;
    let mut widest = 0.0_f32;
    for i in 0..3 {
        let x = if i == 0 { 0.0 } else { line_x + seg_gap[i] };
        if i > 0 && x + seg_w[i] > flow_w {
            line += 1;
            seg_at[i] = (0.0, line);
            line_x = seg_w[i];
        } else {
            seg_at[i] = (x, line);
            line_x = x + seg_w[i];
        }
        widest = widest.max(line_x);
    }
    let lines = f32::from(line + 1);
    let min_inner_w = cache.theme_group.size().x.max(widest);
    let outer_w = if sizing {
        min_inner_w + 16.0
    } else {
        avail.width().max(min_inner_w + 16.0)
    };
    let title_h = cache.theme_group.size().y.clamp(12.0, 32.0);
    let top_pad = (title_h + 4.0).ceil();
    let row_h = interact_y.max(cache.eye_schedule.size().y).max(box_fh.y);
    let line_gap = spacing.item_spacing.y;
    let outer_size = Vec2::new(
        outer_w,
        top_pad + row_h * lines + line_gap * (lines - 1.0) + 8.0,
    );
    let (outer_rect, resp) = ui.allocate_exact_size(outer_size, Sense::click_and_drag());

    let seg_origin = |i: usize| {
        let (dx, line_idx) = seg_at[i];
        egui::pos2(
            outer_rect.min.x + 8.0 + dx,
            outer_rect.min.y + top_pad + f32::from(line_idx) * (row_h + line_gap),
        )
    };
    let chk_rect = egui::Rect::from_min_size(seg_origin(0), Vec2::new(chk_w, row_h));
    let egui::Pos2 {
        x: mut cur_x,
        y: y0,
    } = seg_origin(1);
    let from_lbl_pos = egui::pos2(cur_x, y0 + (row_h - cache.eye_from.size().y) * 0.5);
    cur_x += cache.eye_from.size().x + gap_x;
    let fh_rect =
        egui::Rect::from_min_size(egui::pos2(cur_x, y0 + (row_h - box_fh.y) * 0.5), box_fh);
    cur_x += box_fh.x + 2.0;
    let colon1_pos = egui::pos2(cur_x, y0 + (row_h - cache.colon.size().y) * 0.5);
    cur_x += cache.colon.size().x + 2.0;
    let fm_rect =
        egui::Rect::from_min_size(egui::pos2(cur_x, y0 + (row_h - box_fm.y) * 0.5), box_fm);
    let egui::Pos2 {
        x: mut cur_x,
        y: y0,
    } = seg_origin(2);
    let to_lbl_pos = egui::pos2(cur_x, y0 + (row_h - cache.eye_to.size().y) * 0.5);
    cur_x += cache.eye_to.size().x + gap_x;
    let th_rect =
        egui::Rect::from_min_size(egui::pos2(cur_x, y0 + (row_h - box_th.y) * 0.5), box_th);
    cur_x += box_th.x + 2.0;
    let colon2_pos = egui::pos2(cur_x, y0 + (row_h - cache.colon.size().y) * 0.5);
    cur_x += cache.colon.size().x + 2.0;
    let tm_rect =
        egui::Rect::from_min_size(egui::pos2(cur_x, y0 + (row_h - box_tm.y) * 0.5), box_tm);

    let sched_on = settings.appearance.eye_comfort_schedule_enabled;
    let hover_pos = resp.hover_pos();
    let clicked = resp.clicked();
    let dragging = resp.dragged() || resp.is_pointer_button_down_on();
    let act_pos = hover_pos.or_else(|| resp.interact_pointer_pos());
    let mut theme_changed = false;

    let hov_chk = hover_pos.is_some_and(|p| chk_rect.contains(p));
    let hov_fh = sched_on && hover_pos.is_some_and(|p| fh_rect.contains(p));
    let hov_fm = sched_on && hover_pos.is_some_and(|p| fm_rect.contains(p));
    let hov_th = sched_on && hover_pos.is_some_and(|p| th_rect.contains(p));
    let hov_tm = sched_on && hover_pos.is_some_and(|p| tm_rect.contains(p));

    if hov_fh {
        *active_drag_slot = Some(6);
    } else if hov_fm {
        *active_drag_slot = Some(7);
    } else if hov_th {
        *active_drag_slot = Some(8);
    } else if hov_tm {
        *active_drag_slot = Some(9);
    }

    if clicked && act_pos.is_some_and(|p| chk_rect.contains(p)) {
        settings.appearance.eye_comfort_schedule_enabled = !sched_on;
        theme_changed = true;
    } else if sched_on && (clicked || dragging) {
        let delta = if dragging {
            f64::from(resp.drag_delta().x - resp.drag_delta().y)
        } else {
            0.0
        };
        let mut drag_hm =
            |target_mins: &mut u16, rect: egui::Rect, slot: usize, is_hour: bool| -> bool {
                if !act_pos.is_some_and(|p| rect.contains(p)) {
                    return false;
                }
                *active_drag_slot = Some(slot);
                if clicked {
                    *pending_drag_focus_slot = Some(slot);
                }
                if delta != 0.0 {
                    let mut h = (*target_mins / 60).min(23);
                    let mut m = (*target_mins % 60).min(59);
                    let max_v = if is_hour { 23.0 } else { 59.0 };
                    let id = ui.scope_id().with(("pref_time_box", slot));
                    let base = if is_hour { f64::from(h) } else { f64::from(m) };
                    let p = ui.data_mut(|d| d.get_temp::<f64>(id)).unwrap_or(base) + delta;
                    ui.data_mut(|d| d.insert_temp::<f64>(id, p));
                    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                    let clamped = p.round().clamp(0.0, max_v) as u16;
                    if is_hour {
                        h = clamped;
                    } else {
                        m = clamped;
                    }
                    *target_mins = (h * 60 + m).min(1_439);
                    return true;
                }
                false
            };
        if drag_hm(
            &mut settings.appearance.eye_comfort_from_min,
            fh_rect,
            6,
            true,
        ) || drag_hm(
            &mut settings.appearance.eye_comfort_from_min,
            fm_rect,
            7,
            false,
        ) || drag_hm(
            &mut settings.appearance.eye_comfort_to_min,
            th_rect,
            8,
            true,
        ) || drag_hm(
            &mut settings.appearance.eye_comfort_to_min,
            tm_rect,
            9,
            false,
        ) {
            theme_changed = true;
        }
        ui.ctx().request_repaint();
    }

    if ui.is_rect_visible(outer_rect) {
        let visuals = ui.visuals();
        let clipped_title = push_cyber_card_shell_and_title(
            shapes_buf,
            outer_rect,
            palette,
            Some(&cache.theme_group),
            ppp,
        );
        push_clipped_slot(clipped_slots, clipped_n, clipped_title);
        let w_inactive = &visuals.widgets.inactive;
        let w_hovered = &visuals.widgets.hovered;
        let w_disabled = &visuals.widgets.noninteractive;
        let text_enabled = visuals.text_color();
        let text_disabled = w_disabled.fg_stroke.color;

        push_gen_check(
            shapes_buf,
            if hov_chk { w_hovered } else { w_inactive },
            chk_rect.min,
            row_h,
            icon_w,
            icon_gap,
            settings.appearance.eye_comfort_schedule_enabled,
            Some(&cache.eye_schedule),
        );
        let sub_col = if sched_on {
            text_enabled
        } else {
            text_disabled
        };
        shapes_buf.push(egui::Shape::galley(
            from_lbl_pos,
            Arc::clone(&cache.eye_from),
            sub_col,
        ));
        shapes_buf.push(egui::Shape::galley(
            colon1_pos,
            Arc::clone(&cache.colon),
            sub_col,
        ));
        shapes_buf.push(egui::Shape::galley(
            to_lbl_pos,
            Arc::clone(&cache.eye_to),
            sub_col,
        ));
        shapes_buf.push(egui::Shape::galley(
            colon2_pos,
            Arc::clone(&cache.colon),
            sub_col,
        ));

        for (r, g, hov) in [
            (fh_rect, &g_fh, hov_fh),
            (fm_rect, &g_fm, hov_fm),
            (th_rect, &g_th, hov_th),
            (tm_rect, &g_tm, hov_tm),
        ] {
            let wv = if !sched_on {
                w_disabled
            } else if hov {
                w_hovered
            } else {
                w_inactive
            };
            push_cyber_well_box(shapes_buf, r, wv, hov, sched_on, palette, ppp);
            shapes_buf.push(egui::Shape::galley(
                egui::pos2(
                    r.center().x - g.size().x * 0.5,
                    r.center().y - g.size().y * 0.5,
                ),
                Arc::clone(g),
                wv.text_color(),
            ));
        }
    }

    theme_changed
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn show_fast_iface_two_col<const ROWS: usize>(
    ui: &mut Ui,
    palette: &theme::Palette,
    ppp: f32,
    fallback_click_pos: Option<egui::Pos2>,
    fallback_interact_pos: Option<egui::Pos2>,
    title_galley: &Arc<Galley>,
    active_drag_slot: &mut Option<usize>,
    pending_focus_slot: &mut Option<usize>,
    shapes_buf: &mut Vec<egui::Shape>,
    clipped_slots: &mut [Option<ClippedGalley>; 8],
    clipped_n: &mut usize,
    mut grid: [[IfaceCell<'_>; 2]; ROWS],
) {
    let spacing = ui.spacing();
    let pad = spacing.button_padding;
    let gap_x = spacing.item_spacing.x;
    let gap_y = spacing.item_spacing.y;
    let col_gap = 12.0_f32;
    let interact_sz = spacing.interact_size;
    let icon_w = spacing.icon_width;
    let icon_gap = spacing.icon_spacing;
    let swatch_w = 28.0_f32;
    let swatch_h = interact_sz.y.max(18.0);
    let arrow_w = 14.0_f32;

    let mut row_hs = [0.0_f32; ROWS];
    let mut cell_ws = [[0.0_f32; 2]; ROWS];

    for (r, row) in grid.iter().enumerate() {
        for (c, cell) in row.iter().enumerate() {
            let (w, h) = match cell {
                IfaceCell::Empty => (0.0, 0.0),
                IfaceCell::Check { label, .. } => (
                    icon_w + icon_gap + label.size().x,
                    label.size().y.max(icon_w).max(interact_sz.y),
                ),
                IfaceCell::DragU32 {
                    label, num_galley, ..
                } => {
                    let bw = (num_galley.size().x + pad.x * 2.0).max(interact_sz.x);
                    let bh = (num_galley.size().y + pad.y * 2.0).max(interact_sz.y);
                    (label.size().x + gap_x + bw, bh.max(label.size().y))
                }
                IfaceCell::Combo {
                    label, sel_galley, ..
                } => {
                    // Natural width: the column split below decides how much room it gets.
                    let bw = (sel_galley.size().x + pad.x * 2.0 + arrow_w).max(76.0);
                    let bh = (sel_galley.size().y + pad.y * 2.0).max(interact_sz.y);
                    (label.size().x + gap_x + bw, bh.max(label.size().y))
                }
                IfaceCell::ComboDragU32 {
                    c_label,
                    c_sel_galley,
                    d_label,
                    d_num_galley,
                    ..
                } => {
                    let cw = (c_sel_galley.size().x + pad.x * 2.0 + arrow_w).max(76.0);
                    let ch = (c_sel_galley.size().y + pad.y * 2.0).max(interact_sz.y);
                    let dw = (d_num_galley.size().x + pad.x * 2.0).max(interact_sz.x);
                    let dh = (d_num_galley.size().y + pad.y * 2.0).max(interact_sz.y);
                    (
                        c_label.size().x + gap_x + cw + gap_x + d_label.size().x + gap_x + dw,
                        ch.max(dh).max(c_label.size().y).max(d_label.size().y),
                    )
                }
                IfaceCell::CpsPair {
                    label,
                    slash,
                    g_warn,
                    g_err,
                    ..
                } => {
                    let w1 = (g_warn.size().x + pad.x * 2.0).max(interact_sz.x);
                    let w2 = (g_err.size().x + pad.x * 2.0).max(interact_sz.x);
                    let bh = (g_warn.size().y.max(g_err.size().y) + pad.y * 2.0).max(interact_sz.y);
                    (
                        label.size().x + gap_x + w1 + gap_x + slash.size().x + gap_x + w2,
                        bh.max(label.size().y),
                    )
                }
                IfaceCell::Tint {
                    label, reset_lbl, ..
                } => {
                    let rw = reset_lbl.size().x + pad.x * 2.0;
                    (
                        icon_w + icon_gap + label.size().x + gap_x + swatch_w + gap_x + rw,
                        swatch_h.max(label.size().y),
                    )
                }
            };
            cell_ws[r][c] = w;
            row_hs[r] = row_hs[r].max(h);
        }
    }

    let title_h = title_galley.size().y.clamp(12.0, 32.0);
    let top_pad = (title_h + 4.0).ceil();
    let avail = ui.available_rect_before_wrap();
    let sizing = ui.is_sizing_pass() || !avail.right().is_finite();
    // Narrow page: a row whose two cells do not fit side by side puts its right cell under its
    // left cell (same tab order); the other rows keep the Aegisub two-column layout. Rows are
    // stacked widest-first until the remaining columns fit. A row with an empty right cell spans
    // the card and never constrains the columns. Fixed-size arrays only: no allocation.
    let solo = |r: usize| matches!(grid[r][1], IfaceCell::Empty);
    let mut row_st = [false; ROWS];
    let (mut c0_w, mut c1_w);
    loop {
        (c0_w, c1_w) = (0.0_f32, 0.0_f32);
        for r in 0..ROWS {
            if !row_st[r] && !solo(r) {
                c0_w = c0_w.max(cell_ws[r][0]);
                c1_w = c1_w.max(cell_ws[r][1]);
            }
        }
        // A sizing pass (egui runs one when a resize drag starts) asks for the narrowest
        // layout: keep stacking until every row is stacked so the dialog can shrink.
        if !sizing && c0_w + col_gap + c1_w + 16.0 <= avail.width() {
            break;
        }
        let widest = (0..ROWS)
            .filter(|&r| !row_st[r] && !solo(r))
            .max_by(|&p, &q| {
                (cell_ws[p][0] + cell_ws[p][1]).total_cmp(&(cell_ws[q][0] + cell_ws[q][1]))
            });
        match widest {
            Some(r) => row_st[r] = true,
            None => break,
        }
    }
    let mut row_ys_rel = [0.0_f32; ROWS];
    let mut inner_h = 0.0_f32;
    let mut span_w = 0.0_f32;
    for r in 0..ROWS {
        if r > 0 {
            inner_h += gap_y;
        }
        row_ys_rel[r] = inner_h;
        inner_h += row_hs[r];
        if row_st[r] {
            inner_h += gap_y + row_hs[r];
            span_w = span_w.max(cell_ws[r][0]).max(cell_ws[r][1]);
        } else if solo(r) {
            span_w = span_w.max(cell_ws[r][0]);
        }
    }

    let min_inner_w = title_galley.size().x.max(span_w).max(if c0_w + c1_w > 0.0 {
        c0_w + col_gap + c1_w
    } else {
        0.0
    });
    let outer_w = if sizing {
        min_inner_w + 16.0
    } else {
        avail.width().max(min_inner_w + 16.0)
    };
    let inner_w = outer_w - 16.0;
    let col_w = ((inner_w - col_gap) * 0.5)
        .max(c0_w)
        .min((inner_w - col_gap - c1_w).max(c0_w));
    let col0_off = 8.0_f32;
    let col1_off = 8.0 + col_w + col_gap;
    // Let combo boxes use the width their cell really has (the full card when the row is
    // stacked or spans) instead of the caller's estimate, so long font names are not cut off.
    // A box only grows when its text is wider than the estimate, and never past its cell.
    for (r, row) in grid.iter_mut().enumerate() {
        let full = row_st[r] || matches!(row[1], IfaceCell::Empty);
        let col_ws = if full {
            [inner_w; 2]
        } else {
            [col_w, inner_w - col_gap - col_w]
        };
        for (cell, &cell_w) in row.iter_mut().zip(col_ws.iter()) {
            match cell {
                IfaceCell::Combo {
                    label, max_box_w, ..
                } => {
                    *max_box_w = max_box_w.max(cell_w - label.size().x - gap_x);
                }
                IfaceCell::ComboDragU32 {
                    c_label,
                    c_max_box_w,
                    d_label,
                    d_num_galley,
                    ..
                } => {
                    let dw = (d_num_galley.size().x + pad.x * 2.0).max(interact_sz.x);
                    let rest = gap_x + d_label.size().x + gap_x + dw;
                    *c_max_box_w = c_max_box_w.max(cell_w - c_label.size().x - gap_x - rest);
                }
                _ => {}
            }
        }
    }
    let outer_size = Vec2::new(outer_w, top_pad + inner_h + 8.0);
    let (outer_rect, resp) = ui.allocate_exact_size(outer_size, Sense::click_and_drag());

    let hover_pos = resp.hover_pos();
    let dragging = resp.dragged() || resp.is_pointer_button_down_on();
    let clicked = resp.clicked()
        || (!resp.dragged()
            && fallback_click_pos.is_some_and(|pos| {
                outer_rect.contains(pos)
                    && ui.clip_rect().contains(pos)
                    && ui.ctx().layer_id_at(pos) == Some(ui.layer_id())
            }));
    let drag_delta = if dragging {
        f64::from(resp.drag_delta().x - resp.drag_delta().y)
    } else {
        0.0
    };
    let act_pos = if clicked || dragging || hover_pos.is_some() {
        hover_pos
            .or_else(|| resp.interact_pointer_pos())
            .or(fallback_interact_pos)
    } else {
        None
    };
    let mut hovered_part: Option<(usize, usize, u8)> = None;

    let origin_at = |r: usize, c: usize| {
        let under = c == 1 && row_st[r];
        egui::pos2(
            outer_rect.min.x + if c == 0 || under { col0_off } else { col1_off },
            outer_rect.min.y
                + top_pad
                + row_ys_rel[r]
                + if under { row_hs[r] + gap_y } else { 0.0 },
        )
    };

    for (r, row) in grid.iter_mut().enumerate() {
        let rh = row_hs[r];
        for (c, cell) in row.iter_mut().enumerate() {
            let origin = origin_at(r, c);
            match cell {
                IfaceCell::Empty => {}
                IfaceCell::Check { checked, .. } => {
                    let rect = egui::Rect::from_min_size(origin, Vec2::new(cell_ws[r][c], rh));
                    if hover_pos.is_some_and(|p| rect.contains(p)) {
                        hovered_part = Some((r, c, 0));
                    }
                    if clicked && act_pos.is_some_and(|p| rect.contains(p)) {
                        **checked = !**checked;
                    }
                }
                IfaceCell::DragU32 {
                    slot,
                    label,
                    num_galley,
                    value,
                    min,
                    max,
                } => {
                    let bw = (num_galley.size().x + pad.x * 2.0).max(interact_sz.x);
                    let bh = (num_galley.size().y + pad.y * 2.0).max(interact_sz.y);
                    let box_rect = egui::Rect::from_min_size(
                        egui::pos2(
                            origin.x + label.size().x + gap_x,
                            origin.y + (rh - bh) * 0.5,
                        ),
                        Vec2::new(bw, bh),
                    );
                    if hover_pos.is_some_and(|p| box_rect.contains(p)) {
                        hovered_part = Some((r, c, 0));
                        *active_drag_slot = Some(*slot);
                    }
                    if (clicked || dragging) && act_pos.is_some_and(|p| box_rect.contains(p)) {
                        *active_drag_slot = Some(*slot);
                        if clicked {
                            *pending_focus_slot = Some(*slot);
                        }
                        drag_update_u32(ui, *slot, value, *min, *max, drag_delta);
                        ui.ctx().request_repaint();
                    }
                }
                IfaceCell::Combo {
                    popup_id,
                    label,
                    sel_galley,
                    max_box_w,
                } => {
                    let bw = (sel_galley.size().x + pad.x * 2.0 + arrow_w)
                        .max(76.0)
                        .min(*max_box_w);
                    let bh = (sel_galley.size().y + pad.y * 2.0).max(interact_sz.y);
                    let box_rect = egui::Rect::from_min_size(
                        egui::pos2(
                            origin.x + label.size().x + gap_x,
                            origin.y + (rh - bh) * 0.5,
                        ),
                        Vec2::new(bw, bh),
                    );
                    if hover_pos.is_some_and(|p| box_rect.contains(p)) {
                        hovered_part = Some((r, c, 0));
                    }
                    if clicked && act_pos.is_some_and(|p| box_rect.contains(p)) {
                        Popup::open_id(ui.ctx(), *popup_id);
                        ui.ctx().request_repaint();
                    }
                }
                IfaceCell::ComboDragU32 {
                    popup_id,
                    c_label,
                    c_sel_galley,
                    c_max_box_w,
                    slot,
                    d_label,
                    d_num_galley,
                    d_value,
                    d_min,
                    d_max,
                } => {
                    let cw = (c_sel_galley.size().x + pad.x * 2.0 + arrow_w)
                        .max(76.0)
                        .min(*c_max_box_w);
                    let ch = (c_sel_galley.size().y + pad.y * 2.0).max(interact_sz.y);
                    let c_box = egui::Rect::from_min_size(
                        egui::pos2(
                            origin.x + c_label.size().x + gap_x,
                            origin.y + (rh - ch) * 0.5,
                        ),
                        Vec2::new(cw, ch),
                    );
                    let dw = (d_num_galley.size().x + pad.x * 2.0).max(interact_sz.x);
                    let dh = (d_num_galley.size().y + pad.y * 2.0).max(interact_sz.y);
                    let dx = c_box.max.x + gap_x + d_label.size().x + gap_x;
                    let d_box = egui::Rect::from_min_size(
                        egui::pos2(dx, origin.y + (rh - dh) * 0.5),
                        Vec2::new(dw, dh),
                    );
                    if hover_pos.is_some_and(|p| c_box.contains(p)) {
                        hovered_part = Some((r, c, 0));
                    } else if hover_pos.is_some_and(|p| d_box.contains(p)) {
                        hovered_part = Some((r, c, 1));
                        *active_drag_slot = Some(*slot);
                    }
                    if clicked && act_pos.is_some_and(|p| c_box.contains(p)) {
                        Popup::open_id(ui.ctx(), *popup_id);
                        ui.ctx().request_repaint();
                    } else if (clicked || dragging) && act_pos.is_some_and(|p| d_box.contains(p)) {
                        *active_drag_slot = Some(*slot);
                        if clicked {
                            *pending_focus_slot = Some(*slot);
                        }
                        drag_update_u32(ui, *slot, d_value, *d_min, *d_max, drag_delta);
                        ui.ctx().request_repaint();
                    }
                }
                IfaceCell::CpsPair {
                    label,
                    slash,
                    g_warn,
                    g_err,
                    warn,
                    err,
                } => {
                    let w1 = (g_warn.size().x + pad.x * 2.0).max(interact_sz.x);
                    let w2 = (g_err.size().x + pad.x * 2.0).max(interact_sz.x);
                    let bh = (g_warn.size().y.max(g_err.size().y) + pad.y * 2.0).max(interact_sz.y);
                    let x1 = origin.x + label.size().x + gap_x;
                    let b1 = egui::Rect::from_min_size(
                        egui::pos2(x1, origin.y + (rh - bh) * 0.5),
                        Vec2::new(w1, bh),
                    );
                    let x2 = x1 + w1 + gap_x + slash.size().x + gap_x;
                    let b2 = egui::Rect::from_min_size(
                        egui::pos2(x2, origin.y + (rh - bh) * 0.5),
                        Vec2::new(w2, bh),
                    );
                    if hover_pos.is_some_and(|p| b1.contains(p)) {
                        hovered_part = Some((r, c, 0));
                        *active_drag_slot = Some(13);
                    } else if hover_pos.is_some_and(|p| b2.contains(p)) {
                        hovered_part = Some((r, c, 1));
                        *active_drag_slot = Some(14);
                    }
                    if (clicked || dragging) && act_pos.is_some_and(|p| b1.contains(p)) {
                        *active_drag_slot = Some(13);
                        if clicked {
                            *pending_focus_slot = Some(13);
                        }
                        drag_update_u32(ui, 13, warn, 1.0, 100.0, drag_delta);
                        ui.ctx().request_repaint();
                    } else if (clicked || dragging) && act_pos.is_some_and(|p| b2.contains(p)) {
                        *active_drag_slot = Some(14);
                        if clicked {
                            *pending_focus_slot = Some(14);
                        }
                        let wmin = f64::from(**warn);
                        drag_update_u32(ui, 14, err, wmin, 200.0, drag_delta);
                        ui.ctx().request_repaint();
                    }
                }
                IfaceCell::Tint {
                    popup_id,
                    label,
                    reset_lbl,
                    default_rgba,
                    color_opt,
                } => {
                    let chk_w = icon_w + icon_gap + label.size().x;
                    let reset_w = reset_lbl.size().x + pad.x * 2.0;
                    let chk_rect = egui::Rect::from_min_size(origin, Vec2::new(chk_w, rh));
                    let sw_rect = egui::Rect::from_min_size(
                        egui::pos2(origin.x + chk_w + gap_x, origin.y + (rh - swatch_h) * 0.5),
                        Vec2::new(swatch_w, swatch_h),
                    );
                    let rs_rect = egui::Rect::from_min_size(
                        egui::pos2(sw_rect.max.x + gap_x, origin.y + (rh - swatch_h) * 0.5),
                        Vec2::new(reset_w, swatch_h),
                    );
                    let active = color_opt.is_some();
                    if hover_pos.is_some_and(|p| chk_rect.contains(p)) {
                        hovered_part = Some((r, c, 0));
                    } else if hover_pos.is_some_and(|p| sw_rect.contains(p)) {
                        hovered_part = Some((r, c, 1));
                    } else if active && hover_pos.is_some_and(|p| rs_rect.contains(p)) {
                        hovered_part = Some((r, c, 2));
                    }
                    if clicked && act_pos.is_some_and(|p| chk_rect.contains(p)) {
                        **color_opt = if active { None } else { Some(*default_rgba) };
                    } else if clicked && act_pos.is_some_and(|p| sw_rect.contains(p)) {
                        Popup::open_id(ui.ctx(), *popup_id);
                        ui.ctx().request_repaint();
                    } else if active && clicked && act_pos.is_some_and(|p| rs_rect.contains(p)) {
                        **color_opt = None;
                    }
                }
            }
        }
    }

    if ui.is_rect_visible(outer_rect) {
        let visuals = ui.visuals();
        let clipped_title = push_cyber_card_shell_and_title(
            shapes_buf,
            outer_rect,
            palette,
            Some(title_galley),
            ppp,
        );
        push_clipped_slot(clipped_slots, clipped_n, clipped_title);
        let text_enabled = visuals.text_color();
        let w_inactive = &visuals.widgets.inactive;
        let w_hovered = &visuals.widgets.hovered;
        let w_disabled = &visuals.widgets.noninteractive;

        for (r, row) in grid.iter().enumerate() {
            let rh = row_hs[r];
            for (c, cell) in row.iter().enumerate() {
                let origin = origin_at(r, c);
                let hov_part =
                    hovered_part.and_then(|(hr, hc, pt)| (hr == r && hc == c).then_some(pt));
                match cell {
                    IfaceCell::Empty => {}
                    IfaceCell::Check { label, checked } => {
                        push_gen_check(
                            shapes_buf,
                            if hov_part == Some(0) {
                                w_hovered
                            } else {
                                w_inactive
                            },
                            origin,
                            rh,
                            icon_w,
                            icon_gap,
                            **checked,
                            Some(*label),
                        );
                    }
                    IfaceCell::DragU32 {
                        label, num_galley, ..
                    } => {
                        let bw = (num_galley.size().x + pad.x * 2.0).max(interact_sz.x);
                        let bh = (num_galley.size().y + pad.y * 2.0).max(interact_sz.y);
                        let hov = hov_part == Some(0);
                        push_gen_drag(
                            shapes_buf,
                            if hov { w_hovered } else { w_inactive },
                            text_enabled,
                            hov,
                            true,
                            palette,
                            ppp,
                            origin,
                            rh,
                            interact_sz.y,
                            gap_x,
                            Vec2::new(bw, bh),
                            Some(*label),
                            num_galley,
                        );
                    }
                    IfaceCell::Combo {
                        label,
                        sel_galley,
                        max_box_w,
                        ..
                    } => {
                        let bw = (sel_galley.size().x + pad.x * 2.0 + arrow_w)
                            .max(76.0)
                            .min(*max_box_w);
                        let bh = (sel_galley.size().y + pad.y * 2.0).max(interact_sz.y);
                        let hov = hov_part == Some(0);
                        let clipped = push_iface_combo_clipped(
                            shapes_buf,
                            text_enabled,
                            if hov { w_hovered } else { w_inactive },
                            hov,
                            palette,
                            ppp,
                            origin,
                            rh,
                            gap_x,
                            pad.x,
                            Vec2::new(bw, bh),
                            label,
                            sel_galley,
                        );
                        push_clipped_slot(clipped_slots, clipped_n, clipped);
                    }
                    IfaceCell::ComboDragU32 {
                        c_label,
                        c_sel_galley,
                        c_max_box_w,
                        d_label,
                        d_num_galley,
                        ..
                    } => {
                        let cw = (c_sel_galley.size().x + pad.x * 2.0 + arrow_w)
                            .max(76.0)
                            .min(*c_max_box_w);
                        let ch = (c_sel_galley.size().y + pad.y * 2.0).max(interact_sz.y);
                        let hov_c = hov_part == Some(0);
                        let clipped = push_iface_combo_clipped(
                            shapes_buf,
                            text_enabled,
                            if hov_c { w_hovered } else { w_inactive },
                            hov_c,
                            palette,
                            ppp,
                            origin,
                            rh,
                            gap_x,
                            pad.x,
                            Vec2::new(cw, ch),
                            c_label,
                            c_sel_galley,
                        );
                        push_clipped_slot(clipped_slots, clipped_n, clipped);
                        let dw = (d_num_galley.size().x + pad.x * 2.0).max(interact_sz.x);
                        let dh = (d_num_galley.size().y + pad.y * 2.0).max(interact_sz.y);
                        let dx = origin.x + c_label.size().x + gap_x + cw + gap_x;
                        let hov_d = hov_part == Some(1);
                        push_gen_drag(
                            shapes_buf,
                            if hov_d { w_hovered } else { w_inactive },
                            text_enabled,
                            hov_d,
                            true,
                            palette,
                            ppp,
                            egui::pos2(dx, origin.y),
                            rh,
                            interact_sz.y,
                            gap_x,
                            Vec2::new(dw, dh),
                            Some(*d_label),
                            d_num_galley,
                        );
                    }
                    IfaceCell::CpsPair {
                        label,
                        slash,
                        g_warn,
                        g_err,
                        ..
                    } => {
                        let w1 = (g_warn.size().x + pad.x * 2.0).max(interact_sz.x);
                        let w2 = (g_err.size().x + pad.x * 2.0).max(interact_sz.x);
                        let bh =
                            (g_warn.size().y.max(g_err.size().y) + pad.y * 2.0).max(interact_sz.y);
                        shapes_buf.push(egui::Shape::galley(
                            egui::pos2(origin.x, origin.y + (rh - label.size().y) * 0.5),
                            Arc::clone(label),
                            text_enabled,
                        ));
                        let x1 = origin.x + label.size().x + gap_x;
                        let b1 = egui::Rect::from_min_size(
                            egui::pos2(x1, origin.y + (rh - bh) * 0.5),
                            Vec2::new(w1, bh),
                        );
                        let hov1 = hov_part == Some(0);
                        let wv1 = if hov1 { w_hovered } else { w_inactive };
                        push_cyber_well_box(shapes_buf, b1, wv1, hov1, true, palette, ppp);
                        shapes_buf.push(egui::Shape::galley(
                            egui::pos2(
                                b1.center().x - g_warn.size().x * 0.5,
                                b1.center().y - g_warn.size().y * 0.5,
                            ),
                            Arc::clone(g_warn),
                            wv1.text_color(),
                        ));
                        let sx = x1 + w1 + gap_x;
                        shapes_buf.push(egui::Shape::galley(
                            egui::pos2(sx, origin.y + (rh - slash.size().y) * 0.5),
                            Arc::clone(slash),
                            text_enabled,
                        ));
                        let x2 = sx + slash.size().x + gap_x;
                        let b2 = egui::Rect::from_min_size(
                            egui::pos2(x2, origin.y + (rh - bh) * 0.5),
                            Vec2::new(w2, bh),
                        );
                        let hov2 = hov_part == Some(1);
                        let wv2 = if hov2 { w_hovered } else { w_inactive };
                        push_cyber_well_box(shapes_buf, b2, wv2, hov2, true, palette, ppp);
                        shapes_buf.push(egui::Shape::galley(
                            egui::pos2(
                                b2.center().x - g_err.size().x * 0.5,
                                b2.center().y - g_err.size().y * 0.5,
                            ),
                            Arc::clone(g_err),
                            wv2.text_color(),
                        ));
                    }
                    IfaceCell::Tint {
                        label,
                        reset_lbl,
                        default_rgba,
                        color_opt,
                        ..
                    } => {
                        let active = color_opt.is_some();
                        push_gen_check(
                            shapes_buf,
                            if hov_part == Some(0) {
                                w_hovered
                            } else {
                                w_inactive
                            },
                            origin,
                            rh,
                            icon_w,
                            icon_gap,
                            active,
                            Some(*label),
                        );
                        let chk_w = icon_w + icon_gap + label.size().x;
                        let reset_w = reset_lbl.size().x + pad.x * 2.0;
                        let sw_rect = egui::Rect::from_min_size(
                            egui::pos2(origin.x + chk_w + gap_x, origin.y + (rh - swatch_h) * 0.5),
                            Vec2::new(swatch_w, swatch_h),
                        );
                        let eff = color_opt.unwrap_or(*default_rgba);
                        let sv = if hov_part == Some(1) {
                            w_hovered
                        } else {
                            w_inactive
                        };
                        shapes_buf.push(egui::Shape::Rect(egui::epaint::RectShape::new(
                            sw_rect,
                            sv.corner_radius,
                            Color32::from_rgba_unmultiplied(eff[0], eff[1], eff[2], eff[3]),
                            sv.bg_stroke,
                            egui::StrokeKind::Inside,
                        )));
                        let rs_rect = egui::Rect::from_min_size(
                            egui::pos2(sw_rect.max.x + gap_x, origin.y + (rh - swatch_h) * 0.5),
                            Vec2::new(reset_w, swatch_h),
                        );
                        let rv = if !active {
                            w_disabled
                        } else if hov_part == Some(2) {
                            w_hovered
                        } else {
                            w_inactive
                        };
                        shapes_buf.push(egui::Shape::Rect(egui::epaint::RectShape::new(
                            rs_rect,
                            rv.corner_radius,
                            rv.weak_bg_fill,
                            rv.bg_stroke,
                            egui::StrokeKind::Inside,
                        )));
                        shapes_buf.push(egui::Shape::galley(
                            egui::pos2(
                                rs_rect.center().x - reset_lbl.size().x * 0.5,
                                rs_rect.center().y - reset_lbl.size().y * 0.5,
                            ),
                            Arc::clone(reset_lbl),
                            if active {
                                rv.text_color()
                            } else {
                                visuals.weak_text_color()
                            },
                        ));
                    }
                }
            }
        }
    }
}

#[inline]
fn grid_font_col_split(
    inner_w: f32,
    col_gap: f32,
    spacing: &egui::style::Spacing,
    cache: &InterfaceGalleyCache,
    marker_idx: usize,
    sel_galley: &Arc<Galley>,
) -> (f32, f32, f32) {
    let half_w = ((inner_w - col_gap) * 0.5).max(120.0);
    let pad_x = spacing.button_padding.x;
    let gap_x = spacing.item_spacing.x;
    let arrow_w = 14.0_f32;
    let chk_w = spacing.icon_width + spacing.icon_spacing + cache.highlight_visible.size().x;
    let marker_combo_w =
        (cache.marker_galleys[marker_idx].size().x + pad_x * 2.0 + arrow_w).clamp(76.0, 135.0);
    let marker_row_w = cache.hidden_marker_lbl.size().x + gap_x + marker_combo_w;
    let tint_w = spacing.icon_width
        + spacing.icon_spacing
        + cache.header_tint_lbl.size().x
        + gap_x
        + 28.0
        + gap_x
        + (cache.reset_btn.size().x + pad_x * 2.0);
    let single_line_c0 = marker_row_w.max(tint_w);
    let col0_req = chk_w.max(single_line_c0);
    // W17-02: ~42/58 split shifts +28+ dp to c1 so "HLouis Sans (Tích hợp)" fits cleanly before the
    // chevron in vi_VN and en_US without overflowing the left column.
    let target_col0 = (inner_w - col_gap) * 0.42;

    let drag_w = spacing.interact_size.x.max(24.0);
    let overhead = gap_x * 3.0 + drag_w;
    let needed_combo = (sel_galley.size().x + pad_x * 2.0 + arrow_w + 6.0).max(148.0);
    let needed_col1 =
        cache.grid_font_lbl.size().x + cache.grid_size_lbl.size().x + needed_combo + overhead;
    let min_col0 = col0_req.min(target_col0.max(single_line_c0));
    let col0_w = target_col0
        .min((inner_w - col_gap - needed_col1).max(min_col0))
        .max(min_col0)
        .min(half_w);
    let col1_w = (inner_w - col_gap - col0_w).max(half_w);
    let gr_max_w =
        (col1_w - cache.grid_font_lbl.size().x - cache.grid_size_lbl.size().x - overhead).max(85.0);
    (col0_w, col1_w, gr_max_w)
}

#[derive(Clone, Copy)]
pub(crate) struct InterfacePopupIds {
    edit_box_font: egui::Id,
    hidden_tag_marker: egui::Id,
    grid_font: egui::Id,
    grid_hdr_tint: egui::Id,
    grid_linenum_tint: egui::Id,
}

impl InterfacePopupIds {
    fn from_page_ui(ui: &Ui) -> Self {
        Self {
            edit_box_font: ui.make_persistent_id(("pref_cached_combo_popup", "edit_box_font_face")),
            hidden_tag_marker: ui
                .make_persistent_id(("pref_cached_combo_popup", "hidden_tag_marker")),
            grid_font: ui.make_persistent_id(("pref_cached_combo_popup", "grid_font_face")),
            grid_hdr_tint: ui.make_persistent_id(("prefs_tint_popup", "grid_hdr")),
            grid_linenum_tint: ui.make_persistent_id(("prefs_tint_popup", "grid_linenum")),
        }
    }

    fn any_open(&self, ctx: &egui::Context) -> bool {
        Popup::is_id_open(ctx, self.edit_box_font)
            || Popup::is_id_open(ctx, self.hidden_tag_marker)
            || Popup::is_id_open(ctx, self.grid_font)
            || Popup::is_id_open(ctx, self.grid_hdr_tint)
            || Popup::is_id_open(ctx, self.grid_linenum_tint)
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn show_interface_page_fast(
    ui: &mut Ui,
    num_galleys: &mut [Option<(u64, Arc<Galley>)>; 15],
    active_drag_slot: &mut Option<usize>,
    pending_drag_focus_slot: &mut Option<usize>,
    system_is_dark: Option<bool>,
    now_minutes: Option<u16>,
    settings: &mut AppSettings,
    theme_ctl: &mut ui_theme::ThemeController,
    ppp: f32,
    cache: &mut InterfaceGalleyCache,
    shapes_buf: &mut Vec<egui::Shape>,
    popup_ids: &InterfacePopupIds,
) {
    ui.spacing_mut().item_spacing.y = 3.0;
    shapes_buf.clear();
    let mut clipped_slots: [Option<ClippedGalley>; 8] = Default::default();
    let mut clipped_n = 0usize;
    if show_fast_eye_group(
        ui,
        num_galleys,
        active_drag_slot,
        pending_drag_focus_slot,
        settings,
        theme_ctl.palette(),
        ppp,
        cache,
        shapes_buf,
        &mut clipped_slots,
        &mut clipped_n,
    ) {
        let sys_dark = system_is_dark.unwrap_or_else(|| ui.visuals().dark_mode);
        let now_min = now_minutes.unwrap_or_else(crate::fallback_now_minutes);
        let spec = ui_theme::resolve_theme_spec(&settings.appearance, sys_dark, now_min);
        let _ = theme_ctl.set_spec(spec);
        ui_theme::register_custom_font_families(
            ui.ctx(),
            &settings.appearance.grid_font_face,
            &settings.appearance.edit_box_font_face,
            ui_theme::is_dark_spec(spec),
        );
    }
    let active_pal = theme_ctl.palette();
    ui.add_space(3.0);
    let (fallback_click_pos, fallback_interact_pos) = ui.input(|i| {
        let ip = i.pointer.interact_pos();
        (i.pointer.primary_clicked().then_some(ip).flatten(), ip)
    });

    let g_edit_pt = crate::ChromeGalleyCache::numeric_galley_in_slots(
        num_galleys,
        ui,
        11,
        u64::from(settings.appearance.edit_box_font_size),
        false,
    );
    let g_max_chars = crate::ChromeGalleyCache::numeric_galley_in_slots(
        num_galleys,
        ui,
        12,
        u64::from(settings.interface.max_chars_per_line),
        false,
    );
    let g_cps_warn = crate::ChromeGalleyCache::numeric_galley_in_slots(
        num_galleys,
        ui,
        13,
        u64::from(settings.interface.cps_warn_threshold),
        false,
    );
    if settings.interface.cps_error_threshold < settings.interface.cps_warn_threshold {
        settings.interface.cps_error_threshold = settings.interface.cps_warn_threshold;
    }
    let g_cps_err = crate::ChromeGalleyCache::numeric_galley_in_slots(
        num_galleys,
        ui,
        14,
        u64::from(settings.interface.cps_error_threshold),
        false,
    );
    let g_grid_pt = crate::ChromeGalleyCache::numeric_galley_in_slots(
        num_galleys,
        ui,
        10,
        u64::from(settings.appearance.grid_font_size),
        false,
    );

    let eb_face_galley = cache.face_galley(ui, &settings.appearance.edit_box_font_face, false);
    let grid_face_galley = cache.face_galley(ui, &settings.appearance.grid_font_face, true);
    let marker_idx = match settings.interface.hidden_tag_marker {
        HiddenTagMarker::AegisubCircle => 0,
        HiddenTagMarker::SmallDot => 1,
        HiddenTagMarker::AegisubSun => 2,
        HiddenTagMarker::None => 3,
    };
    let eb_popup_id = popup_ids.edit_box_font;
    let mk_popup_id = popup_ids.hidden_tag_marker;
    let gr_popup_id = popup_ids.grid_font;
    let hdr_popup_id = popup_ids.grid_hdr_tint;
    let ln_popup_id = popup_ids.grid_linenum_tint;

    let avail_w = ui.available_width().max(280.0);
    let inner_w = (avail_w - 16.0).max(264.0);
    let approx_col_w = ((inner_w - 12.0) * 0.5).max(120.0);
    let eb_max_w = (approx_col_w - cache.editbox_font_lbl.size().x - 8.0).max(90.0);
    let (_, _, gr_max_w) = grid_font_col_split(
        inner_w,
        12.0,
        ui.spacing(),
        cache,
        marker_idx,
        &grid_face_galley,
    );

    let g2 = [
        [
            IfaceCell::Check {
                label: &cache.call_tips,
                checked: &mut settings.interface.enable_call_tips,
            },
            IfaceCell::Check {
                label: &cache.overwrite_time,
                checked: &mut settings.interface.overwrite_time_boxes,
            },
        ],
        [
            IfaceCell::Check {
                label: &cache.shift_enter_soft,
                checked: &mut settings.interface.shift_enter_adds_soft_break,
            },
            IfaceCell::Check {
                label: &cache.syntax_hl,
                checked: &mut settings.interface.enable_syntax_highlighting,
            },
        ],
        [
            IfaceCell::Combo {
                popup_id: eb_popup_id,
                label: &cache.editbox_font_lbl,
                sel_galley: &eb_face_galley,
                max_box_w: eb_max_w,
            },
            IfaceCell::DragU32 {
                slot: 11,
                label: &cache.editbox_font_size_lbl,
                num_galley: g_edit_pt,
                value: &mut settings.appearance.edit_box_font_size,
                min: 6.0,
                max: 72.0,
            },
        ],
        [
            IfaceCell::Check {
                label: &cache.skip_ws_trans,
                checked: &mut settings.interface.skip_whitespace_translation,
            },
            IfaceCell::Empty,
        ],
    ];
    show_fast_iface_two_col(
        ui,
        active_pal,
        ppp,
        fallback_click_pos,
        fallback_interact_pos,
        &cache.editbox_group,
        active_drag_slot,
        pending_drag_focus_slot,
        shapes_buf,
        &mut clipped_slots,
        &mut clipped_n,
        g2,
    );
    ui.add_space(3.0);

    let g3 = [
        [
            IfaceCell::DragU32 {
                slot: 12,
                label: &cache.max_chars_lbl,
                num_galley: g_max_chars,
                value: &mut settings.interface.max_chars_per_line,
                min: 1.0,
                max: 500.0,
            },
            IfaceCell::CpsPair {
                label: &cache.cps_pair_lbl,
                slash: &cache.cps_slash,
                g_warn: g_cps_warn,
                g_err: g_cps_err,
                warn: &mut settings.interface.cps_warn_threshold,
                err: &mut settings.interface.cps_error_threshold,
            },
        ],
        [
            IfaceCell::Check {
                label: &cache.ignore_ws,
                checked: &mut settings.interface.ignore_whitespace,
            },
            IfaceCell::Check {
                label: &cache.ignore_punct,
                checked: &mut settings.interface.ignore_punctuation,
            },
        ],
    ];
    show_fast_iface_two_col(
        ui,
        active_pal,
        ppp,
        fallback_click_pos,
        fallback_interact_pos,
        &cache.cps_group,
        active_drag_slot,
        pending_drag_focus_slot,
        shapes_buf,
        &mut clipped_slots,
        &mut clipped_n,
        g3,
    );
    ui.add_space(3.0);

    let g4 = [
        [
            IfaceCell::Check {
                label: &cache.highlight_visible,
                checked: &mut settings.interface.highlight_visible_subtitles,
            },
            IfaceCell::Check {
                label: &cache.hide_karaoke_markers,
                checked: &mut settings.interface.hide_karaoke_only_markers,
            },
        ],
        [
            IfaceCell::Combo {
                popup_id: mk_popup_id,
                label: &cache.hidden_marker_lbl,
                sel_galley: &cache.marker_galleys[marker_idx],
                max_box_w: 135.0,
            },
            IfaceCell::ComboDragU32 {
                popup_id: gr_popup_id,
                c_label: &cache.grid_font_lbl,
                c_sel_galley: &grid_face_galley,
                c_max_box_w: gr_max_w,
                slot: 10,
                d_label: &cache.grid_size_lbl,
                d_num_galley: g_grid_pt,
                d_value: &mut settings.appearance.grid_font_size,
                d_min: 6.0,
                d_max: 72.0,
            },
        ],
        [
            IfaceCell::Tint {
                popup_id: hdr_popup_id,
                label: &cache.header_tint_lbl,
                reset_lbl: &cache.reset_btn,
                default_rgba: [165, 207, 231, 255],
                color_opt: &mut settings.interface.grid_header_color,
            },
            IfaceCell::Tint {
                popup_id: ln_popup_id,
                label: &cache.linenum_tint_lbl,
                reset_lbl: &cache.reset_btn,
                default_rgba: [196, 236, 201, 255],
                color_opt: &mut settings.interface.grid_line_num_color,
            },
        ],
    ];
    show_fast_iface_two_col(
        ui,
        active_pal,
        ppp,
        fallback_click_pos,
        fallback_interact_pos,
        &cache.grid_group,
        active_drag_slot,
        pending_drag_focus_slot,
        shapes_buf,
        &mut clipped_slots,
        &mut clipped_n,
        g4,
    );
    if !shapes_buf.is_empty() {
        ui.painter().extend(shapes_buf.drain(..));
    }
    if clipped_n > 0 {
        let p = ui.painter();
        let base_clip = p.clip_rect();
        for (clip, pos, g, col) in clipped_slots[..clipped_n].iter().flatten() {
            p.with_clip_rect(base_clip.intersect(*clip))
                .galley(*pos, Arc::clone(g), *col);
        }
    }
}

/// Give both columns the entire row on narrow pages. Keep the same widget order
/// for keyboard navigation and allocate the taller column only once.
struct FormColumns {
    left: Ui,
    right: Option<Ui>,
}

impl FormColumns {
    fn new(ui: &mut Ui, split: Option<f32>) -> Self {
        let area = ui.available_rect_before_wrap();
        let child = |ui: &mut Ui, rect| {
            ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(rect)
                    .layout(egui::Layout::top_down(egui::Align::Min)),
            )
        };
        let mut first = area;
        if let Some(width) = split {
            first.set_width(width);
        }
        let left = child(ui, first);
        let right = split.map(|_| {
            let mut second = area;
            second.min.x = first.right() + 12.0;
            child(ui, second)
        });
        Self { left, right }
    }

    fn right(&mut self) -> &mut Ui {
        self.right.as_mut().unwrap_or(&mut self.left)
    }

    fn finish(self, ui: &mut Ui) {
        let h = self
            .left
            .min_rect()
            .height()
            .max(self.right.map_or(0.0, |ui| ui.min_rect().height()));
        ui.allocate_space(Vec2::new(ui.available_width(), h));
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub(crate) fn show_interface_page(
    ui: &mut Ui,
    state: &mut PreferencesDialogState,
    settings: &mut AppSettings,
    theme_ctl: &mut ui_theme::ThemeController,
    catalog: &Catalog,
    ppp: f32,
    has_accesskit: bool,
    any_popup_open_global: bool,
) {
    if state.chrome_cache.interface.is_none() {
        state.chrome_cache.interface = Some(InterfaceGalleyCache::build(ui, catalog));
    }
    let popup_ids = if let Some(ref mut iface) = state.chrome_cache.interface {
        iface.popup_ids(ui)
    } else {
        InterfacePopupIds::from_page_ui(ui)
    };
    let any_popup_open = any_popup_open_global && popup_ids.any_open(ui.ctx());

    // The zero-alloc fast path stacks its two columns itself on narrow pages.
    if !has_accesskit && state.active_drag_slot.is_none() && !any_popup_open {
        let crate::ChromeGalleyCache {
            ref mut num_galleys,
            ref mut shapes_buf,
            interface: Some(ref mut iface_cache),
            ..
        } = state.chrome_cache
        else {
            return;
        };
        show_interface_page_fast(
            ui,
            num_galleys,
            &mut state.active_drag_slot,
            &mut state.pending_drag_focus_slot,
            state.system_is_dark,
            state.now_minutes,
            settings,
            theme_ctl,
            ppp,
            iface_cache,
            shapes_buf,
            &popup_ids,
        );
        return;
    }

    let Some(mut cache) = state.chrome_cache.interface.take() else {
        return;
    };

    let focused_id = ui.memory(egui::Memory::focused);

    ui.spacing_mut().item_spacing.y = 3.0;
    let mut theme_changed = false;
    let mut active_pal = theme_ctl.palette().clone();

    // Group 1 — Eye Comfort Schedule (From/To ALWAYS inline on the SAME row, dimmed when OFF!)
    let theme_title = Arc::clone(&cache.theme_group);
    cyber_card_group_box_galley(ui, &active_pal, Some(&theme_title), has_accesskit, |ui| {
        ui.horizontal_wrapped(|ui| {
            let prev_sched = settings.appearance.eye_comfort_schedule_enabled;
            fast_checkbox(
                ui,
                &mut settings.appearance.eye_comfort_schedule_enabled,
                &cache.eye_schedule,
            );
            if settings.appearance.eye_comfort_schedule_enabled != prev_sched {
                theme_changed = true;
            }
            ui.add_space(10.0);
            let sched_on = settings.appearance.eye_comfort_schedule_enabled;
            ui.add_enabled_ui(sched_on, |ui| {
                if show_cached_hh_mm_row(
                    ui,
                    &mut state.chrome_cache,
                    &mut state.active_drag_slot,
                    &mut state.pending_drag_focus_slot,
                    has_accesskit,
                    focused_id,
                    6,
                    7,
                    &cache.eye_from,
                    &cache.colon,
                    &mut settings.appearance.eye_comfort_from_min,
                ) {
                    theme_changed = true;
                }
                ui.add_space(6.0);
                if show_cached_hh_mm_row(
                    ui,
                    &mut state.chrome_cache,
                    &mut state.active_drag_slot,
                    &mut state.pending_drag_focus_slot,
                    has_accesskit,
                    focused_id,
                    8,
                    9,
                    &cache.eye_to,
                    &cache.colon,
                    &mut settings.appearance.eye_comfort_to_min,
                ) {
                    theme_changed = true;
                }
            });
        });
    });

    if theme_changed {
        apply_live_theme(state, ui, settings, theme_ctl);
        active_pal = theme_ctl.palette().clone();
    }

    ui.add_space(3.0);

    // Group 2 — Edit Box (4 rows x 2 cols)
    let eb_title = Arc::clone(&cache.editbox_group);
    let eb_face_galley = cache.face_galley(ui, &settings.appearance.edit_box_font_face, false);
    let col_gap = 12.0_f32;
    cyber_card_group_box_galley(ui, &active_pal, Some(&eb_title), has_accesskit, |ui| {
        let inner_w = ui.available_width().max(280.0);
        let spacing = ui.spacing();
        let chk_extra = spacing.icon_width + spacing.icon_spacing;
        let gap_x = spacing.item_spacing.x;
        let pad_x = spacing.button_padding.x;
        let eb_combo_req = (eb_face_galley.size().x + pad_x * 2.0 + 18.0).max(90.0);
        let left_req = (chk_extra + cache.call_tips.size().x)
            .max(chk_extra + cache.shift_enter_soft.size().x)
            .max(chk_extra + cache.skip_ws_trans.size().x)
            .max(cache.editbox_font_lbl.size().x + gap_x + eb_combo_req);
        let right_req = (chk_extra + cache.overwrite_time.size().x)
            .max(chk_extra + cache.syntax_hl.size().x)
            .max(cache.editbox_font_size_lbl.size().x + gap_x + 48.0);
        let split =
            (!ui.is_sizing_pass() && left_req + col_gap + right_req <= inner_w).then(|| {
                ((inner_w - col_gap) * 0.5)
                    .max(left_req)
                    .min(inner_w - col_gap - right_req)
            });
        let mut cols = FormColumns::new(ui, split);
        let col_w = split.unwrap_or(inner_w);
        fast_checkbox(
            &mut cols.left,
            &mut settings.interface.enable_call_tips,
            &cache.call_tips,
        );
        fast_checkbox(
            cols.right(),
            &mut settings.interface.overwrite_time_boxes,
            &cache.overwrite_time,
        );
        // Row 2
        fast_checkbox(
            &mut cols.left,
            &mut settings.interface.shift_enter_adds_soft_break,
            &cache.shift_enter_soft,
        );
        fast_checkbox(
            cols.right(),
            &mut settings.interface.enable_syntax_highlighting,
            &cache.syntax_hl,
        );
        // Row 3: Edit Box font dropdown | Font size (pt)
        let bundled_lbl = catalog
            .get("prefs-iface-font-bundled-default")
            .unwrap_or("HLouis Sans (Bundled)");
        show_cached_closed_combo(
            &mut cols.left,
            ("edit_box_font_face", popup_ids.edit_box_font),
            &cache.editbox_font_lbl,
            &eb_face_galley,
            (col_w - cache.editbox_font_lbl.size().x - 8.0).max(90.0),
            has_accesskit,
            |ui, max_h| {
                let families = installed_system_font_families();
                ScrollArea::vertical()
                    .id_salt("prefs_eb_font_scroll")
                    .max_height(max_h)
                    .show(ui, |ui| {
                        for fam in &families {
                            let shown = if fam.eq_ignore_ascii_case(DEFAULT_UI_FONT_NAME) {
                                bundled_lbl
                            } else {
                                fam.as_str()
                            };
                            let is_sel = if fam.eq_ignore_ascii_case(DEFAULT_UI_FONT_NAME) {
                                settings.appearance.edit_box_font_face.is_empty()
                                    || settings
                                        .appearance
                                        .edit_box_font_face
                                        .eq_ignore_ascii_case(DEFAULT_UI_FONT_NAME)
                            } else {
                                settings.appearance.edit_box_font_face == *fam
                            };
                            if ui.selectable_label(is_sel, shown).clicked() {
                                fam.clone_into(&mut settings.appearance.edit_box_font_face);
                                apply_live_theme(state, ui, settings, theme_ctl);
                                ui.close();
                            }
                        }
                    });
            },
        );
        let v_edit_pt = u64::from(settings.appearance.edit_box_font_size);
        show_labeled_cached_drag(
            cols.right(),
            &mut state.chrome_cache,
            &mut state.active_drag_slot,
            &mut state.pending_drag_focus_slot,
            has_accesskit,
            focused_id,
            11,
            Some(&cache.editbox_font_size_lbl),
            &mut settings.appearance.edit_box_font_size,
            v_edit_pt,
            6..=72,
        );
        // Row 4
        fast_checkbox(
            &mut cols.left,
            &mut settings.interface.skip_whitespace_translation,
            &cache.skip_ws_trans,
        );
        cols.finish(ui);
    });

    ui.add_space(3.0);

    // Group 3 — Character Counter & CPS (2x2)
    let cps_title = Arc::clone(&cache.cps_group);
    cyber_card_group_box_galley(ui, &active_pal, Some(&cps_title), has_accesskit, |ui| {
        let inner_w = ui.available_width().max(280.0);
        let spacing = ui.spacing();
        let chk_extra = spacing.icon_width + spacing.icon_spacing;
        let gap_x = spacing.item_spacing.x;
        let left_req =
            (cache.max_chars_lbl.size().x + gap_x + 48.0).max(chk_extra + cache.ignore_ws.size().x);
        let right_req =
            (cache.cps_pair_lbl.size().x + gap_x * 3.0 + cache.cps_slash.size().x + 96.0)
                .max(chk_extra + cache.ignore_punct.size().x);
        let split =
            (!ui.is_sizing_pass() && left_req + col_gap + right_req <= inner_w).then(|| {
                ((inner_w - col_gap) * 0.5)
                    .max(left_req)
                    .min(inner_w - col_gap - right_req)
            });
        let mut cols = FormColumns::new(ui, split);
        let v_chars = u64::from(settings.interface.max_chars_per_line);
        show_labeled_cached_drag(
            &mut cols.left,
            &mut state.chrome_cache,
            &mut state.active_drag_slot,
            &mut state.pending_drag_focus_slot,
            has_accesskit,
            focused_id,
            12,
            Some(&cache.max_chars_lbl),
            &mut settings.interface.max_chars_per_line,
            v_chars,
            1..=500,
        );
        cols.right().horizontal(|ui| {
            paint_galley(ui, &cache.cps_pair_lbl);
            let v_warn = u64::from(settings.interface.cps_warn_threshold);
            show_labeled_cached_drag(
                ui,
                &mut state.chrome_cache,
                &mut state.active_drag_slot,
                &mut state.pending_drag_focus_slot,
                has_accesskit,
                focused_id,
                13,
                None,
                &mut settings.interface.cps_warn_threshold,
                v_warn,
                1..=100,
            );
            paint_galley(ui, &cache.cps_slash);
            let warn_min = settings.interface.cps_warn_threshold;
            if settings.interface.cps_error_threshold < warn_min {
                settings.interface.cps_error_threshold = warn_min;
            }
            let v_err = u64::from(settings.interface.cps_error_threshold);
            show_labeled_cached_drag(
                ui,
                &mut state.chrome_cache,
                &mut state.active_drag_slot,
                &mut state.pending_drag_focus_slot,
                has_accesskit,
                focused_id,
                14,
                None,
                &mut settings.interface.cps_error_threshold,
                v_err,
                warn_min..=200,
            );
        });
        fast_checkbox(
            &mut cols.left,
            &mut settings.interface.ignore_whitespace,
            &cache.ignore_ws,
        );
        fast_checkbox(
            cols.right(),
            &mut settings.interface.ignore_punctuation,
            &cache.ignore_punct,
        );
        cols.finish(ui);
    });

    ui.add_space(3.0);

    // Group 4 — Subtitle Grid (3x2)
    let grid_title = Arc::clone(&cache.grid_group);
    let grid_face_galley = cache.face_galley(ui, &settings.appearance.grid_font_face, true);
    let bundled_lbl = catalog
        .get("prefs-iface-font-bundled-default")
        .unwrap_or("HLouis Sans (Bundled)");
    let marker_idx = match settings.interface.hidden_tag_marker {
        HiddenTagMarker::AegisubCircle => 0,
        HiddenTagMarker::SmallDot => 1,
        HiddenTagMarker::AegisubSun => 2,
        HiddenTagMarker::None => 3,
    };
    cyber_card_group_box_galley(ui, &active_pal, Some(&grid_title), has_accesskit, |ui| {
        let inner_w = ui.available_width().max(280.0);
        let spacing = ui.spacing();
        let chk_extra = spacing.icon_width + spacing.icon_spacing;
        let gap_x = spacing.item_spacing.x;
        let pad_x = spacing.button_padding.x;
        let drag_w = spacing.interact_size.x.max(24.0);
        let marker_w =
            (cache.marker_galleys[marker_idx].size().x + pad_x * 2.0 + 14.0).clamp(76.0, 135.0);
        let tint0_w = chk_extra
            + cache.header_tint_lbl.size().x
            + gap_x
            + 28.0
            + gap_x
            + (cache.reset_btn.size().x + pad_x * 2.0);
        let left_req = (chk_extra + cache.highlight_visible.size().x)
            .max(cache.hidden_marker_lbl.size().x + gap_x + marker_w)
            .max(tint0_w);
        let tint1_w = chk_extra
            + cache.linenum_tint_lbl.size().x
            + gap_x
            + 28.0
            + gap_x
            + (cache.reset_btn.size().x + pad_x * 2.0);
        let grid_font_min = cache.grid_font_lbl.size().x
            + gap_x
            + (grid_face_galley.size().x + pad_x * 2.0 + 18.0).max(90.0)
            + gap_x
            + cache.grid_size_lbl.size().x
            + gap_x
            + 48.0;
        let right_req = (chk_extra + cache.hide_karaoke_markers.size().x)
            .max(grid_font_min)
            .max(tint1_w);
        let (col0_w, _, gr_max_w) = grid_font_col_split(
            inner_w,
            col_gap,
            spacing,
            &cache,
            marker_idx,
            &grid_face_galley,
        );
        let split = (!ui.is_sizing_pass() && left_req + col_gap + right_req <= inner_w)
            .then(|| col0_w.max(left_req).min(inner_w - col_gap - right_req));
        let mut cols = FormColumns::new(ui, split);
        let gr_max_w = if let Some(c0) = split {
            let col1_w = (inner_w - col_gap - c0).max(120.0);
            let overhead = gap_x * 3.0 + drag_w;
            (col1_w - cache.grid_font_lbl.size().x - cache.grid_size_lbl.size().x - overhead)
                .max(85.0)
                .min(gr_max_w.max(85.0))
        } else {
            (inner_w - cache.grid_font_lbl.size().x - cache.grid_size_lbl.size().x - 70.0).max(85.0)
        };
        fast_checkbox(
            &mut cols.left,
            &mut settings.interface.highlight_visible_subtitles,
            &cache.highlight_visible,
        );
        fast_checkbox(
            cols.right(),
            &mut settings.interface.hide_karaoke_only_markers,
            &cache.hide_karaoke_markers,
        );

        // Row 2: Hidden tag marker | Grid font + Size
        let marker_sel = Arc::clone(&cache.marker_galleys[marker_idx]);
        show_cached_closed_combo(
            &mut cols.left,
            ("hidden_tag_marker", popup_ids.hidden_tag_marker),
            &cache.hidden_marker_lbl,
            &marker_sel,
            135.0,
            has_accesskit,
            |ui, _max_h| {
                for (i, m) in [
                    HiddenTagMarker::AegisubCircle,
                    HiddenTagMarker::SmallDot,
                    HiddenTagMarker::AegisubSun,
                    HiddenTagMarker::None,
                ]
                .into_iter()
                .enumerate()
                {
                    if ui
                        .selectable_label(
                            settings.interface.hidden_tag_marker == m,
                            cache.marker_labels[i],
                        )
                        .clicked()
                    {
                        settings.interface.hidden_tag_marker = m;
                        ui.close();
                    }
                }
            },
        );

        cols.right().horizontal(|ui| {
            show_cached_closed_combo(
                ui,
                ("grid_font_face", popup_ids.grid_font),
                &cache.grid_font_lbl,
                &grid_face_galley,
                gr_max_w,
                has_accesskit,
                |ui, max_h| {
                    let families = installed_system_font_families();
                    ScrollArea::vertical()
                        .id_salt("prefs_grid_font_scroll")
                        .max_height(max_h)
                        .show(ui, |ui| {
                            for fam in &families {
                                let shown = if fam.eq_ignore_ascii_case(DEFAULT_UI_FONT_NAME) {
                                    bundled_lbl
                                } else {
                                    fam.as_str()
                                };
                                let is_sel = if fam.eq_ignore_ascii_case(DEFAULT_UI_FONT_NAME) {
                                    settings.appearance.grid_font_face.is_empty()
                                        || settings
                                            .appearance
                                            .grid_font_face
                                            .eq_ignore_ascii_case(DEFAULT_UI_FONT_NAME)
                                } else {
                                    settings.appearance.grid_font_face == *fam
                                };
                                if ui.selectable_label(is_sel, shown).clicked() {
                                    fam.clone_into(&mut settings.appearance.grid_font_face);
                                    apply_live_theme(state, ui, settings, theme_ctl);
                                    ui.close();
                                }
                            }
                        });
                },
            );
            let v_grid_pt = u64::from(settings.appearance.grid_font_size);
            show_labeled_cached_drag(
                ui,
                &mut state.chrome_cache,
                &mut state.active_drag_slot,
                &mut state.pending_drag_focus_slot,
                has_accesskit,
                focused_id,
                10,
                Some(&cache.grid_size_lbl),
                &mut settings.appearance.grid_font_size,
                v_grid_pt,
                6..=72,
            );
        });

        // Row 3: Grid header tint | Line-number column tint
        show_cached_tint_row(
            &mut cols.left,
            ("grid_hdr", popup_ids.grid_hdr_tint),
            &cache.header_tint_lbl,
            &cache.reset_btn,
            [165, 207, 231, 255],
            &mut settings.interface.grid_header_color,
            catalog,
        );
        show_cached_tint_row(
            cols.right(),
            ("grid_linenum", popup_ids.grid_linenum_tint),
            &cache.linenum_tint_lbl,
            &cache.reset_btn,
            [196, 236, 201, 255],
            &mut settings.interface.grid_line_num_color,
            catalog,
        );

        cols.finish(ui);
    });

    if any_popup_open && !popup_ids.any_open(ui.ctx()) {
        ui.ctx().request_repaint();
    }

    state.chrome_cache.interface = Some(cache);
}

// ---------------------------------------------------------------------------
// Page 5: Spelling (Clean 2-group layout, no prose notes, quick add/filter chips)
// ---------------------------------------------------------------------------

const SPELL_LANGUAGES: [(&str, &str, &str); 3] = [
    (
        "auto",
        "prefs-spell-lang-auto",
        "Automatic (Vietnamese / English)",
    ),
    ("vi", "prefs-spell-lang-vi", "Vietnamese"),
    ("en", "prefs-spell-lang-en", "English"),
];

const TONE_STYLES: [(&str, &str, &str); 3] = [
    (
        "traditional",
        "prefs-spell-tone-trad",
        "Traditional (hòa, hóa, khỏe, thủy, tùy)",
    ),
    (
        "modern",
        "prefs-spell-tone-modern",
        "Modern (hoà, hoá, khoẻ, thuỷ, tuỳ)",
    ),
    ("both", "prefs-spell-tone-both", "Accept both"),
];

fn code_combo(
    ui: &mut Ui,
    id: &str,
    label_id: egui::Id,
    value: &mut String,
    choices: &[(&str, &str, &str)],
    width: f32,
    catalog: &Catalog,
) {
    let selected = choices
        .iter()
        .find(|(code, _, _)| code.eq_ignore_ascii_case(value))
        .map_or(value.as_str(), |&(_, key, fallback)| {
            catalog.get(key).unwrap_or(fallback)
        });
    egui::ComboBox::from_id_salt(id)
        .selected_text(selected)
        .width(width)
        .show_ui(ui, |ui| {
            for &(code, key, fallback) in choices {
                let label = catalog.get(key).unwrap_or(fallback);
                if ui
                    .selectable_label(code.eq_ignore_ascii_case(value), label)
                    .clicked()
                {
                    code.clone_into(value);
                }
            }
        })
        .response
        .labelled_by(label_id);
}

#[allow(clippy::too_many_lines)]
pub(crate) fn show_spelling_page(
    ui: &mut Ui,
    state: &mut PreferencesDialogState,
    settings: &mut AppSettings,
    palette: &theme::Palette,
    catalog: &Catalog,
) {
    ui.spacing_mut().item_spacing.y = 4.0;

    // Group 1 — Spell Check & Tone Normalization
    let sec_spell = catalog
        .get("prefs-spell-section-general")
        .unwrap_or("Spell Checker");
    cyber_card_group_box(ui, palette, sec_spell, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.checkbox(
                &mut settings.spellcheck.enabled,
                catalog
                    .get("prefs-spell-enabled")
                    .unwrap_or("Check spelling while typing"),
            );
            ui.add_space(16.0);
            let lbl = ui.label(catalog.get("prefs-spell-language").unwrap_or("Language:"));
            code_combo(
                ui,
                "prefs_spell_language",
                lbl.id,
                &mut settings.spellcheck.language,
                &SPELL_LANGUAGES,
                210.0,
                catalog,
            );
        });

        ui.horizontal_wrapped(|ui| {
            let lbl = ui.label(
                catalog
                    .get("prefs-spell-tone-style")
                    .unwrap_or("Vietnamese tone mark style:"),
            );
            code_combo(
                ui,
                "prefs_spell_tone_style",
                lbl.id,
                &mut settings.spellcheck.tone_style,
                &TONE_STYLES,
                275.0,
                catalog,
            );
        });

        ui.horizontal_wrapped(|ui| {
            let lbl = ui.label(
                catalog
                    .get("prefs-spell-dict-dir")
                    .unwrap_or("Custom Hunspell dictionary folder (.aff/.dic):"),
            );
            ui.end_row();
            // A space at the end of this frame can be in the middle of the final path.
            let draft = state
                .dict_dir_draft
                .get_or_insert_with(|| settings.spellcheck.dict_dir.clone().unwrap_or_default());
            ui.add(egui::TextEdit::singleline(draft).desired_width(195.0))
                .labelled_by(lbl.id);
            let can_clear = !draft.is_empty();
            let browse_lbl = catalog.get("btn-browse").unwrap_or("Browse...");
            let picker_title = localized_fallback(
                catalog,
                "prefs-spell-dict-dir-title",
                "Select Custom Hunspell Dictionary Folder",
                "Chọn thư mục từ điển Hunspell tùy chỉnh",
            );
            if ui.button(browse_lbl).clicked()
                && let Some(folder) = pick_folder(state, picker_title)
            {
                settings.spellcheck.dict_dir = Some(folder.display().to_string());
                state.dict_dir_draft = None;
            }
            let clear_lbl = catalog.get("btn-clear").unwrap_or("Clear");
            if ui
                .add_enabled(can_clear, egui::Button::new(clear_lbl))
                .clicked()
            {
                settings.spellcheck.dict_dir = None;
                state.dict_dir_draft = None;
            }
        });
    });

    ui.add_space(6.0);

    // Group 2 — Personal Dictionary (N words)
    let count_str = settings.spellcheck.user_dictionary.len().to_string();
    let mut dict_hdr = String::new();
    if !catalog.format_into(
        "prefs-spell-user-dict-count",
        &[("count", &count_str)],
        &mut dict_hdr,
    ) {
        dict_hdr = format!(
            "Personal dictionary ({} words)",
            settings.spellcheck.user_dictionary.len()
        );
    }

    cyber_card_group_box(ui, palette, &dict_hdr, |ui| {
        let mut commit_word = false;
        ui.horizontal(|ui| {
            let hint = localized_fallback(
                catalog,
                "prefs-spell-dict-filter-hint",
                "Quick add or filter word...",
                "Thêm nhanh hoặc lọc từ...",
            );
            let te_resp = ui.add(
                egui::TextEdit::singleline(&mut state.dict_word_input)
                    .id_salt("prefs_spell_quick_add")
                    .hint_text(hint)
                    .desired_width(240.0),
            );
            if te_resp.lost_focus()
                && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Enter))
            {
                commit_word = true;
            }
            let trimmed = state.dict_word_input.trim();
            let add_lbl = catalog.get("btn-add").unwrap_or("Add");
            if ui
                .add_enabled(!trimmed.is_empty(), egui::Button::new(add_lbl))
                .clicked()
            {
                commit_word = true;
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let clear_lbl = catalog
                    .get("prefs-spell-user-dict-clear")
                    .unwrap_or("Clear All");
                if ui
                    .add_enabled(
                        !settings.spellcheck.user_dictionary.is_empty(),
                        egui::Button::new(clear_lbl),
                    )
                    .clicked()
                {
                    settings.spellcheck.user_dictionary.clear();
                }
            });
        });

        if commit_word {
            let trimmed = state.dict_word_input.trim();
            if !trimmed.is_empty() {
                let nfc_owned = spellcheck::to_nfc(trimmed);
                let nfc = nfc_owned.trim();
                if !nfc.is_empty() {
                    let nfc_lower = nfc.to_lowercase();
                    if !settings
                        .spellcheck
                        .user_dictionary
                        .iter()
                        .any(|w| spellcheck::to_nfc(w.trim()).to_lowercase() == nfc_lower)
                    {
                        settings.spellcheck.user_dictionary.push(nfc.to_owned());
                    }
                }
            }
            state.dict_word_input.clear();
        }

        ui.add_space(4.0);
        let filter_q = spellcheck::to_nfc(state.dict_word_input.trim()).to_lowercase();
        let mut remove_idx: Option<usize> = None;

        let well_resp = ui_theme::cyber_well_frame(palette).show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            if settings.spellcheck.user_dictionary.is_empty() {
                ui.set_min_height(110.0);
                ui.label(
                    RichText::new(
                        catalog.get("prefs-spell-user-dict-empty").unwrap_or(
                            "No custom words saved yet. Right-click a highlighted word in the Edit Box to add it.",
                        ),
                    )
                    .small()
                    .weak(),
                );
            } else {
                let paint_chips = |ui: &mut Ui, remove_idx: &mut Option<usize>| {
                    let chip_fill = ui.visuals().widgets.inactive.weak_bg_fill;
                    let chip_stroke = ui.visuals().widgets.noninteractive.bg_stroke;
                    ui.horizontal_wrapped(|ui| {
                        for (idx, word) in settings.spellcheck.user_dictionary.iter().enumerate() {
                            if !filter_q.is_empty()
                                && !spellcheck::to_nfc(word.trim())
                                    .to_lowercase()
                                    .contains(&filter_q)
                            {
                                continue;
                            }
                            egui::Frame::NONE
                                .fill(chip_fill)
                                .stroke(chip_stroke)
                                .corner_radius(egui::CornerRadius::same(3))
                                .inner_margin(egui::Margin::symmetric(6, 2))
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 4.0;
                                        ui.label(word);
                                        let rm = ui.small_button("×");
                                        let mut rm_lbl = String::new();
                                        if !catalog.format_into(
                                            "prefs-spell-remove-word",
                                            &[("word", word)],
                                            &mut rm_lbl,
                                        ) {
                                            rm_lbl = if catalog.locale() == Locale::Vi {
                                                format!("Xóa {word}")
                                            } else {
                                                format!("Remove {word}")
                                            };
                                        }
                                        rm.widget_info(|| {
                                            egui::WidgetInfo::labeled(
                                                egui::Role::Button,
                                                true,
                                                rm_lbl.clone(),
                                            )
                                        });
                                        if rm.clicked() {
                                            *remove_idx = Some(idx);
                                        }
                                    });
                                });
                        }
                    });
                };

                if settings.spellcheck.user_dictionary.len() > 20 {
                    ScrollArea::vertical()
                        .id_salt("prefs_spell_user_dict_chips_scroll")
                        .min_scrolled_height(135.0)
                        .max_height(150.0)
                        .show(ui, |ui| {
                            paint_chips(ui, &mut remove_idx);
                        });
                } else {
                    ui.set_min_height(135.0);
                    paint_chips(ui, &mut remove_idx);
                }
            }
        });
        ui_theme::paint_cyber_elevation_edges(
            ui.painter(),
            ui_theme::snap_rect_px(well_resp.response.rect, ui.ctx().pixels_per_point()),
            palette,
            0,
            3.0,
        );

        if let Some(idx) = remove_idx {
            settings.spellcheck.user_dictionary.remove(idx);
        }
    });
}

// ---------------------------------------------------------------------------
// Page 6: Advanced (3 compact groups, native folder Browse...)
// ---------------------------------------------------------------------------

/// Compact labeled numeric row for narrow 2-column Preferences cards: wraps the label cleanly
/// beside the `DragValue` instead of pushing the `DragValue` onto an orphan line below.
fn adv_labeled_drag<T: egui::emath::Numeric>(
    ui: &mut Ui,
    label_text: &str,
    value: &mut T,
    range: std::ops::RangeInclusive<T>,
) {
    let drag_w = 50.0_f32;
    let gap = ui.spacing().item_spacing.x;
    let lbl_w = (ui.available_width() - drag_w - gap).max(60.0);
    ui.horizontal_top(|ui| {
        let lbl = ui
            .allocate_ui_with_layout(
                Vec2::new(lbl_w, 0.0),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.set_max_width(lbl_w);
                    ui.add(egui::Label::new(label_text).wrap())
                },
            )
            .inner;
        ui.add_sized(
            Vec2::new(drag_w, ui.spacing().interact_size.y),
            DragValue::new(value).range(range),
        )
        .labelled_by(lbl.id);
    });
}

#[allow(clippy::too_many_lines)]
pub(crate) fn show_advanced_page(
    ui: &mut Ui,
    state: &mut PreferencesDialogState,
    settings: &mut AppSettings,
    palette: &theme::Palette,
    catalog: &Catalog,
) {
    ui.spacing_mut().item_spacing.y = 3.0;

    // Group 1 — Cache, Indexing & Engine
    let sec_engine = catalog
        .get("prefs-adv-engine-heading")
        .unwrap_or("Engine, Memory & Diagnostics");
    two_col_group(ui, palette, sec_engine, |left, right| {
        adv_labeled_drag(
            left,
            catalog
                .get("prefs-video-frame-cache")
                .unwrap_or("Video frame cache (MiB):"),
            &mut settings.video.frame_cache_max_mb,
            32..=4096,
        );
        adv_labeled_drag(
            right,
            catalog
                .get("prefs-adv-audio-ram")
                .unwrap_or("Audio cache RAM (MiB):"),
            &mut settings.audio.cache_ram_mb,
            32..=4096,
        );

        adv_labeled_drag(
            left,
            catalog
                .get("prefs-video-index-cache")
                .unwrap_or("Persistent video index cache cap (MiB):"),
            &mut settings.video.index_cache_max_mb,
            128..=65_536,
        );
        adv_labeled_drag(
            right,
            catalog
                .get("prefs-adv-worker-threads")
                .unwrap_or("Worker threads (0 = Auto):"),
            &mut settings.advanced.worker_threads,
            0..=64,
        );

        left.checkbox(
            &mut settings.advanced.hardware_decode,
            catalog
                .get("prefs-adv-hw-decode")
                .unwrap_or("Enable hardware video decoding (D3D11VA / DXVA2)"),
        );
        right.checkbox(
            &mut settings.video.idle_preindex_siblings,
            catalog
                .get("prefs-video-preindex-siblings")
                .unwrap_or("Pre-index sibling videos in folder while idle"),
        );

        left.checkbox(
            &mut settings.appearance.show_performance_overlay,
            catalog
                .get("prefs-iface-perf-overlay")
                .unwrap_or("Show performance overlay in status bar"),
        );
        adv_labeled_drag(
            right,
            catalog
                .get("prefs-adv-log-max-entries")
                .unwrap_or("Max log entries:"),
            &mut settings.advanced.log_max_entries,
            crate::LOG_MAX_ENTRIES_RANGE,
        );
    });

    ui.add_space(4.0);

    // Group 2 — Automation 4 (.lua)
    let sec_auto = catalog
        .get("prefs-adv-auto-heading")
        .unwrap_or("Automation 4 (.lua)");
    cyber_card_group_box(ui, palette, sec_auto, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.checkbox(
                &mut settings.automation.safe_sandbox,
                catalog
                    .get("prefs-adv-safe-sandbox")
                    .unwrap_or("Safe Lua sandbox"),
            );
            ui.add_space(8.0);
            // Keep the label on one line and next to its combo box: when the pair does not fit
            // the rest of the row, start a new row instead of letting the label break in two.
            let trace_galley = ui.painter().layout_no_wrap(
                catalog
                    .get("prefs-adv-trace-level")
                    .unwrap_or("Automation log trace level:")
                    .to_owned(),
                egui::TextStyle::Body.resolve(ui.style()),
                ui.visuals().text_color(),
            );
            let spacing = ui.spacing();
            let combo_w = 108.0 + spacing.button_padding.x * 2.0 + spacing.icon_width;
            if trace_galley.size().x + spacing.item_spacing.x + combo_w
                > ui.available_size_before_wrap().x
            {
                ui.end_row();
            }
            let lbl = ui.label(trace_galley);
            let trace_levels = [
                (0u8, catalog.get("prefs-adv-trace-0").unwrap_or("0 - Fatal")),
                (1u8, catalog.get("prefs-adv-trace-1").unwrap_or("1 - Error")),
                (
                    2u8,
                    catalog.get("prefs-adv-trace-2").unwrap_or("2 - Warning"),
                ),
                (3u8, catalog.get("prefs-adv-trace-3").unwrap_or("3 - Info")),
                (4u8, catalog.get("prefs-adv-trace-4").unwrap_or("4 - Debug")),
                (5u8, catalog.get("prefs-adv-trace-5").unwrap_or("5 - Trace")),
            ];
            let sel_lbl = trace_levels
                .iter()
                .find(|(v, _)| *v == settings.automation.trace_level)
                .map_or(trace_levels[3].1, |(_, l)| *l);
            egui::ComboBox::from_id_salt("prefs_adv_trace_level")
                .selected_text(sel_lbl)
                .width(108.0)
                .show_ui(ui, |ui| {
                    for (val, text) in trace_levels {
                        ui.selectable_value(&mut settings.automation.trace_level, val, text);
                    }
                })
                .response
                .labelled_by(lbl.id);
        });

        ui.horizontal_wrapped(|ui| {
            let dirs_lbl = catalog
                .get("prefs-adv-autoload-dirs")
                .unwrap_or("Extra .lua autoload folders:");
            let browse_lbl = catalog.get("btn-browse").unwrap_or("Browse...");
            let add_lbl = catalog.get("btn-add").unwrap_or("Add");
            let font = egui::TextStyle::Button.resolve(ui.style());
            let pad_x = 2.0 * ui.spacing().button_padding.x;
            let gap = ui.spacing().item_spacing.x;
            let btn_w = |ctx: &egui::Context, s: &str| {
                ctx.fonts_mut(|f| {
                    f.layout_no_wrap(s.to_owned(), font.clone(), Color32::PLACEHOLDER)
                })
                .size()
                .x + pad_x
            };
            let browse_w = btn_w(ui.ctx(), browse_lbl);
            let add_w = btn_w(ui.ctx(), add_lbl);
            let lbl_resp = ui.label(dirs_lbl);
            let field_w = (ui.available_size_before_wrap().x - browse_w - add_w - 2.0 * gap)
                .clamp(96.0, 170.0);
            ui.add(
                egui::TextEdit::singleline(&mut state.new_autoload_dir)
                    .hint_text(
                        catalog
                            .get("prefs-adv-autoload-hint")
                            .unwrap_or("Folder path..."),
                    )
                    .desired_width(field_w),
            )
            .labelled_by(lbl_resp.id);
            let adv_picker_title = localized_fallback(
                catalog,
                "prefs-adv-autoload-picker-title",
                "Select Automation 4 Autoload Folder",
                "Chọn thư mục tự động nạp Automation 4",
            );
            if ui.button(browse_lbl).clicked()
                && let Some(folder) = pick_folder(state, adv_picker_title)
            {
                let dir_str = folder.display().to_string();
                if !settings.automation.autoload_dirs.contains(&dir_str) {
                    settings.automation.autoload_dirs.push(dir_str);
                }
            }
            let trimmed = state.new_autoload_dir.trim();
            if ui
                .add_enabled(!trimmed.is_empty(), egui::Button::new(add_lbl))
                .clicked()
            {
                let dir_str = trimmed.to_owned();
                if !settings.automation.autoload_dirs.contains(&dir_str) {
                    settings.automation.autoload_dirs.push(dir_str);
                }
                state.new_autoload_dir.clear();
            }
        });

        if !settings.automation.autoload_dirs.is_empty() {
            let mut remove_dir_idx: Option<usize> = None;
            ui.horizontal_wrapped(|ui| {
                let chip_fill = ui.visuals().widgets.inactive.weak_bg_fill;
                let chip_stroke = ui.visuals().widgets.noninteractive.bg_stroke;
                for (idx, dir) in settings.automation.autoload_dirs.iter().enumerate() {
                    egui::Frame::NONE
                        .fill(chip_fill)
                        .stroke(chip_stroke)
                        .corner_radius(egui::CornerRadius::same(3))
                        .inner_margin(egui::Margin::symmetric(6, 2))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 4.0;
                                ui.small(dir);
                                if ui.small_button("×").clicked() {
                                    remove_dir_idx = Some(idx);
                                }
                            });
                        });
                }
            });
            if let Some(idx) = remove_dir_idx {
                settings.automation.autoload_dirs.remove(idx);
            }
        }
    });

    ui.add_space(4.0);

    // Group 3 — Storage Directories (3 compact rows with native Browse...)
    let sec_paths = catalog
        .get("prefs-adv-paths-heading")
        .unwrap_or("Storage Directories");
    let browse_lbl = catalog.get("btn-browse").unwrap_or("Browse...");
    cyber_card_group_box(ui, palette, sec_paths, |ui| {
        // Aegisub layout: one row per folder (label | path | Browse...), labels in one column.
        // Only when the path field would get too narrow do the labels go on their own line.
        let font = egui::TextStyle::Body.resolve(ui.style());
        let text_w = |ui: &egui::Ui, s: &str| {
            ui.ctx()
                .fonts_mut(|f| f.layout_no_wrap(s.to_owned(), font.clone(), Color32::PLACEHOLDER))
                .size()
                .x
        };
        let gap = ui.spacing().item_spacing.x;
        let label_w = [
            ("prefs-adv-autosave-dir", "Autosave folder:"),
            ("prefs-adv-autobackup-dir", "Autobackup folder:"),
            ("prefs-adv-styles-dir", "Styles catalog folder:"),
        ]
        .iter()
        .map(|&(k, fb)| text_w(ui, catalog.get(k).unwrap_or(fb)))
        .fold(0.0_f32, f32::max)
        .ceil();
        let browse_w = text_w(ui, browse_lbl) + 2.0 * ui.spacing().button_padding.x;
        let min_field_w = 160.0_f32;
        let stacked = ui.available_width() - label_w - browse_w - 2.0 * gap < min_field_w;
        for (salt, key, fb, field) in [
            (
                "autosave_dir",
                "prefs-adv-autosave-dir",
                "Autosave folder:",
                &mut settings.paths.autosave_dir,
            ),
            (
                "autobackup_dir",
                "prefs-adv-autobackup-dir",
                "Autobackup folder:",
                &mut settings.paths.autobackup_dir,
            ),
            (
                "styles_dir",
                "prefs-adv-styles-dir",
                "Styles catalog folder:",
                &mut settings.paths.styles_catalog_dir,
            ),
        ] {
            let lbl_str = catalog.get(key).unwrap_or(fb);
            let lbl_id = if stacked {
                ui.label(lbl_str).id
            } else {
                egui::Id::NULL
            };
            ui.horizontal(|ui| {
                let lbl_id = if stacked {
                    lbl_id
                } else {
                    // Left-aligned label column (`add_sized` would centre the text).
                    ui.allocate_ui_with_layout(
                        Vec2::new(label_w, ui.spacing().interact_size.y),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            ui.set_min_width(label_w);
                            ui.label(lbl_str)
                        },
                    )
                    .inner
                    .id
                };
                let field_w = (ui.available_width() - browse_w - gap).max(min_field_w.min(116.0));
                let resp = ui
                    .add(
                        egui::TextEdit::singleline(field)
                            .id_salt(salt)
                            .desired_width(field_w),
                    )
                    .labelled_by(lbl_id);
                crate::clip_offscreen_scroll_a11y(ui, &resp);
                // W22 D13: the full path as a tooltip only when the field cuts it. A tooltip
                // that repeated a fully visible path only covered the row below.
                let inner_w = resp.rect.width() - 2.0 * ui.spacing().button_padding.x;
                if !field.is_empty() && text_w(ui, field.as_str()) > inner_w {
                    resp.on_hover_text(field.as_str());
                }
                let browse_resp = ui.push_id(salt, |ui| ui.button(browse_lbl)).inner;
                crate::clip_offscreen_scroll_a11y(ui, &browse_resp);
                if browse_resp.clicked()
                    && let Some(folder) = pick_folder(state, lbl_str)
                {
                    *field = folder.display().to_string();
                }
            });
        }
    });
}
