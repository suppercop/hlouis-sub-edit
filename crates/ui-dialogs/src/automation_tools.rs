//! Built-in pure-Rust Automation tool dialogs (`FadeWorks`, `Blur & Glow`,
//! `Sign & Motion Tracker`, `Clip <-> Shape`, and `SVG -> ASS Drawing`).

use crate::hud::{
    cyber_card, cyber_card_visuals, cyber_well, hud_colors_from_visuals,
    paint_visuals_elevation_edges,
};
use crate::properties_help::HelpTopic;
use crate::{DialogAction, labeled_drag_info};
use egui::{
    ColorImage, ComboBox, CornerRadius, DragValue, Margin, ProgressBar, Rect, RichText, ScrollArea,
    Sense, Stroke, TextEdit, TextureHandle, TextureOptions, Ui, Vec2,
};
use hlouis_tools::{
    BlurGlowConfig, ClipShapeConfig, ClipShapeDirection, FadeKind, FadeUnit, FadeWorksConfig,
    SvgImportConfig,
};
use i18n_catalog::Catalog;
use theme::Palette;
use ui_theme::{
    eval_modal_open_spring, eval_tab_transition_spring, exact_color_edit_button_srgb_localized,
    rgba, snap_px,
};

/// Modal progress state for an asynchronous background Automation 4 macro (`#31-ui`).
#[derive(Debug, Clone, PartialEq)]
pub struct AutoMacroProgress {
    pub title: String,
    pub task: String,
    pub progress: Option<f32>,
    pub cancel_requested: bool,
}

/// Renders the modal progress window for a background Automation 4 macro (`W18-UI-01`, `W18-UI-02`).
///
/// Dims and shields the whole window (`full`, caption bar included) behind the progress modal.
fn paint_macro_progress_backdrop(ctx: &egui::Context, win_id: egui::Id, full: egui::Rect) {
    if !(full.is_finite() && full.width() > 0.0 && full.height() > 0.0) {
        return;
    }
    let is_light = !ctx.global_style().visuals.dark_mode;
    egui::Area::new(win_id.with("backdrop"))
        .order(egui::Order::Middle)
        .fixed_pos(full.min)
        .interactable(true)
        .show(ctx, |ui| {
            let _ = ui.allocate_exact_size(full.size(), Sense::click_and_drag());
            let dim = if is_light {
                egui::Color32::from_rgba_unmultiplied(0, 0, 0, 22)
            } else {
                egui::Color32::from_rgba_unmultiplied(0, 0, 0, 48)
            };
            ui.painter().rect_filled(full, 0.0, dim);
        });
}

/// Returns `true` if the user clicks Cancel, presses `Escape`, or closes the window via `[X]`.
pub fn show_auto_macro_progress_modal(
    ctx: &egui::Context,
    st: &mut AutoMacroProgress,
    catalog: &Catalog,
) -> bool {
    let mut open = true;
    let mut cancelled = false;
    let cancel_lbl = catalog.get("btn-cancel").unwrap_or("Cancel");
    let cancelling_lbl = catalog
        .get("dlg-auto-cancelling")
        .unwrap_or("Cancelling...");
    let win_id = egui::Id::unique("hlouis_auto_macro_progress");
    let open_t = eval_modal_open_spring(ctx, win_id, true);
    let ppp = ctx.pixels_per_point();
    // W22 K2: placed under the app caption bar; the backdrop still shields the whole window.
    let full = ctx.content_rect();
    let screen = ui_theme::modal::client_rect(ctx);
    let def_size = Vec2::new(350.0, 126.0);
    let raw_pos = if screen.is_finite() && screen.width() > 0.0 && screen.height() > 0.0 {
        screen.center() - def_size * 0.5
    } else {
        egui::pos2(120.0, 120.0)
    };
    let clamped = ui_theme::clamp_window_pos(screen, raw_pos, def_size);
    let win_pos = egui::pos2(snap_px(clamped.x, ppp), snap_px(clamped.y, ppp));
    let colors = hud_colors_from_visuals(&ctx.global_style().visuals);
    let frame = egui::Frame::window(ctx.global_style().as_ref())
        .fill(colors.dialog_bg)
        .stroke(Stroke::new(1.0, colors.border))
        .corner_radius(CornerRadius::same(6))
        .inner_margin(Margin::same(10));

    paint_macro_progress_backdrop(ctx, win_id, full);

    let resp = egui::Window::new(&st.title)
        .id(win_id)
        .order(egui::Order::Foreground)
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        .current_pos(win_pos)
        .default_size(def_size)
        .frame(frame)
        .show(ctx, |ui| {
            ui.ctx().memory_mut(|m| m.set_modal_layer(ui.layer_id()));
            if open_t < 0.999 {
                ui.multiply_opacity(0.65 + 0.35 * open_t);
            }
            ui.set_min_width(326.0);
            cyber_card_visuals(ui, "", |ui| {
                ui.label(&st.task);
                ui.add_space(6.0);
                let bar = match st.progress {
                    Some(p) => ProgressBar::new(p.clamp(0.0, 1.0)).show_percentage(),
                    None => ProgressBar::new(0.0).animate(true),
                };
                ui.add(bar);
            });
            ui.add_space(8.0);
            let label = if st.cancel_requested {
                cancelling_lbl
            } else {
                cancel_lbl
            };
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let btn = ui.add_enabled(!st.cancel_requested, egui::Button::new(label));
                    if btn.clicked() {
                        cancelled = true;
                    }
                });
            });
            if !st.cancel_requested
                && ui.is_enabled()
                && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
            {
                cancelled = true;
            }
        });
    if let Some(ref inner_r) = resp {
        paint_visuals_elevation_edges(
            &ctx.layer_painter(inner_r.response.layer_id),
            inner_r.response.rect,
            &colors,
            3,
            6.0,
        );
    }
    if !open || cancelled {
        st.cancel_requested = true;
        true
    } else {
        false
    }
}

/// Active tab inside [`crate::ActiveDialog::MotionTracker`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TrackerTab {
    #[default]
    VideoTrack,
    ImportData,
}

/// Motion model inside Tab 1 (`Video Sign Tracker`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TrackerMotionMode {
    Translation,
    #[default]
    SimilarityScaleRotate,
    PerspectiveQuad,
}

/// Dynamics preset inside Tab 1 (`Video Sign Tracker`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TrackerProfileKind {
    StaticSign,
    #[default]
    SmoothPan,
    FastMotion,
    FadeTolerant,
}

/// Per-frame ZNCC match quality tier mirrored for UI rendering.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TrackerConfidenceTier {
    Tracked(f32),
    Estimated(f32),
    Occluded,
}

/// UI pose snapshot for one tracked video frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TrackedPoseRow {
    pub frame: u32,
    pub time_ms: i64,
    pub quad: [[f64; 2]; 4],
    pub center: [f64; 2],
    pub scale_x: f64,
    pub scale_y: f64,
    pub rotation_deg: f64,
    pub confidence: TrackerConfidenceTier,
}

/// Background mask options mirroring `visual_tools::SignMaskConfig`.
#[derive(Debug, Clone, Copy, PartialEq)]
#[allow(clippy::struct_excessive_bools)]
pub struct TrackerMaskUiConfig {
    pub layer_offset: i32,
    pub padding_px: f64,
    pub auto_blur: bool,
    pub blur_sigma: f32,
    pub auto_perimeter_colors: bool,
    pub gradient: bool,
    pub fallback_rgb: [u8; 3],
}

impl Default for TrackerMaskUiConfig {
    fn default() -> Self {
        Self {
            layer_offset: -1,
            padding_px: 4.0,
            auto_blur: true,
            blur_sigma: 0.6,
            auto_perimeter_colors: true,
            gradient: true,
            fallback_rgb: [24, 24, 24],
        }
    }
}

/// Motion paste options mirroring `visual_tools::MotionApplyOptions`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct MotionApplyUiOptions {
    pub apply_position: bool,
    pub apply_scale: bool,
    pub apply_rotation: bool,
    pub apply_perspective: bool,
    pub track_clip_tags: bool,
    pub relative_to_first_keyframe: bool,
}

impl Default for MotionApplyUiOptions {
    fn default() -> Self {
        Self {
            apply_position: true,
            apply_scale: true,
            apply_rotation: true,
            apply_perspective: true,
            track_clip_tags: true,
            relative_to_first_keyframe: true,
        }
    }
}

/// UI state for `Automation -> Motion Data Tracker` ([`crate::ActiveDialog::MotionTracker`]).
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)]
pub struct MotionTrackerUiState {
    pub active_tab: TrackerTab,
    pub total_frames: u32,
    pub current_frame: u32,
    pub start_frame: u32,
    pub end_frame: u32,
    pub ref_frame: u32,
    pub motion_mode: TrackerMotionMode,
    pub profile: TrackerProfileKind,
    /// `[TL, TR, BR, BL]` region corners in video pixels.
    pub region_quad: [[f64; 2]; 4],
    pub export_text: bool,
    pub export_mask: bool,
    pub track_clip_tags: bool,
    pub include_estimated: bool,
    pub mask: TrackerMaskUiConfig,
    pub tracking_active: bool,
    pub progress_done: u32,
    pub progress_total: u32,
    pub tracked_poses: Vec<TrackedPoseRow>,
    pub inspected_idx: usize,
    pub verify_thumb_rgba: Option<(u32, u32, Vec<u8>)>,
    pub verify_thumb_rev: u64,
    pub last_copied_ae_data: Option<String>,
    pub paste_text: String,
    pub needs_host_clipboard: bool,
    pub parsed_summary: Option<String>,
    pub parsed_error: Option<String>,
    pub parsed_valid: bool,
    pub motion_opts: MotionApplyUiOptions,
    pub status_msg: Option<String>,
}

impl Default for MotionTrackerUiState {
    fn default() -> Self {
        Self {
            active_tab: TrackerTab::VideoTrack,
            total_frames: 0,
            current_frame: 0,
            start_frame: 0,
            end_frame: 0,
            ref_frame: 0,
            motion_mode: TrackerMotionMode::SimilarityScaleRotate,
            profile: TrackerProfileKind::SmoothPan,
            region_quad: [[80.0, 45.0], [240.0, 45.0], [240.0, 135.0], [80.0, 135.0]],
            export_text: true,
            export_mask: false,
            track_clip_tags: true,
            include_estimated: true,
            mask: TrackerMaskUiConfig::default(),
            tracking_active: false,
            progress_done: 0,
            progress_total: 0,
            tracked_poses: Vec::new(),
            inspected_idx: 0,
            verify_thumb_rgba: None,
            verify_thumb_rev: 0,
            last_copied_ae_data: None,
            paste_text: String::new(),
            needs_host_clipboard: false,
            parsed_summary: None,
            parsed_error: None,
            parsed_valid: false,
            motion_opts: MotionApplyUiOptions::default(),
            status_msg: None,
        }
    }
}

/// UI state for `Automation -> SVG -> ASS Drawing` ([`crate::ActiveDialog::SvgImport`]).
#[derive(Debug, Clone)]
pub struct SvgImportUiState {
    pub source_path: Option<String>,
    pub svg_xml: String,
    pub pos_x: f32,
    pub pos_y: f32,
    pub scale_pct: f32,
    pub subpixel_scale: u8,
    pub merge_same_color: bool,
    pub status_msg: Option<String>,
}

impl Default for SvgImportUiState {
    fn default() -> Self {
        Self {
            source_path: None,
            svg_xml: String::new(),
            pos_x: 0.0,
            pos_y: 0.0,
            scale_pct: 100.0,
            subpixel_scale: 1,
            merge_same_color: true,
            status_msg: None,
        }
    }
}

impl SvgImportUiState {
    /// Converts this UI state into an [`SvgImportConfig`], inheriting timing/style context.
    #[must_use]
    pub fn to_config(&self, start_cs: u32, end_cs: u32, style: String) -> SvgImportConfig {
        SvgImportConfig {
            pos_x: self.pos_x,
            pos_y: self.pos_y,
            scale_pct: self.scale_pct,
            subpixel_scale: self.subpixel_scale,
            merge_same_color: self.merge_same_color,
            start_cs,
            end_cs: end_cs.max(start_cs + 1),
            layer: 0,
            style,
        }
    }
}

/// Renders [`crate::ActiveDialog::FadeWorks`].
pub fn show_fadeworks_dialog(
    ui: &mut Ui,
    cfg: &mut FadeWorksConfig,
    fps: f64,
    palette: &Palette,
    catalog: &Catalog,
) -> Option<DialogAction> {
    const INNER_W: f32 = 440.0;
    ui.vertical(|ui| {
        ui.set_min_width(INNER_W);
        ui.set_max_width(INNER_W);

        cyber_card(
            ui,
            palette,
            catalog.get("dlg-auto-fw-kind").unwrap_or("Fade Mode"),
            |ui| render_fadeworks_modes(ui, cfg, catalog),
        );
        ui.add_space(6.0);
        cyber_card(
            ui,
            palette,
            catalog
                .get("dlg-auto-fw-params")
                .unwrap_or("Fade Parameters"),
            |ui| render_fadeworks_params(ui, cfg, catalog),
        );

        let mut fps_hint = String::new();
        let fps_str = format!("{fps:.3}");
        if !catalog.format_into("dlg-auto-fw-fps-hint", &[("fps", &fps_str)], &mut fps_hint) {
            fps_hint = format!("Effective FPS: {fps_str}");
        }
        ui.add_space(4.0);
        ui.label(
            RichText::new(fps_hint)
                .small()
                .color(rgba(palette.text_secondary)),
        );
        ui.checkbox(
            &mut cfg.interpolate_sequence,
            catalog
                .get("dlg-auto-fw-seq-alpha")
                .unwrap_or("Interpolate sequence \\alpha ramp"),
        );
        ui.checkbox(
            &mut cfg.replace_existing,
            catalog
                .get("dlg-auto-fw-replace")
                .unwrap_or("Replace existing \\fad / \\fade tags"),
        );

        let apply_lbl = catalog.get("dlg-auto-apply").unwrap_or("Apply");
        let cancel_lbl = catalog.get("btn-cancel").unwrap_or("Cancel");
        let help_lbl = catalog.get("btn-help").unwrap_or("Help");
        let [apply_c, cancel_c, help_c] = ui_theme::dialog_footer_buttons(
            ui,
            [
                (apply_lbl, true, true),
                (cancel_lbl, true, false),
                (help_lbl, true, false),
            ],
        );
        if apply_c {
            Some(DialogAction::ApplyFadeWorks)
        } else if cancel_c {
            Some(DialogAction::Close)
        } else if help_c {
            Some(DialogAction::OpenHelp(HelpTopic::Automation))
        } else {
            None
        }
    })
    .inner
}

fn render_fadeworks_modes(ui: &mut Ui, cfg: &mut FadeWorksConfig, catalog: &Catalog) {
    let unit_lbl = catalog.get("dlg-auto-fw-unit").unwrap_or("Unit:");
    let unit_ms = catalog
        .get("dlg-auto-fw-unit-ms")
        .unwrap_or("Milliseconds (ms)");
    let unit_frames = catalog
        .get("dlg-auto-fw-unit-frames")
        .unwrap_or("Frames (FPS)");
    let kind_lbl = catalog.get("dlg-auto-fw-kind").unwrap_or("Fade Mode:");
    let kind_simple = catalog
        .get("dlg-auto-fw-kind-simple")
        .unwrap_or("Simple (\\fad)");
    let kind_complex = catalog
        .get("dlg-auto-fw-kind-complex")
        .unwrap_or("Complex (\\fade)");

    egui::Grid::new("fw_mode_grid")
        .num_columns(2)
        .spacing([10.0, 6.0])
        .show(ui, |ui| {
            ui.label(unit_lbl);
            ui.horizontal(|ui| {
                ui.radio_value(&mut cfg.unit, FadeUnit::Milliseconds, unit_ms);
                ui.radio_value(&mut cfg.unit, FadeUnit::Frames, unit_frames);
            });
            ui.end_row();

            ui.label(kind_lbl);
            ComboBox::from_id_salt("fw_kind_combo")
                .selected_text(match cfg.kind {
                    FadeKind::SimpleFad => kind_simple,
                    FadeKind::ThreeAlphaFade => kind_complex,
                })
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut cfg.kind, FadeKind::SimpleFad, kind_simple);
                    ui.selectable_value(&mut cfg.kind, FadeKind::ThreeAlphaFade, kind_complex);
                });
            ui.end_row();
        });
}

fn render_fadeworks_params(ui: &mut Ui, cfg: &mut FadeWorksConfig, catalog: &Catalog) {
    let in_lbl = catalog.get("dlg-auto-fw-in").unwrap_or("Fade in:");
    let out_lbl = catalog.get("dlg-auto-fw-out").unwrap_or("Fade out:");
    let suffix = match cfg.unit {
        FadeUnit::Milliseconds => " ms",
        FadeUnit::Frames => " f",
    };

    egui::Grid::new("fw_params_grid")
        .num_columns(2)
        .spacing([10.0, 6.0])
        .show(ui, |ui| {
            ui.label(in_lbl);
            let r_in = ui.add(
                DragValue::new(&mut cfg.fade_in)
                    .range(0..=600_000)
                    .speed(10.0)
                    .suffix(suffix),
            );
            r_in.widget_info(|| labeled_drag_info(ui.is_enabled(), f64::from(cfg.fade_in), in_lbl));
            ui.end_row();

            ui.label(out_lbl);
            let r_out = ui.add(
                DragValue::new(&mut cfg.fade_out)
                    .range(0..=600_000)
                    .speed(10.0)
                    .suffix(suffix),
            );
            r_out.widget_info(|| {
                labeled_drag_info(ui.is_enabled(), f64::from(cfg.fade_out), out_lbl)
            });
            ui.end_row();

            if cfg.kind == FadeKind::ThreeAlphaFade || cfg.interpolate_sequence {
                let a1_lbl = catalog.get("dlg-auto-fw-a1").unwrap_or("Alpha start:");
                ui.label(a1_lbl);
                let r1 = ui.add(DragValue::new(&mut cfg.alpha1).range(0..=255));
                r1.widget_info(|| {
                    labeled_drag_info(ui.is_enabled(), f64::from(cfg.alpha1), a1_lbl)
                });
                ui.end_row();

                let a2_lbl = catalog.get("dlg-auto-fw-a2").unwrap_or("Alpha mid:");
                ui.label(a2_lbl);
                let r2 = ui.add(DragValue::new(&mut cfg.alpha2).range(0..=255));
                r2.widget_info(|| {
                    labeled_drag_info(ui.is_enabled(), f64::from(cfg.alpha2), a2_lbl)
                });
                ui.end_row();

                let a3_lbl = catalog.get("dlg-auto-fw-a3").unwrap_or("Alpha end:");
                ui.label(a3_lbl);
                let r3 = ui.add(DragValue::new(&mut cfg.alpha3).range(0..=255));
                r3.widget_info(|| {
                    labeled_drag_info(ui.is_enabled(), f64::from(cfg.alpha3), a3_lbl)
                });
                ui.end_row();
            }
        });
}

/// Renders [`crate::ActiveDialog::BlurGlow`].
pub fn show_blur_glow_dialog(
    ui: &mut Ui,
    cfg: &mut BlurGlowConfig,
    sampled_sigma: Option<f32>,
    video_loaded: bool,
    palette: &Palette,
    catalog: &Catalog,
) -> Option<DialogAction> {
    const INNER_W: f32 = 440.0;
    let mut action = None;
    ui.vertical(|ui| {
        ui.set_min_width(INNER_W);
        ui.set_max_width(INNER_W);

        cyber_card(
            ui,
            palette,
            catalog.get("dlg-auto-blur-title").unwrap_or("Blur & Glow"),
            |ui| {
                render_blur_glow_grid(ui, cfg, catalog);
                ui.add_space(6.0);
                ui.checkbox(
                    &mut cfg.split_border,
                    catalog
                        .get("dlg-auto-blur-split-border")
                        .unwrap_or("Split outline into separate border layer"),
                );
                ui.checkbox(
                    &mut cfg.add_glow,
                    catalog
                        .get("dlg-auto-blur-add-glow")
                        .unwrap_or("Add outer glow layer(s)"),
                );
                if cfg.add_glow {
                    ui.checkbox(
                        &mut cfg.double_glow,
                        catalog
                            .get("dlg-auto-blur-double")
                            .unwrap_or("Double glow pass (outer + inner halo)"),
                    );
                }
            },
        );
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            let sample_lbl = catalog
                .get("dlg-auto-blur-sample")
                .unwrap_or("Sample from Video");
            if ui_theme::dialog_button_enabled(ui, video_loaded, sample_lbl, false).clicked() {
                action = Some(DialogAction::SampleVideoBlur);
            }
            if let Some(sigma) = sampled_sigma {
                let s_str = format!("{sigma:.2}");
                let mut msg = String::new();
                if !catalog.format_into(
                    "dlg-auto-blur-sampled-hint",
                    &[("sigma", &s_str)],
                    &mut msg,
                ) {
                    msg = format!("Estimated video blur sigma: {s_str}");
                }
                ui.label(RichText::new(msg).small().color(rgba(palette.focus_ring)));
            }
        });

        let apply_lbl = catalog.get("dlg-auto-apply").unwrap_or("Apply");
        let cancel_lbl = catalog.get("btn-cancel").unwrap_or("Cancel");
        let help_lbl = catalog.get("btn-help").unwrap_or("Help");
        let [apply_c, cancel_c, help_c] = ui_theme::dialog_footer_buttons(
            ui,
            [
                (apply_lbl, true, true),
                (cancel_lbl, true, false),
                (help_lbl, true, false),
            ],
        );
        if apply_c {
            action = Some(DialogAction::ApplyBlurGlow);
        } else if cancel_c {
            action = Some(DialogAction::Close);
        } else if help_c {
            action = Some(DialogAction::OpenHelp(HelpTopic::Automation));
        }
    });
    action
}

fn render_blur_glow_grid(ui: &mut Ui, cfg: &mut BlurGlowConfig, catalog: &Catalog) {
    let core_lbl = catalog
        .get("dlg-auto-blur-core")
        .unwrap_or("Core blur (\\blur):");
    let b_size_lbl = catalog
        .get("dlg-auto-blur-border-size")
        .unwrap_or("Border size (\\bord):");
    let b_blur_lbl = catalog
        .get("dlg-auto-blur-border-blur")
        .unwrap_or("Border blur (\\blur):");
    let glow_lbl = catalog
        .get("dlg-auto-blur-glow")
        .unwrap_or("Glow blur (\\blur):");
    let g_alpha_lbl = catalog
        .get("dlg-auto-blur-glow-alpha")
        .unwrap_or("Glow alpha (\\alpha):");
    let g_spread_lbl = catalog
        .get("dlg-auto-blur-glow-size")
        .unwrap_or("Glow spread (+px):");
    let g_col_lbl = catalog.get("dlg-auto-blur-color").unwrap_or("Glow color:");

    egui::Grid::new("blur_glow_grid")
        .num_columns(2)
        .spacing([10.0, 6.0])
        .show(ui, |ui| {
            ui.label(core_lbl);
            let r1 = ui.add(
                DragValue::new(&mut cfg.core_blur)
                    .range(0.0..=50.0)
                    .speed(0.1),
            );
            r1.widget_info(|| {
                labeled_drag_info(ui.is_enabled(), f64::from(cfg.core_blur), core_lbl)
            });
            ui.end_row();

            if cfg.split_border {
                ui.label(b_size_lbl);
                let rb1 = ui.add(
                    DragValue::new(&mut cfg.border_size)
                        .range(0.0..=40.0)
                        .speed(0.1),
                );
                rb1.widget_info(|| {
                    labeled_drag_info(ui.is_enabled(), f64::from(cfg.border_size), b_size_lbl)
                });
                ui.end_row();

                ui.label(b_blur_lbl);
                let rb2 = ui.add(
                    DragValue::new(&mut cfg.border_blur)
                        .range(0.0..=50.0)
                        .speed(0.1),
                );
                rb2.widget_info(|| {
                    labeled_drag_info(ui.is_enabled(), f64::from(cfg.border_blur), b_blur_lbl)
                });
                ui.end_row();
            }

            if cfg.add_glow {
                ui.label(glow_lbl);
                let r2 = ui.add(
                    DragValue::new(&mut cfg.glow_blur)
                        .range(0.0..=80.0)
                        .speed(0.25),
                );
                r2.widget_info(|| {
                    labeled_drag_info(ui.is_enabled(), f64::from(cfg.glow_blur), glow_lbl)
                });
                ui.end_row();

                ui.label(g_spread_lbl);
                let r3 = ui.add(
                    DragValue::new(&mut cfg.glow_spread)
                        .range(0.0..=40.0)
                        .speed(0.25),
                );
                r3.widget_info(|| {
                    labeled_drag_info(ui.is_enabled(), f64::from(cfg.glow_spread), g_spread_lbl)
                });
                ui.end_row();

                ui.label(g_alpha_lbl);
                let r4 = ui.add(DragValue::new(&mut cfg.glow_alpha).range(0..=255));
                r4.widget_info(|| {
                    labeled_drag_info(ui.is_enabled(), f64::from(cfg.glow_alpha), g_alpha_lbl)
                });
                ui.end_row();

                ui.label(g_col_lbl);
                let _ = exact_color_edit_button_srgb_localized(
                    ui,
                    g_col_lbl.trim(),
                    &mut cfg.glow_color_rgb,
                    catalog,
                );
                ui.end_row();
            }
        });
}

/// Renders [`crate::ActiveDialog::MotionTracker`] (unified 2-tab Sign & Motion Tracker Studio).
pub fn show_motion_tracker_dialog(
    ui: &mut Ui,
    st: &mut MotionTrackerUiState,
    video_loaded: bool,
    palette: &Palette,
    catalog: &Catalog,
) -> Option<DialogAction> {
    const INNER_W: f32 = 580.0;
    let mut action = None;
    ui.vertical(|ui| {
        ui.set_min_width(INNER_W);
        ui.set_max_width(INNER_W);

        let tab_video = catalog
            .get("dlg-auto-trk-tab-video")
            .unwrap_or("Video Sign Tracker");
        let tab_data = catalog
            .get("dlg-auto-trk-tab-data")
            .unwrap_or("Mocha / After Effects Data");
        let active_idx = match st.active_tab {
            TrackerTab::VideoTrack => 0,
            TrackerTab::ImportData => 1,
        };
        let tab_spring_pos = eval_tab_transition_spring(
            ui.ctx(),
            ui.make_persistent_id("trk_tab_spring"),
            active_idx,
        );
        let tab_row = ui.horizontal(|ui| {
            let r0 = ui.selectable_value(&mut st.active_tab, TrackerTab::VideoTrack, tab_video);
            let r1 = ui.selectable_value(&mut st.active_tab, TrackerTab::ImportData, tab_data);
            (r0.rect, r1.rect)
        });
        let (r0, r1) = tab_row.inner;
        let t_tab = tab_spring_pos.clamp(0.0, 1.0);
        let ind_x0 = egui::lerp(r0.min.x..=r1.min.x, t_tab);
        let ind_x1 = egui::lerp(r0.max.x..=r1.max.x, t_tab);
        let ppp = ui.ctx().pixels_per_point();
        let ind_y = snap_px(r0.max.y.max(r1.max.y) + 2.0, ppp);
        ui.painter().line_segment(
            [
                egui::pos2(snap_px(ind_x0, ppp), ind_y),
                egui::pos2(snap_px(ind_x1, ppp), ind_y),
            ],
            Stroke::new(
                2.0 / ppp.clamp(0.5, 16.0),
                rgba(palette.cyber_header_accent),
            ),
        );
        ui.separator();
        ui.add_space(4.0);

        ScrollArea::vertical()
            .id_salt("motion_tracker_studio_scroll")
            .max_height(410.0)
            .auto_shrink([false, true])
            .show(ui, |ui| match st.active_tab {
                TrackerTab::VideoTrack => {
                    if let Some(a) =
                        render_tracker_video_tab(ui, st, video_loaded, palette, catalog)
                    {
                        action = Some(a);
                    }
                }
                TrackerTab::ImportData => {
                    if let Some(a) = render_tracker_import_tab(ui, st, palette, catalog) {
                        action = Some(a);
                    }
                }
            });

        let msg = st.status_msg.as_deref().unwrap_or_else(|| {
            catalog
                .get("dlg-auto-trk-status-empty")
                .unwrap_or("Configure track quad or paste AE/Mocha data to apply motion tags.")
        });
        ui.add_space(4.0);
        ui.label(
            RichText::new(msg)
                .small()
                .color(rgba(palette.text_secondary)),
        );

        let help_lbl = catalog.get("btn-help").unwrap_or("Help");
        let close_lbl = catalog.get("btn-close").unwrap_or("Close");
        let [help_c, close_c] = ui_theme::dialog_footer_buttons(
            ui,
            [(help_lbl, true, false), (close_lbl, true, false)],
        );
        if help_c {
            action = Some(DialogAction::OpenHelp(HelpTopic::Automation));
        } else if close_c {
            action = Some(DialogAction::Close);
        }
    });
    action
}

fn render_tracker_video_tab(
    ui: &mut Ui,
    st: &mut MotionTrackerUiState,
    video_loaded: bool,
    palette: &Palette,
    catalog: &Catalog,
) -> Option<DialogAction> {
    let mut action = None;
    cyber_card(
        ui,
        palette,
        catalog
            .get("dlg-auto-trk-tab-video")
            .unwrap_or("Tracking Parameters"),
        |ui| {
            render_tracker_settings_grid(ui, st, catalog);
        },
    );
    ui.add_space(4.0);
    cyber_card(
        ui,
        palette,
        catalog
            .get("dlg-auto-trk-corners")
            .unwrap_or("Region Quad [TL, TR, BR, BL]"),
        |ui| {
            if let Some(a) = render_tracker_quad_grid(ui, st, catalog) {
                action = Some(a);
            }
        },
    );
    ui.add_space(4.0);
    cyber_card(
        ui,
        palette,
        catalog
            .get("dlg-auto-trk-export-opts")
            .unwrap_or("Output & Mask Options"),
        |ui| {
            render_tracker_export_mask(ui, st, catalog);
        },
    );

    if !video_loaded {
        ui.add_space(4.0);
        ui.label(
            RichText::new(
                catalog
                    .get("dlg-auto-trk-no-video")
                    .unwrap_or("Load a video to enable automatic visual sign tracking."),
            )
            .small()
            .color(rgba(palette.warning)),
        );
    }

    ui.add_space(6.0);
    ui.horizontal(|ui| {
        if st.tracking_active {
            let frac = tracker_progress_fraction(st.progress_done, st.progress_total);
            ui.add(
                ProgressBar::new(frac)
                    .desired_width(240.0)
                    .text(format!("{}/{}", st.progress_done, st.progress_total)),
            );
            let cancel_lbl = catalog.get("dlg-auto-trk-cancel").unwrap_or("Cancel Track");
            if ui_theme::dialog_button(ui, cancel_lbl, false).clicked() {
                action = Some(DialogAction::CancelSignTracker);
            }
        } else {
            let run_lbl = catalog.get("dlg-auto-trk-run").unwrap_or("Track Sign");
            if ui_theme::dialog_button_enabled(ui, video_loaded, run_lbl, true).clicked() {
                action = Some(DialogAction::RunSignTracker);
            }
            let has_poses = !st.tracked_poses.is_empty();
            let apply_lbl = catalog
                .get("dlg-auto-trk-apply-subs")
                .unwrap_or("Apply Track to Subtitles");
            if ui_theme::dialog_button_enabled(ui, has_poses, apply_lbl, false).clicked() {
                action = Some(DialogAction::ApplySignTrackToSubtitles);
            }
            let copy_lbl = catalog
                .get("dlg-auto-trk-copy-ae")
                .unwrap_or("Copy AE Keyframe Data");
            if ui_theme::dialog_button_enabled(ui, has_poses, copy_lbl, false).clicked() {
                action = Some(DialogAction::CopyAeKeyframeData);
            }
        }
    });

    if !st.tracked_poses.is_empty()
        && let Some(a) = render_tracker_results_bar(ui, st, palette, catalog)
    {
        action = Some(a);
    }
    action
}

fn render_tracker_settings_grid(ui: &mut Ui, st: &mut MotionTrackerUiState, catalog: &Catalog) {
    let max_f = st.total_frames.saturating_sub(1).max(st.end_frame);
    let sf_lbl = catalog
        .get("dlg-auto-trk-start-frame")
        .unwrap_or("Start frame:");
    let ef_lbl = catalog
        .get("dlg-auto-trk-end-frame")
        .unwrap_or("End frame:");
    let rf_lbl = catalog
        .get("dlg-auto-trk-ref-frame")
        .unwrap_or("Anchor frame:");
    let mode_lbl = catalog.get("dlg-auto-trk-mode").unwrap_or("Motion model:");
    let prof_lbl = catalog
        .get("dlg-auto-trk-profile")
        .unwrap_or("Dynamics profile:");

    let m_trans = catalog
        .get("dlg-auto-trk-mode-translation")
        .unwrap_or("Translation (2-DOF)");
    let m_sim = catalog
        .get("dlg-auto-trk-mode-scale-rot")
        .unwrap_or("Similarity (Scale + Rotate)");
    let m_persp = catalog
        .get("dlg-auto-trk-mode-perspective")
        .unwrap_or("Perspective (4-Corner Quad)");

    let p_static = catalog
        .get("dlg-auto-trk-prof-static")
        .unwrap_or("Static Sign");
    let p_smooth = catalog
        .get("dlg-auto-trk-prof-smooth")
        .unwrap_or("Smooth Pan");
    let p_fast = catalog
        .get("dlg-auto-trk-prof-fast")
        .unwrap_or("Fast Motion");
    let p_fade = catalog
        .get("dlg-auto-trk-prof-fade")
        .unwrap_or("Fade Tolerant");

    egui::Grid::new("tracker_video_grid")
        .num_columns(4)
        .spacing([10.0, 5.0])
        .show(ui, |ui| {
            ui.label(mode_lbl);
            ComboBox::from_id_salt("trk_model_combo")
                .selected_text(match st.motion_mode {
                    TrackerMotionMode::Translation => m_trans,
                    TrackerMotionMode::SimilarityScaleRotate => m_sim,
                    TrackerMotionMode::PerspectiveQuad => m_persp,
                })
                .show_ui(ui, |ui| {
                    ui.selectable_value(
                        &mut st.motion_mode,
                        TrackerMotionMode::Translation,
                        m_trans,
                    );
                    ui.selectable_value(
                        &mut st.motion_mode,
                        TrackerMotionMode::SimilarityScaleRotate,
                        m_sim,
                    );
                    ui.selectable_value(
                        &mut st.motion_mode,
                        TrackerMotionMode::PerspectiveQuad,
                        m_persp,
                    );
                });
            ui.label(prof_lbl);
            ComboBox::from_id_salt("trk_profile_combo")
                .selected_text(match st.profile {
                    TrackerProfileKind::StaticSign => p_static,
                    TrackerProfileKind::SmoothPan => p_smooth,
                    TrackerProfileKind::FastMotion => p_fast,
                    TrackerProfileKind::FadeTolerant => p_fade,
                })
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut st.profile, TrackerProfileKind::StaticSign, p_static);
                    ui.selectable_value(&mut st.profile, TrackerProfileKind::SmoothPan, p_smooth);
                    ui.selectable_value(&mut st.profile, TrackerProfileKind::FastMotion, p_fast);
                    ui.selectable_value(&mut st.profile, TrackerProfileKind::FadeTolerant, p_fade);
                });
            ui.end_row();

            ui.label(sf_lbl);
            let r1 = ui.add(DragValue::new(&mut st.start_frame).range(0..=max_f));
            r1.widget_info(|| {
                labeled_drag_info(ui.is_enabled(), f64::from(st.start_frame), sf_lbl)
            });
            ui.label(ef_lbl);
            let r2 = ui.add(DragValue::new(&mut st.end_frame).range(0..=max_f));
            r2.widget_info(|| labeled_drag_info(ui.is_enabled(), f64::from(st.end_frame), ef_lbl));
            ui.end_row();

            ui.label(rf_lbl);
            let r3 = ui.add(DragValue::new(&mut st.ref_frame).range(0..=max_f));
            r3.widget_info(|| labeled_drag_info(ui.is_enabled(), f64::from(st.ref_frame), rf_lbl));
            ui.label("");
            ui.label("");
            ui.end_row();
        });
}

fn render_tracker_quad_grid(
    ui: &mut Ui,
    st: &mut MotionTrackerUiState,
    catalog: &Catalog,
) -> Option<DialogAction> {
    let mut action = None;
    ui.horizontal(|ui| {
        ui.strong(
            catalog
                .get("dlg-auto-trk-corners")
                .unwrap_or("Region Quad [TL, TR, BR, BL]:"),
        );
        let sel_lbl = catalog
            .get("dlg-auto-trk-from-sel")
            .unwrap_or("Set from Selected Line / \\clip");
        if ui_theme::dialog_button(ui, sel_lbl, false).clicked() {
            action = Some(DialogAction::TrackerRegionFromSelection);
        }
    });
    egui::Grid::new("tracker_quad_grid")
        .num_columns(4)
        .spacing([8.0, 4.0])
        .show(ui, |ui| {
            const NAMES: [&str; 4] = ["TL", "TR", "BR", "BL"];
            for (i, label) in NAMES.iter().enumerate() {
                ui.label(format!("{label} X:"));
                let rx = ui.add(DragValue::new(&mut st.region_quad[i][0]).speed(1.0));
                rx.widget_info(|| {
                    labeled_drag_info(ui.is_enabled(), st.region_quad[i][0], &format!("{label} X"))
                });
                ui.label("Y:");
                let ry = ui.add(DragValue::new(&mut st.region_quad[i][1]).speed(1.0));
                ry.widget_info(|| {
                    labeled_drag_info(ui.is_enabled(), st.region_quad[i][1], &format!("{label} Y"))
                });
                if i % 2 == 1 {
                    ui.end_row();
                }
            }
        });
    action
}

fn render_tracker_export_mask(ui: &mut Ui, st: &mut MotionTrackerUiState, catalog: &Catalog) {
    ui.horizontal_wrapped(|ui| {
        ui.checkbox(
            &mut st.export_text,
            catalog
                .get("dlg-auto-trk-export-text")
                .unwrap_or("Export tracked subtitle tags"),
        );
        ui.checkbox(
            &mut st.export_mask,
            catalog
                .get("dlg-auto-trk-mask-enable")
                .unwrap_or("Generate \\p1 background mask"),
        );
        ui.checkbox(
            &mut st.track_clip_tags,
            catalog
                .get("dlg-auto-trk-track-clip")
                .unwrap_or("Warp \\clip / \\iclip tags"),
        );
        ui.checkbox(
            &mut st.include_estimated,
            catalog
                .get("dlg-auto-trk-include-est")
                .unwrap_or("Include Estimated frames"),
        );
    });
    if st.export_mask {
        ui.horizontal_wrapped(|ui| {
            ui.checkbox(
                &mut st.mask.auto_blur,
                catalog
                    .get("dlg-auto-trk-mask-blur")
                    .unwrap_or("Auto-blur edge"),
            );
            ui.checkbox(
                &mut st.mask.auto_perimeter_colors,
                catalog
                    .get("dlg-auto-trk-mask-colors")
                    .unwrap_or("Auto-sample border colors"),
            );
            ui.checkbox(
                &mut st.mask.gradient,
                catalog
                    .get("dlg-auto-trk-mask-grad")
                    .unwrap_or("Vertical gradient mask"),
            );
            ui.label(
                catalog
                    .get("dlg-auto-trk-mask-pad")
                    .unwrap_or("Padding (px):"),
            );
            ui.add(
                DragValue::new(&mut st.mask.padding_px)
                    .range(0.0..=40.0)
                    .speed(0.5),
            );
            ui.label(
                catalog
                    .get("dlg-auto-trk-mask-layer")
                    .unwrap_or("Mask layer offset:"),
            );
            ui.add(DragValue::new(&mut st.mask.layer_offset).range(-10..=10));
        });
    }
}

fn render_tracker_results_bar(
    ui: &mut Ui,
    st: &mut MotionTrackerUiState,
    palette: &Palette,
    catalog: &Catalog,
) -> Option<DialogAction> {
    let mut action = None;
    ui.separator();
    let count = st.tracked_poses.len();
    if st.inspected_idx >= count {
        st.inspected_idx = count - 1;
    }

    ui.label(
        catalog
            .get("dlg-auto-trk-conf-bar")
            .unwrap_or("Frame confidence timeline:"),
    );
    let bar_w = ui.available_width().max(200.0);
    let (bar_rect, bar_resp) =
        ui.allocate_exact_size(Vec2::new(bar_w, 16.0), Sense::click_and_drag());
    let painter = ui.painter_at(bar_rect);
    let step_w = bar_w / (count as f32);
    for (idx, pose) in st.tracked_poses.iter().enumerate() {
        let col = match pose.confidence {
            TrackerConfidenceTier::Tracked(_) => rgba(palette.grid_cps_ok),
            TrackerConfidenceTier::Estimated(_) => rgba(palette.warning),
            TrackerConfidenceTier::Occluded => rgba(palette.error),
        };
        let x0 = bar_rect.left() + (idx as f32) * step_w;
        let x1 = (bar_rect.left() + ((idx + 1) as f32) * step_w).max(x0 + 1.0);
        painter.rect_filled(
            Rect::from_min_max(
                egui::pos2(x0, bar_rect.top()),
                egui::pos2(x1, bar_rect.bottom()),
            ),
            0.0,
            col,
        );
    }
    let sel_x = bar_rect.left() + (st.inspected_idx as f32 + 0.5) * step_w;
    painter.line_segment(
        [
            egui::pos2(sel_x, bar_rect.top() - 1.0),
            egui::pos2(sel_x, bar_rect.bottom() + 1.0),
        ],
        egui::Stroke::new(2.0, rgba(palette.text_primary)),
    );
    if (bar_resp.clicked() || bar_resp.dragged())
        && let Some(pos) = bar_resp.interact_pointer_pos()
    {
        let rel = ((pos.x - bar_rect.left()) / bar_w.max(1.0)).clamp(0.0, 0.9999);
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let next_idx = ((rel * (count as f32)) as usize).min(count - 1);
        if next_idx != st.inspected_idx {
            action = Some(DialogAction::TrackerInspectFrame(next_idx));
        }
    }

    let pose = st.tracked_poses[st.inspected_idx];
    let conf_text = format_tracker_pose_status(pose.frame, pose.confidence, catalog);
    ui.horizontal(|ui| {
        if let Some((tw, th, ref pixels)) = st.verify_thumb_rgba
            && tw > 0
            && th > 0
            && pixels.len() == (tw as usize).saturating_mul(th as usize).saturating_mul(4)
        {
            let tex_id = ui.make_persistent_id("sign_tracker_verify_tex");
            let rev = st.verify_thumb_rev;
            let cached = ui
                .ctx()
                .data(|d| d.get_temp::<(u64, TextureHandle)>(tex_id));
            let handle = match cached {
                Some((prev_rev, h)) if prev_rev == rev => h,
                _ => {
                    let img =
                        ColorImage::from_rgba_unmultiplied([tw as usize, th as usize], pixels);
                    let h = ui.ctx().load_texture(
                        "sign_tracker_verify_thumb",
                        img,
                        TextureOptions::LINEAR,
                    );
                    ui.ctx()
                        .data_mut(|d| d.insert_temp(tex_id, (rev, h.clone())));
                    h
                }
            };
            ui.image((handle.id(), Vec2::new(140.0, 56.0)));
        }
        ui.vertical(|ui| {
            ui.label(conf_text);
            let corr_lbl = catalog
                .get("dlg-auto-trk-correct-quad")
                .unwrap_or("Update Frame Pose");
            if ui_theme::dialog_button(ui, corr_lbl, false).clicked() {
                action = Some(DialogAction::CorrectFrameQuad);
            }
        });
    });
    action
}

fn render_tracker_import_tab(
    ui: &mut Ui,
    st: &mut MotionTrackerUiState,
    palette: &Palette,
    catalog: &Catalog,
) -> Option<DialogAction> {
    let mut action = None;
    ui.horizontal(|ui| {
        ui.label(
            catalog
                .get("dlg-auto-trk-paste-label")
                .unwrap_or("Motion Data (After Effects / Mocha Corner Pin):"),
        );
        let paste_lbl = catalog
            .get("dlg-auto-trk-paste-btn")
            .unwrap_or("Paste from Clipboard");
        if ui_theme::dialog_button(ui, paste_lbl, false).clicked() {
            action = Some(DialogAction::PasteMotionFromClipboard);
        }
    });
    cyber_well(ui, palette, |ui| {
        ScrollArea::vertical()
            .id_salt("tracker_paste_scroll")
            .max_height(140.0)
            .show(ui, |ui| {
                ui.add(
                    TextEdit::multiline(&mut st.paste_text)
                        .desired_width(ui.available_width())
                        .desired_rows(6)
                        .code_editor(),
                );
            });
    });
    if let Some(summary) = &st.parsed_summary {
        ui.label(
            RichText::new(summary)
                .small()
                .color(rgba(palette.grid_cps_ok)),
        );
    } else if let Some(err) = &st.parsed_error {
        ui.label(RichText::new(err).small().color(rgba(palette.warning)));
    }

    ui.horizontal_wrapped(|ui| {
        ui.checkbox(
            &mut st.motion_opts.apply_position,
            catalog.get("dlg-auto-trk-preset-pos").unwrap_or("Position"),
        );
        ui.checkbox(
            &mut st.motion_opts.apply_scale,
            catalog.get("dlg-auto-trk-preset-scale").unwrap_or("Scale"),
        );
        ui.checkbox(
            &mut st.motion_opts.apply_rotation,
            catalog.get("dlg-auto-trk-preset-rot").unwrap_or("Rotation"),
        );
        ui.checkbox(
            &mut st.motion_opts.apply_perspective,
            catalog
                .get("dlg-auto-trk-preset-persp")
                .unwrap_or("Perspective 4-Corner"),
        );
        ui.checkbox(
            &mut st.motion_opts.track_clip_tags,
            catalog
                .get("dlg-auto-trk-preset-clip")
                .unwrap_or("Track \\clip"),
        );
        ui.checkbox(
            &mut st.motion_opts.relative_to_first_keyframe,
            catalog
                .get("dlg-auto-trk-preset-rel")
                .unwrap_or("Relative to first keyframe"),
        );
    });
    ui.add_space(4.0);
    let apply_lbl = catalog
        .get("dlg-auto-trk-apply")
        .unwrap_or("Apply Motion Data");
    let can_apply = st.parsed_valid && !st.paste_text.trim().is_empty();
    if ui_theme::dialog_button_enabled(ui, can_apply, apply_lbl, true).clicked() {
        action = Some(DialogAction::ApplyMotionData);
    }
    action
}

fn show_clip_shape_params_grid(ui: &mut Ui, cfg: &mut ClipShapeConfig, catalog: &Catalog) {
    let scale_lbl = catalog
        .get("dlg-auto-clip-scale")
        .unwrap_or("Subpixel scale (\\p):");
    let blur_lbl = catalog
        .get("dlg-auto-clip-blur")
        .unwrap_or("Shape blur (\\blur):");
    let kb_before = ui.ctx().egui_wants_keyboard_input();
    let mut drag_lost_focus = false;
    egui::Grid::new("clip_shape_grid")
        .num_columns(2)
        .spacing([10.0, 6.0])
        .show(ui, |ui| {
            ui.label(scale_lbl);
            let rs = ui.add(DragValue::new(&mut cfg.scale).range(1..=8));
            drag_lost_focus |= rs.lost_focus();
            rs.widget_info(|| labeled_drag_info(ui.is_enabled(), f64::from(cfg.scale), scale_lbl));
            ui.end_row();

            ui.label(blur_lbl);
            let rb = ui.add(DragValue::new(&mut cfg.blur).range(0.0..=50.0).speed(0.1));
            drag_lost_focus |= rb.lost_focus();
            rb.widget_info(|| labeled_drag_info(ui.is_enabled(), f64::from(cfg.blur), blur_lbl));
            ui.end_row();
        });
    let kb_after = ui.ctx().egui_wants_keyboard_input();
    if (drag_lost_focus || (kb_before && !kb_after))
        && ui.input(|i| i.key_pressed(egui::Key::Enter))
    {
        let _ = ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Enter));
    }
}

/// Renders [`crate::ActiveDialog::ClipShape`].
pub fn show_clip_shape_dialog(
    ui: &mut Ui,
    cfg: &mut ClipShapeConfig,
    catalog: &Catalog,
) -> Option<DialogAction> {
    const INNER_W: f32 = 420.0;
    ui.vertical(|ui| {
        ui.set_min_width(INNER_W);
        ui.set_max_width(INNER_W);

        cyber_card_visuals(
            ui,
            catalog.get("dlg-auto-clip-dir").unwrap_or("Direction"),
            |ui| {
                ui.radio_value(
                    &mut cfg.direction,
                    ClipShapeDirection::ClipToShape,
                    catalog
                        .get("dlg-auto-clip-to-shape")
                        .unwrap_or("Clip -> ASS Shape (\\p)"),
                );
                ui.radio_value(
                    &mut cfg.direction,
                    ClipShapeDirection::ShapeToClip,
                    catalog
                        .get("dlg-auto-clip-shape-to-clip")
                        .unwrap_or("ASS Shape (\\p) -> \\clip"),
                );
            },
        );
        ui.add_space(6.0);

        cyber_card_visuals(
            ui,
            catalog
                .get("dlg-auto-clip-params")
                .unwrap_or("Shape Parameters"),
            |ui| {
                show_clip_shape_params_grid(ui, cfg, catalog);
                ui.add_space(4.0);
                ui.checkbox(
                    &mut cfg.insert_below_layer,
                    catalog
                        .get("dlg-auto-clip-below")
                        .unwrap_or("Insert new shape layer below source line"),
                );
                ui.checkbox(
                    &mut cfg.invert_clip,
                    catalog
                        .get("dlg-auto-clip-invert")
                        .unwrap_or("Use \\iclip (inverted mask)"),
                );
            },
        );

        let apply_lbl = catalog.get("dlg-auto-apply").unwrap_or("Apply");
        let cancel_lbl = catalog.get("btn-cancel").unwrap_or("Cancel");
        let help_lbl = catalog.get("btn-help").unwrap_or("Help");
        let [apply_c, cancel_c, help_c] = ui_theme::dialog_footer_buttons(
            ui,
            [
                (apply_lbl, true, true),
                (cancel_lbl, true, false),
                (help_lbl, true, false),
            ],
        );
        if apply_c {
            Some(DialogAction::ApplyClipShape)
        } else if cancel_c {
            Some(DialogAction::Close)
        } else if help_c {
            Some(DialogAction::OpenHelp(HelpTopic::Automation))
        } else {
            None
        }
    })
    .inner
}

/// Renders [`crate::ActiveDialog::SvgImport`].
pub fn show_svg_import_dialog(
    ui: &mut Ui,
    st: &mut SvgImportUiState,
    palette: &Palette,
    catalog: &Catalog,
) -> Option<DialogAction> {
    const INNER_W: f32 = 480.0;
    let mut action = None;
    ui.vertical(|ui| {
        ui.set_min_width(INNER_W);
        ui.set_max_width(INNER_W);

        cyber_card(
            ui,
            palette,
            catalog
                .get("dlg-auto-svg-source")
                .unwrap_or("SVG XML Source"),
            |ui| {
                ui.horizontal(|ui| {
                    let browse_lbl = catalog
                        .get("dlg-auto-svg-browse")
                        .unwrap_or("Browse .svg...");
                    if ui_theme::dialog_button(ui, browse_lbl, false).clicked() {
                        action = Some(DialogAction::BrowseSvgFile);
                    }
                    if let Some(path) = &st.source_path {
                        ui.add(
                            egui::Label::new(
                                RichText::new(path)
                                    .small()
                                    .color(rgba(palette.text_secondary)),
                            )
                            .truncate(),
                        )
                        .on_hover_text(path);
                    }
                });
                ui.add_space(4.0);
                cyber_well(ui, palette, |ui| {
                    ScrollArea::vertical()
                        .id_salt("svg_xml_scroll")
                        .max_height(126.0)
                        .show(ui, |ui| {
                            ui.add(
                                TextEdit::multiline(&mut st.svg_xml)
                                    .desired_width(ui.available_width())
                                    .desired_rows(6)
                                    .code_editor(),
                            );
                        });
                });
            },
        );
        ui.add_space(6.0);

        cyber_card(
            ui,
            palette,
            catalog
                .get("dlg-auto-svg-transform")
                .unwrap_or("Conversion Parameters"),
            |ui| {
                render_svg_import_grid(ui, st, catalog);
                ui.add_space(3.0);
                ui.checkbox(
                    &mut st.merge_same_color,
                    catalog
                        .get("dlg-auto-svg-merge")
                        .unwrap_or("Merge paths with matching fill/alpha"),
                );
            },
        );

        if let Some(ref msg) = st.status_msg {
            ui.add_space(4.0);
            ui.label(RichText::new(msg).small().color(rgba(palette.error)));
        }

        let can_apply = !st.svg_xml.trim().is_empty();
        let apply_lbl = catalog.get("dlg-auto-apply").unwrap_or("Apply");
        let cancel_lbl = catalog.get("btn-cancel").unwrap_or("Cancel");
        let help_lbl = catalog.get("btn-help").unwrap_or("Help");
        let [apply_c, cancel_c, help_c] = ui_theme::dialog_footer_buttons(
            ui,
            [
                (apply_lbl, can_apply, true),
                (cancel_lbl, true, false),
                (help_lbl, true, false),
            ],
        );
        if apply_c && can_apply {
            action = Some(DialogAction::ApplySvgImport);
        } else if cancel_c {
            action = Some(DialogAction::Close);
        } else if help_c {
            action = Some(DialogAction::OpenHelp(HelpTopic::Automation));
        }
    });
    action
}

fn render_svg_import_grid(ui: &mut Ui, st: &mut SvgImportUiState, catalog: &Catalog) {
    let scale_lbl = catalog.get("dlg-auto-svg-scale").unwrap_or("Scale (%):");
    let horiz_lbl = catalog.get("dlg-auto-svg-offset-x").unwrap_or("Offset X:");
    let vert_lbl = catalog.get("dlg-auto-svg-offset-y").unwrap_or("Offset Y:");
    let sp_lbl = catalog
        .get("dlg-auto-svg-subpixel")
        .unwrap_or("Subpixel scale (\\p):");

    egui::Grid::new("svg_import_grid")
        .num_columns(2)
        .spacing([10.0, 6.0])
        .show(ui, |ui| {
            ui.label(scale_lbl);
            let r1 = ui.add(
                DragValue::new(&mut st.scale_pct)
                    .range(1.0..=2_000.0)
                    .speed(2.0)
                    .suffix("%"),
            );
            r1.widget_info(|| {
                labeled_drag_info(ui.is_enabled(), f64::from(st.scale_pct), scale_lbl)
            });
            ui.end_row();

            ui.label(horiz_lbl);
            let r2 = ui.add(
                DragValue::new(&mut st.pos_x)
                    .range(-10_000.0..=10_000.0)
                    .speed(1.0),
            );
            r2.widget_info(|| labeled_drag_info(ui.is_enabled(), f64::from(st.pos_x), horiz_lbl));
            ui.end_row();

            ui.label(vert_lbl);
            let r3 = ui.add(
                DragValue::new(&mut st.pos_y)
                    .range(-10_000.0..=10_000.0)
                    .speed(1.0),
            );
            r3.widget_info(|| labeled_drag_info(ui.is_enabled(), f64::from(st.pos_y), vert_lbl));
            ui.end_row();

            ui.label(sp_lbl);
            let r4 = ui.add(DragValue::new(&mut st.subpixel_scale).range(1..=4));
            r4.widget_info(|| {
                labeled_drag_info(ui.is_enabled(), f64::from(st.subpixel_scale), sp_lbl)
            });
            ui.end_row();
        });
}

/// Computes normalized `[0.0, 1.0]` tracker progress without `u16` truncation above `65_535` frames.
#[inline]
#[must_use]
pub fn tracker_progress_fraction(done: u32, total: u32) -> f32 {
    let tot = total.max(1);
    #[allow(clippy::cast_possible_truncation)]
    let frac = (f64::from(done.min(tot)) / f64::from(tot)) as f32;
    frac.clamp(0.0, 1.0)
}

fn format_tracker_pose_status(
    frame: u32,
    confidence: TrackerConfidenceTier,
    catalog: &Catalog,
) -> String {
    let frame_s = frame.to_string();
    let mut out = String::with_capacity(40);
    match confidence {
        TrackerConfidenceTier::Tracked(sc) => {
            let score_s = format!("{sc:.2}");
            if !catalog.format_into(
                "dlg-auto-trk-pose-tracked",
                &[("frame", frame_s.as_str()), ("score", score_s.as_str())],
                &mut out,
            ) {
                out = format!("Frame {frame_s} \u{00b7} Tracked ({score_s})");
            }
        }
        TrackerConfidenceTier::Estimated(sc) => {
            let score_s = format!("{sc:.2}");
            if !catalog.format_into(
                "dlg-auto-trk-pose-estimated",
                &[("frame", frame_s.as_str()), ("score", score_s.as_str())],
                &mut out,
            ) {
                out = format!("Frame {frame_s} \u{00b7} Estimated ({score_s})");
            }
        }
        TrackerConfidenceTier::Occluded => {
            if !catalog.format_into(
                "dlg-auto-trk-pose-occluded",
                &[("frame", frame_s.as_str())],
                &mut out,
            ) {
                out = format!("Frame {frame_s} \u{00b7} Occluded (held)");
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn motion_tracker_progress_handles_large_frame_counts_and_formats_poses() {
        let p = tracker_progress_fraction(50_000, 100_000);
        assert!(
            (p - 0.5).abs() < 1e-6,
            "expected 0.5 for >u16::MAX, got {p}"
        );
        assert!((tracker_progress_fraction(120_000, 100_000) - 1.0).abs() < 1e-6);
        assert!((tracker_progress_fraction(0, 0) - 0.0).abs() < 1e-6);

        let en = Catalog::for_locale(i18n_catalog::Locale::En);
        let tracked = format_tracker_pose_status(42, TrackerConfidenceTier::Tracked(0.95), &en);
        assert!(tracked.contains("42") && tracked.contains("0.95"));
        let occluded = format_tracker_pose_status(7, TrackerConfidenceTier::Occluded, &en);
        assert!(occluded.contains('7'));
    }
}
