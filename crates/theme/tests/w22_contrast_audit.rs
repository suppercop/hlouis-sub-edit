//! W22 theme contrast audit (WCAG 2.2 SC 1.4.3 / 1.4.11) for every palette token pair the UI
//! actually paints, across Light / Dark / Aqua Splash and their Eye Comfort variants at the
//! whole intensity range (0..=100, i.e. min, default 60 and max included).
//!
//! The contrast maths is an independent `powf` WCAG implementation (not the crate's LUT), so a
//! LUT bug cannot hide a failure. Every failing pair is collected and printed before the assert,
//! so the red log lists the full audit, not only the first failure.

#![forbid(unsafe_code)]

use std::fmt::Write as _;
use theme::{BaseTheme, Palette, Rgba8, ThemeSpec, delta_e_lab, palette};

/// WCAG 2.x relative luminance (exact sRGB transfer, `powf`).
fn wcag_lum(c: Rgba8) -> f64 {
    let ch = |v: u8| {
        let s = f64::from(v) / 255.0;
        if s <= 0.040_45 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    };
    0.0722_f64.mul_add(ch(c.b), 0.2126_f64.mul_add(ch(c.r), 0.7152 * ch(c.g)))
}

fn ratio(a: Rgba8, b: Rgba8) -> f64 {
    let (la, lb) = (wcag_lum(a), wcag_lum(b));
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

fn all_specs() -> Vec<ThemeSpec> {
    let mut v = vec![ThemeSpec::Light, ThemeSpec::Dark, ThemeSpec::AquaSplash];
    for base in [BaseTheme::Light, BaseTheme::Dark, BaseTheme::AquaSplash] {
        for strength in 0..=100u8 {
            v.push(ThemeSpec::EyeComfort { base, strength });
        }
    }
    v
}

/// `(foreground, background)` pairs that carry readable text (>= 4.5:1).
fn text_pairs(p: &Palette) -> Vec<(&'static str, Rgba8, &'static str, Rgba8)> {
    let mut v = Vec::new();
    for (bn, bg) in [
        ("window_bg", p.window_bg),
        ("panel_bg", p.panel_bg),
        ("menu_bg", p.menu_bg),
        ("toolbar_bg", p.toolbar_bg),
        ("dialog_bg", p.dialog_bg),
        ("well_bg", p.well_bg),
        ("elevated_card_bg", p.elevated_card_bg),
        ("hover", p.hover),
        ("active_line_bg", p.active_line_bg),
        ("grid_bg", p.grid_bg),
        ("grid_zebra_bg", p.grid_zebra_bg),
        ("grid_comment_bg", p.grid_comment_bg),
        ("grid_selected_bg", p.grid_selected_bg),
        ("grid_selected_comment_bg", p.grid_selected_comment_bg),
        ("grid_active_bg", p.grid_active_bg),
        ("grid_fold_collapsed_bg", p.grid_fold_collapsed_bg),
    ] {
        v.push(("text_primary", p.text_primary, bn, bg));
    }
    // Secondary text: labels, hints, grid second-sub column (also on selected / active rows).
    for (bn, bg) in [
        ("window_bg", p.window_bg),
        ("panel_bg", p.panel_bg),
        ("menu_bg", p.menu_bg),
        ("toolbar_bg", p.toolbar_bg),
        ("dialog_bg", p.dialog_bg),
        ("well_bg", p.well_bg),
        ("elevated_card_bg", p.elevated_card_bg),
        ("grid_bg", p.grid_bg),
        ("grid_zebra_bg", p.grid_zebra_bg),
        ("grid_selected_bg", p.grid_selected_bg),
        ("grid_active_bg", p.grid_active_bg),
    ] {
        v.push(("text_secondary", p.text_secondary, bn, bg));
    }
    v.push((
        "selection_text",
        p.selection_text,
        "selection_bg",
        p.selection_bg,
    ));
    // Status text: `colored_label(warning|error|grid_cps_ok)` in dialogs, `warn_fg_color`,
    // `error_fg_color`, and focus_ring as `hyperlink_color`.
    for (fname, fg) in [
        ("warning", p.warning),
        ("error", p.error),
        ("grid_cps_ok", p.grid_cps_ok),
        ("focus_ring(hyperlink)", p.focus_ring),
    ] {
        for (bn, bg) in [
            ("window_bg", p.window_bg),
            ("panel_bg", p.panel_bg),
            ("dialog_bg", p.dialog_bg),
            ("elevated_card_bg", p.elevated_card_bg),
            ("grid_bg", p.grid_bg),
            ("grid_zebra_bg", p.grid_zebra_bg),
        ] {
            v.push((fname, fg, bn, bg));
        }
    }
    // Edit-box syntax tokens are text on the edit box (`grid_bg`) and code panels (`panel_bg`).
    for (fname, fg) in [
        ("syntax_plain", p.syntax_plain),
        ("syntax_brace", p.syntax_brace),
        ("syntax_tag_name", p.syntax_tag_name),
        ("syntax_tag_value", p.syntax_tag_value),
        ("syntax_karaoke", p.syntax_karaoke),
        ("syntax_escape", p.syntax_escape),
        ("syntax_comment", p.syntax_comment),
        ("syntax_drawing", p.syntax_drawing),
        ("syntax_error", p.syntax_error),
    ] {
        for (bn, bg) in [("grid_bg", p.grid_bg), ("panel_bg", p.panel_bg)] {
            v.push((fname, fg, bn, bg));
        }
    }
    v
}

/// Non-text pairs needed to identify a control or state (>= 3:1).
fn ui_pairs(p: &Palette) -> Vec<(&'static str, Rgba8, &'static str, Rgba8)> {
    let mut v = Vec::new();
    for (bn, bg) in [
        ("window_bg", p.window_bg),
        ("panel_bg", p.panel_bg),
        ("menu_bg", p.menu_bg),
        ("toolbar_bg", p.toolbar_bg),
        ("dialog_bg", p.dialog_bg),
        ("grid_bg", p.grid_bg),
    ] {
        // `control_border` is the idle control outline (text fields, check boxes, buttons,
        // combo boxes). On main this role was played by the soft `border` (1.4-1.8:1).
        v.push(("control_border", p.control_border, bn, bg));
        v.push(("focus_ring", p.focus_ring, bn, bg));
        // Disabled text is exempt in WCAG; docs/eye-comfort.md still demands >= 3:1.
        v.push(("text_disabled", p.text_disabled, bn, bg));
    }
    v.push((
        "focus_ring",
        p.focus_ring,
        "grid_selected_bg",
        p.grid_selected_bg,
    ));
    v.push(("focus_ring", p.focus_ring, "selection_bg", p.selection_bg));
    v.push((
        "cyber_header_accent",
        p.cyber_header_accent,
        "dialog_bg",
        p.dialog_bg,
    ));
    v.push((
        "grid_fold_frame_border",
        p.grid_fold_frame_border,
        "grid_bg",
        p.grid_bg,
    ));
    for (fname, fg) in [
        ("grid_cps_ok", p.grid_cps_ok),
        ("grid_cps_warn", p.grid_cps_warn),
        ("grid_cps_error", p.grid_cps_error),
        ("grid_overlap", p.grid_overlap),
    ] {
        v.push((fname, fg, "grid_bg", p.grid_bg));
    }
    for (fname, fg) in [
        ("audio_waveform", p.audio_waveform),
        ("audio_waveform_selected", p.audio_waveform_selected),
        ("audio_keyframe", p.audio_keyframe),
        ("audio_line_boundary", p.audio_line_boundary),
        ("audio_play_cursor", p.audio_play_cursor),
        ("audio_video_marker", p.audio_video_marker),
    ] {
        v.push((fname, fg, "audio_bg", p.audio_bg));
    }
    v
}

/// Decorative separators (`border`: panel frames, grid column lines) are exempt from 1.4.11 but
/// must stay visible and must not turn into a line as bright as the window (EC Light on main:
/// orange `#F2BA6B` on `#DCCCBA`, 1.1:1).
fn separator_pairs(p: &Palette) -> Vec<(&'static str, Rgba8, &'static str, Rgba8)> {
    [
        ("window_bg", p.window_bg),
        ("panel_bg", p.panel_bg),
        ("menu_bg", p.menu_bg),
        ("toolbar_bg", p.toolbar_bg),
        ("dialog_bg", p.dialog_bg),
        ("grid_bg", p.grid_bg),
    ]
    .into_iter()
    .map(|(bn, bg)| ("border(separator)", p.border, bn, bg))
    .collect()
}

/// One failing pair, grouped over Eye Comfort strengths for a readable log.
#[derive(Debug)]
struct Fail {
    group: String,
    fg: &'static str,
    bg: &'static str,
    min: f64,
    worst: f64,
    worst_hex: (String, String),
    strengths: Vec<u8>,
}

/// Records `value < min` for `(spec, fg, bg)`, merged per (theme group, fg, bg).
#[allow(clippy::too_many_arguments)]
fn record(
    fails: &mut Vec<Fail>,
    spec: ThemeSpec,
    (fname, fg): (&'static str, Rgba8),
    (bname, bg): (&'static str, Rgba8),
    min: f64,
    value: f64,
) {
    if value >= min {
        return;
    }
    let group = group_label(spec);
    let i = fails
        .iter()
        .position(|f| f.group == group && f.fg == fname && f.bg == bname);
    let i = i.unwrap_or_else(|| {
        fails.push(Fail {
            group,
            fg: fname,
            bg: bname,
            min,
            worst: f64::INFINITY,
            worst_hex: (String::new(), String::new()),
            strengths: Vec::new(),
        });
        fails.len() - 1
    });
    let f = &mut fails[i];
    f.strengths.push(spec.strength());
    if value < f.worst {
        f.worst = value;
        f.worst_hex = (fg.to_hex(), bg.to_hex());
    }
}

fn group_label(spec: ThemeSpec) -> String {
    match spec {
        ThemeSpec::EyeComfort { base, .. } => format!("EyeComfort({base:?})"),
        other => format!("{other:?}"),
    }
}

/// Appends every failing pair of `spec` to `fails`, merged per (theme group, fg, bg).
fn audit(spec: ThemeSpec, fails: &mut Vec<Fail>) {
    let p = palette(spec);
    for (min, pairs) in [
        (4.5, text_pairs(&p)),
        (3.0, ui_pairs(&p)),
        (1.3, separator_pairs(&p)),
    ] {
        for (fname, fg, bname, bg) in pairs {
            record(fails, spec, (fname, fg), (bname, bg), min, ratio(fg, bg));
        }
    }
}

fn report(fails: &[Fail]) -> String {
    let mut out = String::new();
    for f in fails {
        let range = if f.group.starts_with("EyeComfort") {
            format!(
                " strengths {}..={} ({} of 101)",
                f.strengths.first().copied().unwrap_or(0),
                f.strengths.last().copied().unwrap_or(0),
                f.strengths.len()
            )
        } else {
            String::new()
        };
        let _ = writeln!(
            out,
            "{}: {} on {} worst {:.2}:1 ({} on {}) < {}:1{range}",
            f.group, f.fg, f.bg, f.worst, f.worst_hex.0, f.worst_hex.1, f.min
        );
    }
    out
}

#[test]
fn w22_every_theme_and_eye_comfort_strength_meets_wcag_text_and_control_contrast() {
    let mut fails = Vec::new();
    for spec in all_specs() {
        audit(spec, &mut fails);
    }
    assert!(
        fails.is_empty(),
        "{} failing (theme, fg, bg) pairs:\n{}",
        fails.len(),
        report(&fails)
    );
}

/// Under maximum Eye Comfort intensity (and every other strength) the row states the grid uses
/// must stay distinguishable: normal / zebra / selected / active / comment backgrounds, and the
/// warning vs error status colours.
#[test]
fn w22_selected_warning_focus_states_stay_distinguishable_at_every_strength() {
    // CIELAB dE76 >= 4.5 (about 2x the ~2.3 JND) is a visible difference for large fills.
    const ROW_DE: f64 = 4.5;
    let mut fails = Vec::new();
    for spec in all_specs() {
        let p = palette(spec);
        for (an, a, bn, b, min) in [
            (
                "grid_selected_bg",
                p.grid_selected_bg,
                "grid_bg",
                p.grid_bg,
                ROW_DE,
            ),
            (
                "grid_selected_bg",
                p.grid_selected_bg,
                "grid_zebra_bg",
                p.grid_zebra_bg,
                ROW_DE,
            ),
            (
                "grid_active_bg",
                p.grid_active_bg,
                "grid_bg",
                p.grid_bg,
                ROW_DE,
            ),
            (
                "grid_active_bg",
                p.grid_active_bg,
                "grid_zebra_bg",
                p.grid_zebra_bg,
                ROW_DE,
            ),
            (
                "grid_selected_bg",
                p.grid_selected_bg,
                "grid_active_bg",
                p.grid_active_bg,
                ROW_DE,
            ),
            (
                "grid_comment_bg",
                p.grid_comment_bg,
                "grid_bg",
                p.grid_bg,
                ROW_DE,
            ),
            (
                "grid_comment_bg",
                p.grid_comment_bg,
                "grid_selected_bg",
                p.grid_selected_bg,
                ROW_DE,
            ),
            (
                "grid_selected_comment_bg",
                p.grid_selected_comment_bg,
                "grid_comment_bg",
                p.grid_comment_bg,
                ROW_DE,
            ),
            ("hover", p.hover, "panel_bg", p.panel_bg, ROW_DE),
            (
                "selection_bg",
                p.selection_bg,
                "panel_bg",
                p.panel_bg,
                ROW_DE,
            ),
            ("warning", p.warning, "error", p.error, 20.0),
            (
                "grid_cps_warn",
                p.grid_cps_warn,
                "grid_cps_error",
                p.grid_cps_error,
                20.0,
            ),
            ("focus_ring", p.focus_ring, "warning", p.warning, 20.0),
            ("focus_ring", p.focus_ring, "error", p.error, 20.0),
        ] {
            record(&mut fails, spec, (an, a), (bn, b), min, delta_e_lab(a, b));
        }
    }
    assert!(
        fails.is_empty(),
        "{} indistinguishable state pairs (value = CIELAB dE76, not a ratio):\n{}",
        fails.len(),
        report(&fails)
    );
}

/// The process-wide palette cache must return exactly what a fresh computation returns, for every
/// spec, on repeated calls, and must clamp strengths above 100 like the uncached path.
#[test]
fn w22_palette_cache_matches_uncached_computation_for_every_spec() {
    for spec in all_specs() {
        let fresh = theme::palette_uncached(spec);
        assert_eq!(palette(spec), fresh, "{spec:?}: first (filling) call");
        assert_eq!(palette(spec), fresh, "{spec:?}: cached call");
        assert_eq!(
            palette(spec).mean_linear_blue().to_bits(),
            fresh.mean_linear_blue().to_bits()
        );
    }
    for base in [BaseTheme::Light, BaseTheme::Dark, BaseTheme::AquaSplash] {
        let over = palette(ThemeSpec::EyeComfort {
            base,
            strength: 255,
        });
        assert_eq!(
            over,
            theme::palette_uncached(ThemeSpec::EyeComfort {
                base,
                strength: 100
            })
        );
    }
}

fn lab_of(c: Rgba8) -> theme::Lab {
    theme::rgba_to_lab(c)
}

/// Baseline D8 (Dark selected row 1.19:1 vs a normal row) and D12 (Aqua + Eye Comfort 100 %
/// selected row 1.11:1): the selected and the active grid row must stand out from normal and
/// zebra rows by luminance, not only by a thin outline. Plain Light is exempt: its grid uses
/// Aegisub's classic colours (`classic_light_colors`), not these palette rows.
#[test]
fn w22_d8_d12_selected_and_active_rows_stand_out_from_normal_rows() {
    let mut fails = Vec::new();
    for spec in all_specs() {
        if spec == ThemeSpec::Light {
            continue;
        }
        let p = palette(spec);
        // Light polarity targets 1.2 (Aqua may trade down to ~1.18 to keep AAA row text), Dark 1.3.
        let min = if spec.is_dark() { 1.3 } else { 1.17 };
        for (rn, row) in [
            ("selected", p.grid_selected_bg),
            ("active", p.grid_active_bg),
        ] {
            for (bn, bg) in [("grid_bg", p.grid_bg), ("grid_zebra_bg", p.grid_zebra_bg)] {
                let c = ratio(row, bg);
                if c < min {
                    fails.push(format!("{spec:?}: {rn} row on {bn} {c:.2}:1 < {min}:1"));
                }
            }
        }
    }
    assert!(
        fails.is_empty(),
        "{} failures:\n{}",
        fails.len(),
        fails.join("\n")
    );
}

/// Baseline D9: warning / error text in the grid must stay readable on every row state. (`ui-grid`
/// must paint "overlaps the selected line" text with `palette.error` instead of its hard-coded
/// reds, and choose the CPS-cell ink by contrast; both are G2-owned and reported to G2.)
#[test]
fn w22_d9_error_and_warning_text_readable_on_every_grid_row() {
    let mut fails = Vec::new();
    for spec in all_specs() {
        let p = palette(spec);
        let rows = [
            ("grid_bg", p.grid_bg),
            ("grid_zebra_bg", p.grid_zebra_bg),
            ("grid_selected_bg", p.grid_selected_bg),
            ("grid_active_bg", p.grid_active_bg),
            ("grid_comment_bg", p.grid_comment_bg),
        ];
        for (rn, row) in rows {
            for (fname, fg) in [("error", p.error), ("warning", p.warning)] {
                let c = ratio(fg, row);
                if c < 4.5 {
                    fails.push(format!("{spec:?}: {fname} on {rn} {c:.2}:1"));
                }
            }
        }
    }
    assert!(
        fails.is_empty(),
        "{} failures:\n{}",
        fails.len(),
        fails.join("\n")
    );
}

/// Baseline D10 (Hotkeys selected row secondary columns: Aqua 1.66:1, Dark 3.51, Light 3.42) and
/// D14 (secondary / placeholder text 3.6-3.7:1): secondary text must read on the selection fill,
/// hover fill and selected grid rows too.
#[test]
fn w22_d10_d14_secondary_text_readable_on_selection_hover_and_selected_rows() {
    let mut fails = Vec::new();
    for spec in all_specs() {
        let p = palette(spec);
        for (bn, bg) in [
            ("selection_bg", p.selection_bg),
            ("hover", p.hover),
            ("grid_selected_bg", p.grid_selected_bg),
            ("menu_bg", p.menu_bg),
            ("dialog_bg", p.dialog_bg),
        ] {
            let c = ratio(p.text_secondary, bg);
            if c < 4.5 {
                fails.push(format!("{spec:?}: text_secondary on {bn} {c:.2}:1"));
            }
        }
    }
    assert!(
        fails.is_empty(),
        "{} failures:\n{}",
        fails.len(),
        fails.join("\n")
    );
}

/// Baseline D11 (Aqua Splash kept Light's cream window / panel / dialog / grid) and the owner's
/// design: grey-leaning blue surfaces, dark navy text, teal / sea-blue accent.
#[test]
fn w22_d11_aqua_splash_is_grey_blue_with_navy_text_and_teal_accent() {
    let p = palette(ThemeSpec::AquaSplash);
    for (n, c) in [
        ("window_bg", p.window_bg),
        ("panel_bg", p.panel_bg),
        ("menu_bg", p.menu_bg),
        ("toolbar_bg", p.toolbar_bg),
        ("dialog_bg", p.dialog_bg),
        ("grid_bg", p.grid_bg),
        ("grid_zebra_bg", p.grid_zebra_bg),
    ] {
        let l = lab_of(c);
        // Blue-leaning (b* clearly negative), grey (low chroma), light.
        assert!(
            l.b <= -2.0,
            "{n} {} is not blue-leaning (b*={:.1})",
            c.to_hex(),
            l.b
        );
        assert!(
            l.chroma() <= 12.0 && l.chroma() >= 2.0,
            "{n} chroma {:.1}",
            l.chroma()
        );
        assert!(l.l >= 85.0, "{n} L*={:.1}", l.l);
    }
    let t = lab_of(p.text_primary);
    assert!(
        t.l <= 25.0 && t.b <= -8.0,
        "text_primary {} is not dark navy",
        p.text_primary.to_hex()
    );
    for (n, c) in [
        ("focus_ring", p.focus_ring),
        ("cyber_header_accent", p.cyber_header_accent),
    ] {
        let l = lab_of(c);
        let hue = l.b.atan2(l.a).to_degrees().rem_euclid(360.0);
        assert!(
            (180.0..=250.0).contains(&hue),
            "{n} {} hue {hue:.0} is not teal / sea-blue",
            c.to_hex()
        );
    }
}

/// Baseline D12: at Eye Comfort 100 % accents kept their meaning: the accent (focus ring / links)
/// stays on the cool side of the warning colour, and the selected row keeps a hue offset from the
/// normal row instead of everything turning into one sepia.
#[test]
fn w22_d12_eye_comfort_max_keeps_accent_and_row_hue_cues() {
    for base in [BaseTheme::Light, BaseTheme::Dark, BaseTheme::AquaSplash] {
        let p = palette(ThemeSpec::EyeComfort {
            base,
            strength: 100,
        });
        let accent = lab_of(p.focus_ring);
        let warn = lab_of(p.warning);
        let hue = |l: theme::Lab| l.b.atan2(l.a).to_degrees().rem_euclid(360.0);
        // The accent must not be a warm orange like the warning colour.
        let dh = (hue(accent) - hue(warn))
            .abs()
            .min(360.0 - (hue(accent) - hue(warn)).abs());
        assert!(
            dh >= 60.0,
            "{base:?}: accent hue {:.0} vs warning {:.0}",
            hue(accent),
            hue(warn)
        );
        // Selected row vs normal row: visible chroma/hue difference, not only lightness.
        let sel = lab_of(p.grid_selected_bg);
        let grid = lab_of(p.grid_bg);
        let dab = (sel.a - grid.a).hypot(sel.b - grid.b);
        assert!(
            dab >= 4.0,
            "{base:?}: selected row hue/chroma offset {dab:.1} < 4"
        );
    }
}

/// `src` at `alpha` over opaque `dst` (egui's unmultiplied → premultiplied sRGB blend).
fn over(src: Rgba8, alpha: u8, dst: Rgba8) -> Rgba8 {
    let a = u32::from(alpha);
    let mix = |s: u8, d: u8| {
        u8::try_from((u32::from(s) * a + u32::from(d) * (255 - a) + 127) / 255).unwrap_or(u8::MAX)
    };
    Rgba8::rgb(mix(src.r, dst.r), mix(src.g, dst.g), mix(src.b, dst.b))
}

/// Baseline D9 (CPS column): `ui-grid` tints an over-limit CPS cell with `grid_cps_error`
/// (alpha 96 light / 110 dark) or `grid_cps_warn` (64 / 62) and draws the number in the row ink
/// (`text_primary`). The number must stay >= 4.5:1 on the tinted cell over normal and zebra rows.
/// Plain Light is exempt: it paints Aegisub's classic CPS colours.
#[test]
fn w22_d9_cps_warning_cell_number_readable_on_tinted_cell() {
    let mut fails = Vec::new();
    for spec in all_specs() {
        if spec == ThemeSpec::Light {
            continue;
        }
        let p = palette(spec);
        let dark = spec.is_dark();
        for (tn, tint, alpha) in [
            (
                "grid_cps_error",
                p.grid_cps_error,
                if dark { 110 } else { 96 },
            ),
            ("grid_cps_warn", p.grid_cps_warn, if dark { 62 } else { 64 }),
        ] {
            for (rn, row) in [("grid_bg", p.grid_bg), ("grid_zebra_bg", p.grid_zebra_bg)] {
                let cell = over(tint, alpha, row);
                let c = ratio(p.text_primary, cell);
                if c < 4.5 {
                    fails.push(format!(
                        "{spec:?}: text_primary on {tn} cell over {rn} {c:.2}:1"
                    ));
                }
            }
        }
    }
    assert!(
        fails.is_empty(),
        "{} failures:\n{}",
        fails.len(),
        fails.join("\n")
    );
}

/// W22 perf: the runtime decodes palettes from `palette_table.bin` instead of running the CIELAB
/// pipeline. The table must stay byte-identical to the pipeline for every spec (3 base themes and
/// 3 x 101 Eye Comfort strengths), including the derived blue-light cache. If this fails after a
/// palette change, regenerate: `cargo run -p theme --example gen_palette_table`.
#[test]
fn w22_palette_table_matches_pipeline_for_every_spec() {
    let mut stale = Vec::new();
    for spec in all_specs() {
        let table = theme::palette_uncached(spec);
        let computed = theme::palette_computed(spec);
        if table.all_tokens() != computed.all_tokens()
            || table.mean_linear_blue().to_bits() != computed.mean_linear_blue().to_bits()
        {
            stale.push(format!("{spec:?}"));
        }
        assert_eq!(table, computed, "{spec:?}");
    }
    assert!(
        stale.is_empty(),
        "palette_table.bin is stale for {} specs (run `cargo run -p theme --example gen_palette_table`): {}",
        stale.len(),
        stale.join(", ")
    );
    assert_eq!(
        theme::PALETTE_TOKEN_COUNT,
        palette(ThemeSpec::Light).all_tokens().len()
    );
}
