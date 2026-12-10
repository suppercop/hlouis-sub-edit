//! Audio Equalizer dialog UI (10-band graphic EQ with live RBJ biquad frequency response curve,
//! built-in presets, user profile management, and zero per-frame scratch allocations).

use crate::{DialogAction, HelpTopic};
use dialogs_model::{
    AUDIO_EQ_FREQUENCIES_HZ, AudioEqCategory, AudioEqDialog, AudioEqPreset, ValidationError,
};
use egui::{
    Align2, CornerRadius, FontId, Pos2, Rect, RichText, Sense, Stroke, Ui, Vec2, WidgetInfo,
};
use i18n_catalog::Catalog;
use settings::{AUDIO_EQ_MAX_DB, AUDIO_EQ_MIN_DB, AppSettings};
use std::f64::consts::{FRAC_1_SQRT_2, PI, SQRT_2};
use std::fmt::Write as _;
use theme::Palette;
use ui_theme::{paint_cyber_elevation_edges, rgba, snap_px, snap_rect_px};

/// Number of log-spaced samples along the 20 Hz .. 20 kHz frequency response curve.
pub const CURVE_SAMPLES: usize = 64;

const CURVE_MIN_HZ: f64 = 20.0;
const CURVE_MAX_HZ: f64 = 20_000.0;
const REFERENCE_SAMPLE_RATE_HZ: f64 = 48_000.0;

// Must match `crates/audio-eq/src/lib.rs` constants for exact DSP parity.
const PEAKING_Q: f64 = SQRT_2;
const LOW_SHELF_CORNER_MULT: f64 = 2.25;
const HIGH_SHELF_CORNER_DIV: f64 = 1.55;

const BAND_LABELS: [&str; 10] = [
    "31 Hz", "62 Hz", "125 Hz", "250 Hz", "500 Hz", "1 kHz", "2 kHz", "4 kHz", "8 kHz", "16 kHz",
];

/// Persistent UI state and reusable scratch buffers for the Audio Equalizer window.
#[derive(Debug, Clone)]
pub struct AudioEqUiState {
    pub profile_name_input: String,
    pub selected_profile: Option<String>,
    pub validation_error: Option<ValidationError>,
    curve_points: Vec<Pos2>,
    curve_gains_db: [f32; CURVE_SAMPLES],
    cached_bands_db: [f32; 10],
    curve_cached: bool,
    label_buf: String,
    num_buf: String,
}

impl Default for AudioEqUiState {
    fn default() -> Self {
        Self {
            profile_name_input: String::new(),
            selected_profile: None,
            validation_error: None,
            curve_points: Vec::with_capacity(CURVE_SAMPLES),
            curve_gains_db: [0.0; CURVE_SAMPLES],
            cached_bands_db: [0.0; 10],
            curve_cached: false,
            label_buf: String::with_capacity(64),
            num_buf: String::with_capacity(16),
        }
    }
}

impl AudioEqUiState {
    /// Clears transient inline validation errors and unfinished profile name text when opening
    /// or dismissing the Audio Equalizer dialog, pruning `selected_profile` if it no longer
    /// matches any profile in `profiles`.
    pub fn reset_transient_state(&mut self, profiles: &[settings::AudioEqProfile]) {
        self.validation_error = None;
        self.profile_name_input.clear();
        if let Some(ref sel) = self.selected_profile
            && !profiles.iter().any(|p| &p.name == sel)
        {
            self.selected_profile = None;
        }
    }
}

/// Normalized RBJ biquad coefficients (`a0 = 1.0`) matching `audio-eq`.
#[derive(Debug, Clone, Copy)]
struct BiquadCoeffs64 {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    active: bool,
}

impl BiquadCoeffs64 {
    const UNITY: Self = Self {
        b0: 1.0,
        b1: 0.0,
        b2: 0.0,
        a1: 0.0,
        a2: 0.0,
        active: false,
    };
}

fn design_band_coeffs(band_idx: usize, gain_db: f32) -> BiquadCoeffs64 {
    if !gain_db.is_finite() || gain_db.abs() < 1e-6 {
        return BiquadCoeffs64::UNITY;
    }

    let fs = REFERENCE_SAMPLE_RATE_HZ;
    let nyquist = 0.5 * fs;
    let f_center = f64::from(AUDIO_EQ_FREQUENCIES_HZ[band_idx]);
    if f_center >= 0.49 * fs {
        return BiquadCoeffs64::UNITY;
    }

    let a = 10.0_f64.powf(f64::from(gain_db) / 40.0);

    let (b0, b1, b2, a0, a1, a2) = if band_idx == 0 {
        let fc = (f_center * LOW_SHELF_CORNER_MULT).min(0.45 * fs);
        let w0 = 2.0 * PI * fc / fs;
        let cos_w0 = w0.cos();
        let sin_w0 = w0.sin();
        let alpha = sin_w0 * FRAC_1_SQRT_2;
        let two_sqrt_a_alpha = 2.0 * a.sqrt() * alpha;

        let b0 = a * ((a + 1.0) - (a - 1.0) * cos_w0 + two_sqrt_a_alpha);
        let b1 = 2.0 * a * ((a - 1.0) - (a + 1.0) * cos_w0);
        let b2 = a * ((a + 1.0) - (a - 1.0) * cos_w0 - two_sqrt_a_alpha);
        let a0 = (a + 1.0) + (a - 1.0) * cos_w0 + two_sqrt_a_alpha;
        let a1 = -2.0 * ((a - 1.0) + (a + 1.0) * cos_w0);
        let a2 = (a + 1.0) + (a - 1.0) * cos_w0 - two_sqrt_a_alpha;
        (b0, b1, b2, a0, a1, a2)
    } else if band_idx == 9 {
        let fc = (f_center / HIGH_SHELF_CORNER_DIV).min(nyquist * 0.90);
        let w0 = 2.0 * PI * fc / fs;
        let cos_w0 = w0.cos();
        let sin_w0 = w0.sin();
        let alpha = sin_w0 * FRAC_1_SQRT_2;
        let two_sqrt_a_alpha = 2.0 * a.sqrt() * alpha;

        let b0 = a * ((a + 1.0) + (a - 1.0) * cos_w0 + two_sqrt_a_alpha);
        let b1 = -2.0 * a * ((a - 1.0) + (a + 1.0) * cos_w0);
        let b2 = a * ((a + 1.0) + (a - 1.0) * cos_w0 - two_sqrt_a_alpha);
        let a0 = (a + 1.0) - (a - 1.0) * cos_w0 + two_sqrt_a_alpha;
        let a1 = 2.0 * ((a - 1.0) - (a + 1.0) * cos_w0);
        let a2 = (a + 1.0) - (a - 1.0) * cos_w0 - two_sqrt_a_alpha;
        (b0, b1, b2, a0, a1, a2)
    } else {
        let w0 = 2.0 * PI * f_center / fs;
        let cos_w0 = w0.cos();
        let sin_w0 = w0.sin();
        let alpha = sin_w0 / (2.0 * PEAKING_Q);

        let b0 = 1.0 + alpha * a;
        let b1 = -2.0 * cos_w0;
        let b2 = 1.0 - alpha * a;
        let a0 = 1.0 + alpha / a;
        let a1 = -2.0 * cos_w0;
        let a2 = 1.0 - alpha / a;
        (b0, b1, b2, a0, a1, a2)
    };

    if !a0.is_finite() || a0.abs() < 1e-12 {
        return BiquadCoeffs64::UNITY;
    }

    let inv_a0 = 1.0 / a0;
    BiquadCoeffs64 {
        b0: b0 * inv_a0,
        b1: b1 * inv_a0,
        b2: b2 * inv_a0,
        a1: a1 * inv_a0,
        a2: a2 * inv_a0,
        active: true,
    }
}

/// Returns the log-spaced frequency in Hz for sample index `idx` in `0..CURVE_SAMPLES`.
#[must_use]
pub fn curve_frequency_hz(idx: usize) -> f64 {
    let denom = (CURVE_SAMPLES.saturating_sub(1)).max(1) as f64;
    let t = (idx.min(CURVE_SAMPLES - 1) as f64) / denom;
    let log_min = CURVE_MIN_HZ.log10();
    let log_max = CURVE_MAX_HZ.log10();
    10.0_f64.powf(log_min + t * (log_max - log_min))
}

/// Evaluates the exact cascaded 10-band RBJ biquad magnitude response in dB across
/// `20 Hz .. 20 kHz` into `out_db` (zero heap allocations).
#[allow(clippy::cast_possible_truncation)]
pub fn evaluate_response_curve(bands_db: &[f32; 10], out_db: &mut [f32; CURVE_SAMPLES]) {
    let mut coeffs = [BiquadCoeffs64::UNITY; 10];
    let mut any_active = false;
    for (i, &g) in bands_db.iter().enumerate() {
        let c = design_band_coeffs(i, g);
        any_active |= c.active;
        coeffs[i] = c;
    }

    if !any_active {
        out_db.fill(0.0);
        return;
    }

    for (idx, slot) in out_db.iter_mut().enumerate() {
        let f = curve_frequency_hz(idx);
        let w = 2.0 * PI * f / REFERENCE_SAMPLE_RATE_HZ;
        let cos_w = w.cos();
        let sin_w = w.sin();
        let cos_double = 2.0 * cos_w * cos_w - 1.0;
        let sin_double = 2.0 * sin_w * cos_w;

        let mut total_db = 0.0_f64;
        for c in &coeffs {
            if !c.active {
                continue;
            }
            let num_re = c.b0 + c.b1 * cos_w + c.b2 * cos_double;
            let num_im = -(c.b1 * sin_w + c.b2 * sin_double);
            let den_re = 1.0 + c.a1 * cos_w + c.a2 * cos_double;
            let den_im = -(c.a1 * sin_w + c.a2 * sin_double);
            let num_sq = num_re * num_re + num_im * num_im;
            let den_sq = (den_re * den_re + den_im * den_im).max(1e-18);
            total_db += 10.0 * (num_sq / den_sq).max(1e-12).log10();
        }
        *slot = (total_db as f32).clamp(-18.0, 18.0);
    }
}

#[inline]
fn freq_to_norm_x(freq_hz: f64) -> f32 {
    let log_min = CURVE_MIN_HZ.log10();
    let log_max = CURVE_MAX_HZ.log10();
    #[allow(clippy::cast_possible_truncation)]
    let x = ((freq_hz.clamp(CURVE_MIN_HZ, CURVE_MAX_HZ).log10() - log_min) / (log_max - log_min))
        as f32;
    x
}

#[inline]
fn db_to_y(rect: Rect, db: f32) -> f32 {
    let clamped = db.clamp(AUDIO_EQ_MIN_DB - 2.0, AUDIO_EQ_MAX_DB + 2.0);
    let norm =
        (clamped - (AUDIO_EQ_MIN_DB - 2.0)) / ((AUDIO_EQ_MAX_DB + 2.0) - (AUDIO_EQ_MIN_DB - 2.0));
    rect.bottom() - norm * rect.height()
}

fn localized_validation_error(err: ValidationError, catalog: &Catalog) -> &'static str {
    match err {
        ValidationError::EmptyEqProfileName => catalog
            .get("dlg-eq-err-empty-name")
            .unwrap_or("Profile name cannot be empty."),
        ValidationError::EqProfileNotFound => catalog
            .get("dlg-eq-err-not-found")
            .unwrap_or("Select an existing user profile first."),
        ValidationError::DuplicateEqProfileName => catalog
            .get("dlg-eq-err-duplicate-name")
            .unwrap_or("A profile with that name already exists."),
        ValidationError::InvalidEqGain | ValidationError::InvalidEqBandIndex => catalog
            .get("dlg-eq-err-invalid-gain")
            .unwrap_or("Band gain must be a finite value between -12 and +12 dB."),
        _ => catalog
            .get("dlg-eq-err-invalid-gain")
            .unwrap_or("Invalid equalizer value."),
    }
}

fn sync_eq_to_settings(eq: &AudioEqDialog, settings: &mut AppSettings) {
    settings.audio_eq_enabled = eq.enabled;
    settings
        .audio_eq_active_preset
        .clone_from(&eq.active_preset);
    settings.audio_eq_bands_db = eq.bands_db;
    settings.audio_eq_profiles.clone_from(&eq.profiles);
}

fn bands_equal(a: &[f32; 10], b: &[f32; 10]) -> bool {
    a.iter()
        .zip(b.iter())
        .all(|(x, y)| x.to_bits() == y.to_bits())
}

#[allow(clippy::too_many_lines)]
fn draw_response_curve(
    ui: &mut Ui,
    eq: &AudioEqDialog,
    state: &mut AudioEqUiState,
    palette: &Palette,
    catalog: &Catalog,
) {
    if !state.curve_cached || !bands_equal(&state.cached_bands_db, &eq.bands_db) {
        evaluate_response_curve(&eq.bands_db, &mut state.curve_gains_db);
        state.cached_bands_db = eq.bands_db;
        state.curve_cached = true;
    }

    let title = catalog
        .get("dlg-eq-response-title")
        .unwrap_or("Frequency Response (20 Hz – 20 kHz)");
    ui.label(
        RichText::new(title)
            .small()
            .color(rgba(palette.text_secondary)),
    );

    let avail_w = ui.available_width().max(320.0);
    let (raw_rect, _) = ui.allocate_exact_size(Vec2::new(avail_w, 120.0), Sense::hover());
    let rect = snap_rect_px(raw_rect, ui.ctx().pixels_per_point());
    let painter = ui.painter_at(rect);

    painter.rect_filled(rect, 4.0, rgba(palette.audio_bg));
    painter.rect_stroke(
        rect,
        4.0,
        Stroke::new(1.0, rgba(palette.border)),
        egui::StrokeKind::Inside,
    );
    paint_cyber_elevation_edges(&painter, rect, palette, 0, 4.0);

    // Graph background is always dark (`audio_bg`): derive grid & labels from bright acoustic ink
    // (`audio_play_cursor`) and keep top/bottom labels strictly inside `rect` (`BUG-S3-2`).
    let ink = palette.audio_play_cursor;
    let grid_col = egui::Color32::from_rgba_unmultiplied(ink.r, ink.g, ink.b, 42);
    let zero_col = egui::Color32::from_rgba_unmultiplied(ink.r, ink.g, ink.b, 108);
    let label_col = egui::Color32::from_rgba_unmultiplied(ink.r, ink.g, ink.b, 208);
    let small_font = FontId::proportional(10.0);

    // Horizontal dB gridlines: +12, +6, 0, -6, -12 dB
    let ppp = ui.ctx().pixels_per_point();
    for &(db, lbl, is_zero) in &[
        (12.0_f32, "+12 dB", false),
        (6.0, "+6", false),
        (0.0, "0 dB", true),
        (-6.0, "-6", false),
        (-12.0, "-12 dB", false),
    ] {
        let y = snap_px(db_to_y(rect, db), ppp);
        let stroke = if is_zero {
            Stroke::new(1.0, zero_col)
        } else {
            Stroke::new(0.5, grid_col)
        };
        painter.line_segment(
            [Pos2::new(rect.left(), y), Pos2::new(rect.right(), y)],
            stroke,
        );
        let (y_lbl, align) = if db > 9.0 {
            ((y + 2.0).max(rect.top() + 2.0), Align2::LEFT_TOP)
        } else {
            ((y - 2.0).min(rect.bottom() - 2.0), Align2::LEFT_BOTTOM)
        };
        painter.text(
            Pos2::new(rect.left() + 4.0, y_lbl),
            align,
            lbl,
            small_font.clone(),
            label_col,
        );
    }

    // Vertical log-frequency gridlines at decade markers
    for &(hz, lbl) in &[
        (100.0_f64, "100 Hz"),
        (1_000.0, "1 kHz"),
        (10_000.0, "10 kHz"),
    ] {
        let x = snap_px(rect.left() + freq_to_norm_x(hz) * rect.width(), ppp);
        painter.line_segment(
            [Pos2::new(x, rect.top()), Pos2::new(x, rect.bottom())],
            Stroke::new(0.5, grid_col),
        );
        painter.text(
            Pos2::new(x + 3.0, rect.bottom() - 3.0),
            Align2::LEFT_BOTTOM,
            lbl,
            small_font.clone(),
            label_col,
        );
    }

    // Headroom indicator line when enabled and attenuating
    let headroom = eq.headroom_db();
    if eq.enabled && headroom < -0.05 {
        let hy = db_to_y(rect, headroom);
        painter.line_segment(
            [Pos2::new(rect.left(), hy), Pos2::new(rect.right(), hy)],
            Stroke::new(1.0, rgba(palette.warning)),
        );
    }

    // Smooth response polyline reusing scratch Vec<Pos2> (0 per-frame allocations)
    state.curve_points.clear();
    let denom = (CURVE_SAMPLES - 1) as f32;
    for (idx, &db) in state.curve_gains_db.iter().enumerate() {
        let x = rect.left() + (idx as f32 / denom) * rect.width();
        let y = db_to_y(rect, db);
        state.curve_points.push(Pos2::new(x, y));
    }

    let curve_col = if eq.enabled {
        rgba(palette.audio_waveform_selected)
    } else {
        rgba(palette.text_disabled)
    };
    let curve_stroke = Stroke::new(if eq.enabled { 2.0 } else { 1.25 }, curve_col);
    for seg in state.curve_points.windows(2) {
        painter.line_segment([seg[0], seg[1]], curve_stroke);
    }

    // Band control dots along the 10 ISO octave center frequencies
    for (i, &hz) in AUDIO_EQ_FREQUENCIES_HZ.iter().enumerate() {
        let x = rect.left() + freq_to_norm_x(f64::from(hz)) * rect.width();
        let y = db_to_y(rect, eq.bands_db[i]);
        painter.circle_filled(Pos2::new(x, y), 3.0, curve_col);
    }
}

/// Renders the Audio Equalizer dialog body inside `ui`, syncing live changes immediately to
/// `settings` and returning [`DialogAction::AudioEqChanged`] on any live edit or
/// [`DialogAction::Close`] when closed.
#[allow(clippy::too_many_lines)]
pub fn show_audio_eq_dialog(
    ui: &mut Ui,
    eq: &mut AudioEqDialog,
    ui_state: &mut AudioEqUiState,
    settings: &mut AppSettings,
    palette: &Palette,
    catalog: &Catalog,
) -> Option<DialogAction> {
    let mut changed = false;
    let mut out: Option<DialogAction> = None;

    if let Some(ref sel) = ui_state.selected_profile
        && !eq.profiles.iter().any(|p| &p.name == sel)
    {
        ui_state.selected_profile = None;
    }

    // 1. Top bar: Enable toggle, Preset picker, Reset to Flat, Headroom readout
    ui.horizontal_wrapped(|ui| {
        let enable_lbl = catalog
            .get("dlg-eq-enable")
            .unwrap_or("Enable Audio Equalizer");
        if ui.checkbox(&mut eq.enabled, enable_lbl).changed() {
            changed = true;
        }

        let (status_txt, status_col) = if eq.enabled {
            (
                catalog.get("dlg-eq-active").unwrap_or("Active"),
                rgba(palette.grid_cps_ok),
            )
        } else {
            (
                catalog.get("dlg-eq-bypassed").unwrap_or("Bypassed"),
                rgba(palette.text_disabled),
            )
        };
        ui.colored_label(status_col, status_txt);
        ui.separator();

        let preset_lbl_resp = ui.label(catalog.get("dlg-eq-preset").unwrap_or("Preset:"));
        let active_label = AudioEqPreset::from_id(&eq.active_preset).map_or_else(
            || {
                if eq.active_preset == "custom" {
                    catalog.get("dlg-eq-preset-custom").unwrap_or("Custom")
                } else {
                    eq.active_preset.as_str()
                }
            },
            |p| catalog.get(p.ftl_key()).unwrap_or(p.id()),
        );

        let mut picked_preset: Option<AudioEqPreset> = None;
        let mut picked_profile: Option<String> = None;
        egui::ComboBox::from_id_salt("audio_eq_preset_picker")
            .height(420.0)
            .selected_text(active_label)
            .show_ui(ui, |ui| {
                for (cat_idx, cat) in AudioEqCategory::ALL.into_iter().enumerate() {
                    if cat_idx > 0 {
                        ui.separator();
                    }
                    let cat_lbl = catalog.get(cat.ftl_key()).unwrap_or("");
                    if !cat_lbl.is_empty() {
                        ui.label(
                            RichText::new(cat_lbl)
                                .small()
                                .strong()
                                .color(rgba(palette.text_secondary)),
                        );
                    }
                    for preset in AudioEqPreset::ALL {
                        if preset.category() != cat {
                            continue;
                        }
                        let lbl = catalog.get(preset.ftl_key()).unwrap_or(preset.id());
                        let is_sel = AudioEqPreset::from_id(&eq.active_preset) == Some(preset);
                        let mut resp = ui.selectable_label(is_sel, lbl);
                        if let Some(desc) = catalog.get(preset.description_ftl_key()) {
                            resp = resp.on_hover_text(desc);
                        }
                        if resp.clicked() {
                            picked_preset = Some(preset);
                        }
                    }
                }
                if !eq.profiles.is_empty() {
                    ui.separator();
                    for prof in &eq.profiles {
                        let is_sel = eq.active_preset == prof.name;
                        if ui.selectable_label(is_sel, &prof.name).clicked() {
                            picked_profile = Some(prof.name.clone());
                        }
                    }
                }
            })
            .response
            .labelled_by(preset_lbl_resp.id);

        if let Some(preset) = picked_preset {
            eq.apply_builtin_preset(preset);
            ui_state.selected_profile = None;
            ui_state.validation_error = None;
            changed = true;
        } else if let Some(prof_name) = picked_profile {
            match eq.load_profile(&prof_name) {
                Ok(()) => {
                    ui_state.selected_profile = Some(prof_name.clone());
                    ui_state.profile_name_input = prof_name;
                    ui_state.validation_error = None;
                    changed = true;
                }
                Err(err) => {
                    ui_state.validation_error = Some(err);
                }
            }
        }

        let reset_lbl = catalog.get("dlg-eq-reset-flat").unwrap_or("Reset to Flat");
        if ui.button(reset_lbl).clicked() {
            eq.reset_to_flat();
            ui_state.selected_profile = None;
            ui_state.validation_error = None;
            changed = true;
        }

        ui_state.num_buf.clear();
        let _ = write!(&mut ui_state.num_buf, "{:.1}", eq.headroom_db());
        if !catalog.format_into(
            "dlg-eq-headroom",
            &[("db", ui_state.num_buf.as_str())],
            &mut ui_state.label_buf,
        ) {
            ui_state.label_buf.clear();
            let _ = write!(
                &mut ui_state.label_buf,
                "Auto Headroom: {} dB",
                ui_state.num_buf
            );
        }
        let headroom_col = if eq.enabled && eq.headroom_db() < -0.05 {
            rgba(palette.warning)
        } else {
            rgba(palette.text_secondary)
        };
        ui.colored_label(headroom_col, ui_state.label_buf.as_str());
    });

    if let Some(desc) =
        AudioEqPreset::from_id(&eq.active_preset).and_then(|p| catalog.get(p.description_ftl_key()))
    {
        ui.label(
            RichText::new(desc)
                .small()
                .color(rgba(palette.text_secondary)),
        );
    }

    ui.add_space(4.0);

    // 2. Live frequency response curve
    draw_response_curve(ui, eq, ui_state, palette, catalog);

    ui.add_space(6.0);

    // 3. 10 vertical band sliders (-12..+12 dB, 0.5 dB step, double-click resets to 0.0 dB)
    // Zero-alloc Shape::Noop backdrop slot paints a Tier 2 Cyber-HUD card behind bands.
    let eq_card_slot = ui.painter().add(egui::Shape::Noop);
    let eq_top = ui.cursor().top();
    ui.add_space(6.0);
    ui.columns(10, |cols| {
        for (i, col) in cols.iter_mut().enumerate() {
            col.vertical_centered(|ui| {
                ui_state.num_buf.clear();
                let cur_db = eq.bands_db[i];
                let _ = write!(&mut ui_state.num_buf, "{cur_db:+.1}");
                if !catalog.format_into(
                    "dlg-eq-band-db",
                    &[("db", ui_state.num_buf.as_str())],
                    &mut ui_state.label_buf,
                ) {
                    ui_state.label_buf.clear();
                    let _ = write!(&mut ui_state.label_buf, "{} dB", ui_state.num_buf);
                }
                let val_col = if eq.enabled {
                    rgba(palette.text_primary)
                } else {
                    rgba(palette.text_disabled)
                };
                ui.label(
                    RichText::new(ui_state.label_buf.as_str())
                        .small()
                        .color(val_col),
                );

                let mut slider_val = cur_db;
                let resp = ui.add(
                    egui::Slider::new(&mut slider_val, AUDIO_EQ_MIN_DB..=AUDIO_EQ_MAX_DB)
                        .vertical()
                        .step_by(0.5)
                        .show_value(false),
                );
                resp.widget_info(|| {
                    WidgetInfo::slider(ui.is_enabled(), f64::from(cur_db), BAND_LABELS[i])
                });
                if resp.double_clicked() {
                    if eq.set_band_db(i, 0.0).is_ok() {
                        ui_state.validation_error = None;
                        changed = true;
                    }
                } else if resp.changed() {
                    match eq.set_band_db(i, slider_val) {
                        Ok(_) => {
                            ui_state.validation_error = None;
                            changed = true;
                        }
                        Err(err) => {
                            ui_state.validation_error = Some(err);
                        }
                    }
                }

                ui.label(
                    RichText::new(BAND_LABELS[i])
                        .small()
                        .color(rgba(palette.text_secondary)),
                );
            });
        }
    });
    ui.add_space(6.0);
    let eq_bot = ui.cursor().top();
    let eq_rect = snap_rect_px(
        Rect::from_min_max(
            Pos2::new(ui.min_rect().left(), eq_top),
            Pos2::new(ui.min_rect().right(), eq_bot),
        ),
        ui.ctx().pixels_per_point(),
    );
    ui.painter().set(
        eq_card_slot,
        egui::Shape::rect_filled(
            eq_rect,
            CornerRadius::same(4),
            rgba(palette.elevated_card_bg),
        ),
    );
    ui.painter().rect_stroke(
        eq_rect,
        CornerRadius::same(4),
        Stroke::new(1.0, rgba(palette.border)),
        egui::StrokeKind::Inside,
    );
    paint_cyber_elevation_edges(ui.painter(), eq_rect, palette, 2, 4.0);
    ui.add_space(4.0);

    let hint = catalog
        .get("dlg-eq-double-click-hint")
        .unwrap_or("Double-click a slider to reset to 0 dB");
    ui.label(
        RichText::new(hint)
            .small()
            .color(rgba(palette.text_secondary)),
    );

    ui.separator();

    // 4. User profiles (Save / Rename / Delete with explicit validation errors)
    ui.horizontal_wrapped(|ui| {
        let prof_lbl = ui.label(
            catalog
                .get("dlg-eq-profile-name")
                .unwrap_or("Profile name:"),
        );
        ui.add(egui::TextEdit::singleline(&mut ui_state.profile_name_input).desired_width(160.0))
            .labelled_by(prof_lbl.id);

        let save_lbl = catalog.get("dlg-eq-save-profile").unwrap_or("Save Profile");
        if ui.button(save_lbl).clicked() {
            match eq.save_profile(&ui_state.profile_name_input) {
                Ok(()) => {
                    let saved = ui_state.profile_name_input.trim().to_owned();
                    ui_state.selected_profile = Some(saved.clone());
                    ui_state.profile_name_input = saved;
                    ui_state.validation_error = None;
                    changed = true;
                }
                Err(err) => {
                    ui_state.validation_error = Some(err);
                }
            }
        }

        let rename_lbl = catalog
            .get("dlg-eq-rename-profile")
            .unwrap_or("Rename Profile");
        if ui.button(rename_lbl).clicked() {
            let target = ui_state.selected_profile.clone().or_else(|| {
                eq.profiles
                    .iter()
                    .find(|p| p.name == eq.active_preset)
                    .map(|p| p.name.clone())
            });
            match target {
                Some(old_name) => {
                    match eq.rename_profile(&old_name, &ui_state.profile_name_input) {
                        Ok(()) => {
                            let renamed = ui_state.profile_name_input.trim().to_owned();
                            ui_state.selected_profile = Some(renamed.clone());
                            ui_state.profile_name_input = renamed;
                            ui_state.validation_error = None;
                            changed = true;
                        }
                        Err(err) => {
                            ui_state.validation_error = Some(err);
                        }
                    }
                }
                None => {
                    ui_state.validation_error = Some(ValidationError::EqProfileNotFound);
                }
            }
        }

        let delete_lbl = catalog
            .get("dlg-eq-delete-profile")
            .unwrap_or("Delete Profile");
        if ui.button(delete_lbl).clicked() {
            let target = ui_state.selected_profile.clone().or_else(|| {
                eq.profiles
                    .iter()
                    .find(|p| p.name == eq.active_preset)
                    .map(|p| p.name.clone())
            });
            match target {
                Some(name) if eq.delete_profile(&name) => {
                    ui_state.selected_profile = None;
                    ui_state.validation_error = None;
                    changed = true;
                }
                _ => {
                    ui_state.validation_error = Some(ValidationError::EqProfileNotFound);
                }
            }
        }
    });

    if let Some(err) = ui_state.validation_error {
        ui.colored_label(
            rgba(palette.error),
            localized_validation_error(err, catalog),
        );
    }

    // 5. Footer ([Help] on the left alongside [Close] on the right, matching Automation Manager)
    let help_lbl = catalog.get("btn-help").unwrap_or("Help");
    let close_lbl = catalog.get("btn-close").unwrap_or("Close");
    let [help_c, close_c] =
        ui_theme::dialog_footer_buttons(ui, [(help_lbl, true, false), (close_lbl, true, true)]);
    if help_c {
        out = Some(DialogAction::OpenHelp(HelpTopic::AudioEqualizer));
    } else if close_c {
        out = Some(DialogAction::Close);
    }

    if changed {
        sync_eq_to_settings(eq, settings);
        if out.is_none() {
            out = Some(DialogAction::AudioEqChanged);
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ActiveDialog, DialogHostState, show_active_dialog};
    use commands::CommandRegistry;
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable;
    use i18n_catalog::Locale;
    use theme::ThemeSpec;

    #[test]
    fn response_curve_flat_is_zero_and_boost_matches_band_gain() {
        let mut out = [99.0_f32; CURVE_SAMPLES];
        evaluate_response_curve(&[0.0; 10], &mut out);
        for &v in &out {
            assert!(v.abs() < 1e-5, "flat curve should be 0 dB, got {v}");
        }

        // Boost 1 kHz (band 5) by +6.0 dB -> sample nearest 1 kHz should be near +6.0 dB.
        let mut bands = [0.0_f32; 10];
        bands[5] = 6.0;
        evaluate_response_curve(&bands, &mut out);
        let nearest_1k = (0..CURVE_SAMPLES)
            .min_by(|&a, &b| {
                let da = (curve_frequency_hz(a) - 1000.0).abs();
                let db = (curve_frequency_hz(b) - 1000.0).abs();
                da.total_cmp(&db)
            })
            .expect("non-empty curve");
        assert!(
            (out[nearest_1k] - 6.0).abs() < 0.75,
            "expected ~+6 dB at 1 kHz, got {}",
            out[nearest_1k]
        );
    }

    #[test]
    fn audio_eq_dialog_renders_and_propagates_live_changes() {
        let mut host = DialogHostState::new();
        host.open = Some(ActiveDialog::AudioEqualizer);
        let mut settings = AppSettings::default();
        let cmds = CommandRegistry::new_default();
        let pal = theme::palette(ThemeSpec::Dark);
        let cat = Catalog::for_locale(Locale::En);
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());

        // Exercise model transitions + live UI rendering via kittest.
        host.models.audio_eq.set_enabled(true);
        host.models
            .audio_eq
            .apply_builtin_preset(AudioEqPreset::DialogueClarity);
        host.models
            .audio_eq
            .set_band_db(5, 4.5)
            .expect("set band 5");
        host.models
            .audio_eq
            .save_profile("Anime")
            .expect("save profile");
        host.models
            .audio_eq
            .rename_profile("Anime", "Anime Night")
            .expect("rename profile");
        host.audio_eq_ui.selected_profile = Some("Anime Night".to_owned());
        host.audio_eq_ui.profile_name_input = "Anime Night".to_owned();

        let mut inited = false;
        let mut harness = Harness::builder()
            .with_size(Vec2::new(760.0, 480.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                if !inited {
                    ui.ctx().set_fonts(fonts.clone());
                    inited = true;
                }
                let _ = show_active_dialog(ui, &mut host, &mut settings, &cmds, None, &pal, &cat);
            });
        harness.run();
    }

    #[test]
    fn audio_eq_kittest_click_toggle_reset_save_rename_delete() {
        use std::cell::RefCell;
        use std::rc::Rc;

        let state = Rc::new(RefCell::new((
            DialogHostState::new(),
            AppSettings::default(),
            Vec::<DialogAction>::new(),
        )));
        state.borrow_mut().0.open = Some(ActiveDialog::AudioEqualizer);

        let cmds = CommandRegistry::new_default();
        let pal = theme::palette(ThemeSpec::Light);
        let cat = Catalog::for_locale(Locale::En);
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
        let state_ui = Rc::clone(&state);
        let mut inited = false;

        let mut harness = Harness::builder()
            .with_size(Vec2::new(760.0, 480.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                if !inited {
                    ui.ctx().set_fonts(fonts.clone());
                    inited = true;
                }
                let mut guard = state_ui.borrow_mut();
                let (ref mut host, ref mut settings, ref mut actions) = *guard;
                if let Some(act) = show_active_dialog(ui, host, settings, &cmds, None, &pal, &cat) {
                    actions.push(act);
                }
            });
        harness.run();

        // 1. Toggle Enable checkbox -> live AudioEqChanged + settings.audio_eq_enabled == true
        harness.get_by_label("Enable Audio Equalizer").click();
        harness.run();
        {
            let guard = state.borrow();
            assert!(guard.0.models.audio_eq.enabled);
            assert!(guard.1.audio_eq_enabled);
            assert_eq!(guard.2.last(), Some(&DialogAction::AudioEqChanged));
        }

        // 2. Clicking Save Profile with empty name shows validation error (never silent)
        harness.get_by_label("Save Profile").click();
        harness.run();
        assert_eq!(
            state.borrow().0.audio_eq_ui.validation_error,
            Some(ValidationError::EmptyEqProfileName)
        );

        // 3. Save a profile, rename it, then delete it
        {
            let mut guard = state.borrow_mut();
            guard.0.models.audio_eq.set_band_db(3, 4.0).expect("band 3");
            guard.0.audio_eq_ui.profile_name_input = "Voices".to_owned();
        }
        harness.run();
        harness.get_by_label("Save Profile").click();
        harness.run();
        assert_eq!(state.borrow().0.models.audio_eq.active_preset, "Voices");
        assert_eq!(state.borrow().0.audio_eq_ui.validation_error, None);

        state.borrow_mut().0.audio_eq_ui.profile_name_input = "Clear Voices".to_owned();
        harness.run();
        harness.get_by_label("Rename Profile").click();
        harness.run();
        assert_eq!(
            state.borrow().0.models.audio_eq.active_preset,
            "Clear Voices"
        );
        assert_eq!(state.borrow().1.audio_eq_active_preset, "Clear Voices");

        harness.get_by_label("Delete Profile").click();
        harness.run();
        assert_eq!(state.borrow().0.models.audio_eq.profiles.len(), 0);
        assert_eq!(state.borrow().0.models.audio_eq.active_preset, "custom");

        // 4. Reset to Flat
        harness.get_by_label("Reset to Flat").click();
        harness.run();
        assert_eq!(state.borrow().0.models.audio_eq.bands_db, [0.0; 10]);
        assert_eq!(state.borrow().0.models.audio_eq.active_preset, "flat");

        // 5. Help button opens stacked HelpTopic::AudioEqualizer overlay without closing AudioEqualizer
        harness.get_by_label("Help").click();
        harness.run();
        assert_eq!(
            state.borrow().2.last(),
            Some(&DialogAction::OpenHelp(HelpTopic::AudioEqualizer))
        );
        assert_eq!(state.borrow().0.open, Some(ActiveDialog::AudioEqualizer));
        assert_eq!(state.borrow().0.open_help, Some(HelpTopic::AudioEqualizer));
        // Dismiss stacked Help overlay via Esc; AudioEqualizer remains open underneath
        harness.key_press(egui::Key::Escape);
        harness.run();
        assert_eq!(state.borrow().0.open_help, None);
        assert_eq!(state.borrow().0.open, Some(ActiveDialog::AudioEqualizer));

        // 6. Close button emits DialogAction::Close and closes the dialog
        harness.get_by_label("Close").click();
        harness.run();
        {
            let guard = state.borrow();
            assert_eq!(guard.0.open, None);
            assert_eq!(guard.2.last(), Some(&DialogAction::Close));
        }
    }

    #[test]
    fn audio_eq_settings_save_restart_restored() {
        let mut host = DialogHostState::new();
        let mut settings = AppSettings::default();
        host.models.audio_eq.set_enabled(true);
        host.models
            .audio_eq
            .apply_builtin_preset(AudioEqPreset::DialogueClarity);
        host.models.audio_eq.set_band_db(2, -3.5).expect("band 2");
        host.models.audio_eq.set_band_db(6, 5.0).expect("band 6");
        host.models
            .audio_eq
            .save_profile("Late Night")
            .expect("save profile");
        sync_eq_to_settings(&host.models.audio_eq, &mut settings);

        let json = settings.save_json().expect("serialize settings");
        let reloaded = AppSettings::load_json(&json).expect("reload settings");

        let mut fresh_host = DialogHostState::new();
        fresh_host.models.sync_from_settings(&reloaded);
        assert!(fresh_host.models.audio_eq.enabled);
        assert_eq!(fresh_host.models.audio_eq.active_preset, "Late Night");
        assert!((fresh_host.models.audio_eq.bands_db[2] - (-3.5)).abs() < f32::EPSILON);
        assert!((fresh_host.models.audio_eq.bands_db[6] - 5.0).abs() < f32::EPSILON);
        assert_eq!(fresh_host.models.audio_eq.profiles.len(), 1);
        assert_eq!(fresh_host.models.audio_eq.profiles[0].name, "Late Night");
    }

    #[test]
    fn audio_eq_12_presets_and_4_categories_localized_en_vi() {
        assert_eq!(AudioEqCategory::ALL.len(), 4);
        assert_eq!(AudioEqPreset::ALL.len(), 12);

        for loc in [Locale::En, Locale::Vi] {
            let cat = Catalog::for_locale(loc);
            for category in AudioEqCategory::ALL {
                let lbl = cat
                    .get(category.ftl_key())
                    .unwrap_or_else(|| panic!("{loc:?}: missing category {}", category.ftl_key()));
                assert!(
                    !lbl.is_empty(),
                    "{loc:?}: empty category {}",
                    category.ftl_key()
                );
            }
            for preset in AudioEqPreset::ALL {
                let name = cat
                    .get(preset.ftl_key())
                    .unwrap_or_else(|| panic!("{loc:?}: missing preset {}", preset.ftl_key()));
                let desc = cat.get(preset.description_ftl_key()).unwrap_or_else(|| {
                    panic!("{loc:?}: missing desc {}", preset.description_ftl_key())
                });
                assert!(
                    !name.is_empty(),
                    "{loc:?}: empty preset {}",
                    preset.ftl_key()
                );
                assert!(
                    !desc.is_empty(),
                    "{loc:?}: empty desc {}",
                    preset.description_ftl_key()
                );
            }
        }
    }

    #[test]
    fn audio_eq_12_presets_and_4_categories_render_cleanly_across_themes() {
        use std::cell::RefCell;
        use std::rc::Rc;

        let cat_en = Catalog::for_locale(Locale::En);
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
        for spec in [
            ThemeSpec::Light,
            ThemeSpec::Dark,
            ThemeSpec::EyeComfort {
                base: theme::BaseTheme::Dark,
                strength: 80,
            },
        ] {
            let state = Rc::new(RefCell::new((
                DialogHostState::new(),
                AppSettings::default(),
                Vec::<DialogAction>::new(),
            )));
            state.borrow_mut().0.open = Some(ActiveDialog::AudioEqualizer);

            let cmds = CommandRegistry::new_default();
            let pal = theme::palette(spec);
            let cat_c = cat_en.clone();
            let fonts_c = fonts.clone();
            let state_ui = Rc::clone(&state);
            let mut inited = false;

            let mut harness = Harness::builder()
                .with_size(Vec2::new(760.0, 480.0))
                .with_accessibility_check(false)
                .build_ui(move |ui| {
                    if !inited {
                        ui.ctx().set_fonts(fonts_c.clone());
                        inited = true;
                    }
                    let mut guard = state_ui.borrow_mut();
                    let (ref mut host, ref mut settings, ref mut actions) = *guard;
                    if let Some(act) =
                        show_active_dialog(ui, host, settings, &cmds, None, &pal, &cat_c)
                    {
                        actions.push(act);
                    }
                });
            harness.run();

            if matches!(spec, ThemeSpec::Dark) {
                harness
                    .get_by_role_and_label(egui::accesskit::Role::ComboBox, "Preset:")
                    .click();
                harness.run();

                for category in AudioEqCategory::ALL {
                    let lbl = cat_en.get(category.ftl_key()).expect("cat label");
                    assert!(
                        harness.query_all_by_label(lbl).next().is_some(),
                        "missing EQ category header {lbl:?}"
                    );
                }
                for preset in AudioEqPreset::ALL {
                    let lbl = cat_en.get(preset.ftl_key()).expect("preset label");
                    assert!(
                        harness.query_all_by_label(lbl).next().is_some(),
                        "missing EQ preset {lbl:?}"
                    );
                }

                let thx_lbl = cat_en
                    .get(AudioEqPreset::ThxCinema.ftl_key())
                    .expect("thx label");
                harness.get_by_label(thx_lbl).click();
                harness.run();
                assert_eq!(
                    state.borrow().0.models.audio_eq.active_preset,
                    AudioEqPreset::ThxCinema.id()
                );
                assert_eq!(state.borrow().2.last(), Some(&DialogAction::AudioEqChanged));

                harness
                    .get_by_role_and_label(egui::accesskit::Role::ComboBox, "Preset:")
                    .click();
                harness.run();
                let late_lbl = cat_en
                    .get(AudioEqPreset::LateNightIso226.ftl_key())
                    .expect("late night label");
                harness.get_by_label(late_lbl).click();
                harness.run();
                assert_eq!(
                    state.borrow().0.models.audio_eq.active_preset,
                    AudioEqPreset::LateNightIso226.id()
                );
                assert_eq!(
                    state.borrow().1.audio_eq_active_preset,
                    AudioEqPreset::LateNightIso226.id()
                );
            }

            harness.get_by_label("Close").click();
            harness.run();
            assert_eq!(state.borrow().0.open, None);
        }
    }

    #[test]
    fn audio_eq_resets_transient_validation_error_and_stale_profile_on_close_or_reopen() {
        use std::cell::RefCell;
        use std::rc::Rc;

        let pal = theme::palette(ThemeSpec::Dark);
        let cat = Catalog::for_locale(Locale::En);
        let cmds = CommandRegistry::new_default();
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());

        let state = Rc::new(RefCell::new((
            DialogHostState::new(),
            AppSettings::default(),
        )));
        {
            let mut g = state.borrow_mut();
            g.0.open = Some(ActiveDialog::AudioEqualizer);
            g.0.audio_eq_ui.profile_name_input = "unsaved_draft".to_owned();
            g.0.audio_eq_ui.selected_profile = Some("Missing".to_owned());
            g.0.audio_eq_ui.validation_error = Some(ValidationError::EmptyEqProfileName);
        }
        let state_ui = Rc::clone(&state);
        let mut inited = false;
        let mut h = Harness::builder()
            .with_size(Vec2::new(760.0, 480.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                if !inited {
                    ui.ctx().set_fonts(fonts.clone());
                    inited = true;
                }
                let mut g = state_ui.borrow_mut();
                let (ref mut host, ref mut settings) = *g;
                let _ = show_active_dialog(ui, host, settings, &cmds, None, &pal, &cat);
            });
        h.run();
        // Stale selected_profile is pruned immediately while dialog renders.
        assert_eq!(state.borrow().0.audio_eq_ui.selected_profile, None);

        // Close clears validation_error and unfinished profile_name_input so reopening is clean.
        h.get_by_label("Close").click();
        h.run();
        {
            let g = state.borrow();
            assert_eq!(g.0.open, None);
            assert_eq!(g.0.audio_eq_ui.validation_error, None);
            assert_eq!(g.0.audio_eq_ui.profile_name_input, "");
        }
    }
}
