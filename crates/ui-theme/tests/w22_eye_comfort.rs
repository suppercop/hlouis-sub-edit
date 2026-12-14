//! W22 Eye Comfort checks on all three themes: on / off, intensity (min 0, default 60, max 100),
//! schedule start / end including windows that cross midnight, an idle app switching exactly at
//! the boundary minute, and selected / warning / focus states staying distinguishable in the
//! egui visuals at maximum intensity.

#![forbid(unsafe_code)]

use egui::Color32;
use settings::{AppearancePrefs, ThemeMode};
use theme::{BaseTheme, Rgba8, ThemeSpec, contrast, delta_e_lab};
use ui_theme::{FontConfig, ThemeController, build_style, is_dark_spec, resolve_theme_spec};

const BASES: [(ThemeMode, ThemeMode, BaseTheme, ThemeSpec); 3] = [
    (
        ThemeMode::Light,
        ThemeMode::EyeComfortLight,
        BaseTheme::Light,
        ThemeSpec::Light,
    ),
    (
        ThemeMode::Dark,
        ThemeMode::EyeComfortDark,
        BaseTheme::Dark,
        ThemeSpec::Dark,
    ),
    (
        ThemeMode::AquaSplash,
        ThemeMode::EyeComfortAquaSplash,
        BaseTheme::AquaSplash,
        ThemeSpec::AquaSplash,
    ),
];

/// Reference schedule: active in `[from, to)`, wrapping past midnight when `from > to`, never
/// active for an empty window (`from == to`).
fn reference_active(m: u16, from: u16, to: u16) -> bool {
    if from <= to {
        (from..to).contains(&m)
    } else {
        m >= from || m < to
    }
}

fn prefs(mode: ThemeMode, strength: u8, schedule: Option<(u16, u16)>) -> AppearancePrefs {
    let mut p = AppearancePrefs {
        theme_mode: mode,
        eye_comfort_strength: strength,
        ..AppearancePrefs::default()
    };
    if let Some((from, to)) = schedule {
        p.eye_comfort_schedule_enabled = true;
        p.eye_comfort_from_min = from;
        p.eye_comfort_to_min = to;
    }
    p
}

#[test]
fn w22_eye_comfort_on_off_and_strength_min_default_max_on_all_three_themes() {
    for (plain_mode, forced_mode, base, plain_spec) in BASES {
        let plain = theme::palette(plain_spec);
        let mut last_blue = plain.mean_linear_blue();
        for strength in [0u8, 60, 100] {
            // Off: the plain theme, whatever the stored strength.
            let off = prefs(plain_mode, strength, None);
            assert_eq!(resolve_theme_spec(&off, false, 12 * 60), plain_spec);
            // On (forced mode): Eye Comfort on the same base at exactly the chosen strength.
            let on = prefs(forced_mode, strength, None);
            let spec = resolve_theme_spec(&on, true, 12 * 60);
            assert_eq!(spec, ThemeSpec::EyeComfort { base, strength });
            assert_eq!(spec.base_theme(), base);
            assert_eq!(spec.strength(), strength);
            // The palette really warms with intensity: blue light strictly drops 0 -> 60 -> 100.
            let p = theme::palette(spec);
            let blue = p.mean_linear_blue();
            if strength > 0 {
                assert!(
                    blue < last_blue,
                    "{spec:?}: mean blue {blue:.4} not below previous {last_blue:.4}"
                );
                assert_ne!(p, plain, "{spec:?}: Eye Comfort must change the UI palette");
            }
            last_blue = blue;
            // Text stays readable at every intensity (body >= 7:1).
            assert!(contrast(p.text_primary, p.window_bg) >= 7.0, "{spec:?}");
        }
        // Max strength meets the eye-comfort.md blue-light target (<= 50 % of the base theme).
        let max = theme::palette(ThemeSpec::EyeComfort {
            base,
            strength: 100,
        });
        assert!(
            max.mean_linear_blue() <= plain.mean_linear_blue() * 0.5,
            "{base:?}"
        );
    }
}

#[test]
fn w22_schedule_start_end_and_across_midnight_match_reference_for_every_minute() {
    let windows: [(u16, u16); 7] = [
        (20 * 60, 6 * 60),  // default-like overnight
        (23 * 60 + 59, 1),  // crosses midnight by one minute each side
        (0, 1439),          // almost the whole day
        (6 * 60, 20 * 60),  // same-day window
        (1439, 0),          // only the last minute of the day
        (0, 1),             // only the first minute
        (12 * 60, 12 * 60), // empty window: never active
    ];
    for (plain_mode, _, base, plain_spec) in BASES {
        for (from, to) in windows {
            let p = prefs(plain_mode, 60, Some((from, to)));
            for m in 0..1440u16 {
                let want = reference_active(m, from, to);
                let got = resolve_theme_spec(&p, false, m);
                let expect = if want {
                    ThemeSpec::EyeComfort { base, strength: 60 }
                } else {
                    plain_spec
                };
                assert_eq!(got, expect, "{base:?} window {from}..{to} minute {m}");
            }
        }
    }
}

#[test]
fn w22_idle_controller_switches_exactly_at_boundaries_and_never_churns_in_between() {
    for (plain_mode, _, base, plain_spec) in BASES {
        for (from, to) in [(20 * 60u16, 6 * 60u16), (23 * 60 + 59, 1)] {
            let p = prefs(plain_mode, 100, Some((from, to)));
            let mut ctl = ThemeController::new(plain_spec, FontConfig::default());
            // Start at noon (off), then wake once per minute for two days like the idle repaint.
            assert!(!ctl.sync_from_prefs(&p, false, 12 * 60));
            let mut switches = 0;
            for step in 1..=2 * 1440u32 {
                let m = u16::try_from((12 * 60 + step) % 1440).unwrap_or(0);
                let rev = ctl.revision();
                let changed = ctl.sync_from_prefs(&p, false, m);
                let want_on = reference_active(m, from, to);
                assert_eq!(ctl.spec().is_eye_comfort(), want_on, "{base:?} minute {m}");
                if want_on {
                    assert_eq!(
                        ctl.spec(),
                        ThemeSpec::EyeComfort {
                            base,
                            strength: 100
                        }
                    );
                } else {
                    assert_eq!(ctl.spec(), plain_spec);
                }
                assert_eq!(changed, ctl.revision() != rev);
                // A repeated wake in the same minute must not restyle (no repaint churn).
                assert!(!ctl.sync_from_prefs(&p, false, m));
                switches += usize::from(changed);
            }
            assert_eq!(
                switches, 4,
                "{base:?} {from}..{to}: on+off on each of two days"
            );
        }
    }
}

fn rgb8(c: Color32) -> Rgba8 {
    Rgba8::rgb(c.r(), c.g(), c.b())
}

#[test]
fn w22_selected_warning_focus_stay_distinguishable_in_visuals_at_max_strength() {
    let mut fails = Vec::new();
    for (_, _, base, plain_spec) in BASES {
        for spec in [
            plain_spec,
            ThemeSpec::EyeComfort {
                base,
                strength: 100,
            },
        ] {
            let pal = theme::palette(spec);
            let style = build_style(&pal, is_dark_spec(spec), &FontConfig::default());
            let v = &style.visuals;
            let w = &v.widgets;
            let checks = [
                // Focus / hover outline vs idle outline: different colour, not only width.
                (
                    "hovered stroke vs inactive stroke",
                    w.hovered.bg_stroke.color,
                    w.inactive.bg_stroke.color,
                    10.0,
                ),
                (
                    "hovered fill vs inactive fill",
                    w.hovered.weak_bg_fill,
                    w.inactive.weak_bg_fill,
                    4.5,
                ),
                (
                    "active fill vs hovered fill",
                    w.active.weak_bg_fill,
                    w.hovered.weak_bg_fill,
                    3.0,
                ),
                ("selection vs panel", v.selection.bg_fill, v.panel_fill, 4.5),
                (
                    "selection vs extreme bg",
                    v.selection.bg_fill,
                    v.extreme_bg_color,
                    4.5,
                ),
                ("warning vs error", v.warn_fg_color, v.error_fg_color, 20.0),
                (
                    "focus vs warning",
                    w.hovered.bg_stroke.color,
                    v.warn_fg_color,
                    20.0,
                ),
                (
                    "focus vs error",
                    w.hovered.bg_stroke.color,
                    v.error_fg_color,
                    20.0,
                ),
            ];
            for (name, a, b, min) in checks {
                let de = delta_e_lab(rgb8(a), rgb8(b));
                if de < min {
                    fails.push(format!(
                        "{spec:?}: {name} dE {de:.1} < {min} ({a:?} vs {b:?})"
                    ));
                }
            }
            // The focus outline itself is a >= 3:1 indicator on the selected-row fill too.
            let c = contrast(rgb8(w.hovered.bg_stroke.color), pal.grid_selected_bg);
            if c < 3.0 {
                fails.push(format!("{spec:?}: focus on selected row {c:.2}:1 < 3:1"));
            }
        }
    }
    assert!(fails.is_empty(), "{}", fails.join("\n"));
}
