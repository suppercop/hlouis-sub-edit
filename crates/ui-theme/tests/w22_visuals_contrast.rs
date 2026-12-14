//! W22: the egui `Visuals` built from every theme (Light / Dark / Aqua Splash and Eye Comfort at
//! every strength 0..=100) meet WCAG 2.2 SC 1.4.3 (text >= 4.5:1) and SC 1.4.11 (control
//! outline / focus indicator >= 3:1) for every widget state egui paints: noninteractive,
//! inactive (normal), hovered, active (pressed), open (menu), selected text, links, warnings,
//! errors, caret.

#![forbid(unsafe_code)]

use egui::Color32;
use std::fmt::Write as _;
use theme::{BaseTheme, ThemeSpec};
use ui_theme::{FontConfig, build_style, is_dark_spec};

fn lum(c: Color32) -> f64 {
    let ch = |v: u8| {
        let s = f64::from(v) / 255.0;
        if s <= 0.040_45 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    };
    0.0722_f64.mul_add(ch(c.b()), 0.2126_f64.mul_add(ch(c.r()), 0.7152 * ch(c.g())))
}

fn ratio(a: Color32, b: Color32) -> f64 {
    let (la, lb) = (lum(a), lum(b));
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

/// Source-over composite of a premultiplied egui colour on an opaque background.
fn over(fg: Color32, bg: Color32) -> Color32 {
    let a = u16::from(fg.a());
    let ch = |f: u8, b: u8| {
        u8::try_from(u16::from(f) + u16::from(b) * (255 - a) / 255).unwrap_or(u8::MAX)
    };
    Color32::from_rgb(ch(fg.r(), bg.r()), ch(fg.g(), bg.g()), ch(fg.b(), bg.b()))
}

/// Weak text (placeholders, hints, Hotkeys secondary columns) as egui composites it, on every
/// surface and on the selection fill (baseline D10 / D14).
fn weak_text_checks(
    v: &egui::Visuals,
    surfaces: &[(&str, Color32)],
    checks: &mut Vec<(String, Color32, Color32, f64)>,
) {
    let weak = v.weak_text_color();
    for &(sn, s) in surfaces
        .iter()
        .chain([("selection.bg_fill", v.selection.bg_fill)].iter())
    {
        checks.push((format!("weak_text on {sn}"), over(weak, s), s, 4.5));
    }
}

fn specs() -> Vec<ThemeSpec> {
    let mut v = vec![ThemeSpec::Light, ThemeSpec::Dark, ThemeSpec::AquaSplash];
    for base in [BaseTheme::Light, BaseTheme::Dark, BaseTheme::AquaSplash] {
        for strength in 0..=100u8 {
            v.push(ThemeSpec::EyeComfort { base, strength });
        }
    }
    v
}

fn group(spec: ThemeSpec) -> String {
    match spec {
        ThemeSpec::EyeComfort { base, .. } => format!("EyeComfort({base:?})"),
        other => format!("{other:?}"),
    }
}

#[test]
fn w22_egui_widget_states_meet_wcag_text_and_control_contrast_in_every_theme() {
    // (group, pair) -> (worst ratio, min strength, max strength, count)
    let mut fails: Vec<(String, String, f64, f64, u8, u8, usize)> = Vec::new();
    for spec in specs() {
        let pal = theme::palette(spec);
        let style = build_style(&pal, is_dark_spec(spec), &FontConfig::default());
        let v = &style.visuals;
        let text = v.override_text_color.unwrap_or(Color32::PLACEHOLDER);
        let surfaces = [
            ("panel_fill", v.panel_fill),
            ("window_fill", v.window_fill),
            ("extreme_bg", v.extreme_bg_color),
            ("faint_bg", v.faint_bg_color),
        ];
        let mut checks: Vec<(String, Color32, Color32, f64)> = Vec::new();
        for (sn, s) in surfaces {
            checks.push((format!("override_text on {sn}"), text, s, 4.5));
            checks.push((format!("hyperlink on {sn}"), v.hyperlink_color, s, 4.5));
            checks.push((format!("warn_fg on {sn}"), v.warn_fg_color, s, 4.5));
            checks.push((format!("error_fg on {sn}"), v.error_fg_color, s, 4.5));
            // The idle control outline (text field / check box / button / combo) must identify the
            // control on every surface it sits on.
            checks.push((
                format!("inactive.bg_stroke on {sn}"),
                v.widgets.inactive.bg_stroke.color,
                s,
                3.0,
            ));
            checks.push((
                format!("hovered.bg_stroke on {sn}"),
                v.widgets.hovered.bg_stroke.color,
                s,
                3.0,
            ));
            checks.push((
                format!("active.bg_stroke on {sn}"),
                v.widgets.active.bg_stroke.color,
                s,
                3.0,
            ));
        }
        weak_text_checks(v, &surfaces, &mut checks);
        checks.push((
            "text_cursor on extreme_bg".to_owned(),
            v.text_cursor.stroke.color,
            v.extreme_bg_color,
            3.0,
        ));
        checks.push((
            "selection.stroke on selection.bg_fill".to_owned(),
            v.selection.stroke.color,
            v.selection.bg_fill,
            4.5,
        ));
        for (wn, w) in [
            ("noninteractive", v.widgets.noninteractive),
            ("inactive", v.widgets.inactive),
            ("hovered", v.widgets.hovered),
            ("active", v.widgets.active),
            ("open", v.widgets.open),
        ] {
            checks.push((
                format!("{wn}.fg on bg_fill"),
                w.fg_stroke.color,
                w.bg_fill,
                4.5,
            ));
            checks.push((
                format!("{wn}.fg on weak_bg_fill"),
                w.fg_stroke.color,
                w.weak_bg_fill,
                4.5,
            ));
        }
        for (name, fg, bg, min) in checks {
            let c = ratio(fg, bg);
            if c >= min {
                continue;
            }
            let g = group(spec);
            let s = spec.strength();
            if let Some(f) = fails.iter_mut().find(|f| f.0 == g && f.1 == name) {
                f.2 = f.2.min(c);
                f.4 = f.4.min(s);
                f.5 = f.5.max(s);
                f.6 += 1;
            } else {
                fails.push((g, name, c, min, s, s, 1));
            }
        }
    }
    let mut msg = String::new();
    for (g, name, worst, min, s0, s1, n) in &fails {
        let _ = writeln!(
            msg,
            "{g}: {name} worst {worst:.2}:1 < {min}:1 (strengths {s0}..={s1}, {n} specs)"
        );
    }
    assert!(fails.is_empty(), "{} failing pairs:\n{msg}", fails.len());
}
