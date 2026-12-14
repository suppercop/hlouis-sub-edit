//! W22: every Eye Comfort setting (mode on all three themes, strength min / default / max,
//! schedule on / off, start / end incl. midnight-crossing and edge minutes) survives a save and a
//! restart (load) unchanged, through both the fast and the serde JSON paths; out-of-range values
//! are clamped instead of being silently dropped.

#![forbid(unsafe_code)]

use settings::{AppSettings, ThemeMode};

#[test]
fn w22_eye_comfort_prefs_round_trip_save_and_restart_on_all_themes() {
    let modes = [
        ThemeMode::System,
        ThemeMode::Light,
        ThemeMode::Dark,
        ThemeMode::AquaSplash,
        ThemeMode::EyeComfortLight,
        ThemeMode::EyeComfortDark,
        ThemeMode::EyeComfortAquaSplash,
    ];
    let mut cases = 0;
    for mode in modes {
        for strength in [0u8, 1, 60, 99, 100] {
            for schedule in [false, true] {
                for (from, to) in [(1200u16, 360u16), (1439, 1), (0, 1439), (360, 1200), (0, 0)] {
                    let mut s = AppSettings::default();
                    s.appearance.theme_mode = mode;
                    s.appearance.eye_comfort_strength = strength;
                    s.appearance.eye_comfort_schedule_enabled = schedule;
                    s.appearance.eye_comfort_from_min = from;
                    s.appearance.eye_comfort_to_min = to;
                    let json = s.save_json().expect("save");
                    let fast = AppSettings::load_json(&json).expect("load");
                    assert_eq!(
                        fast.appearance, s.appearance,
                        "{mode:?} {strength} {schedule} {from}..{to}: restart changed Eye Comfort"
                    );
                    let (slow, changes) =
                        AppSettings::load_json_with_report(&json).expect("load with report");
                    assert_eq!(slow.appearance, s.appearance);
                    assert!(
                        !changes
                            .iter()
                            .any(|c| c.contains("eye_comfort") || c.contains("theme")),
                        "valid Eye Comfort values must not be reported as adjusted: {changes:?}"
                    );
                    cases += 1;
                }
            }
        }
    }
    assert_eq!(cases, 7 * 5 * 2 * 5);
}

#[test]
fn w22_out_of_range_eye_comfort_values_are_clamped_and_reported_not_dropped() {
    let json = r#"{"schema_version":4,"appearance":{"theme_mode":"EyeComfortAquaSplash","eye_comfort_strength":250,"eye_comfort_schedule_enabled":true,"eye_comfort_from_min":1500,"eye_comfort_to_min":1440}}"#;
    let (s, changes) = AppSettings::load_json_with_report(json).expect("load");
    assert_eq!(s.appearance.theme_mode, ThemeMode::EyeComfortAquaSplash);
    assert_eq!(s.appearance.eye_comfort_strength, 100);
    assert!(s.appearance.eye_comfort_schedule_enabled);
    assert_eq!(s.appearance.eye_comfort_from_min, 60);
    assert_eq!(s.appearance.eye_comfort_to_min, 0);
    for key in [
        "eye_comfort_strength",
        "eye_comfort_from_min",
        "eye_comfort_to_min",
    ] {
        assert!(
            changes.iter().any(|c| c.contains(key)),
            "{key} clamp must be reported, got {changes:?}"
        );
    }
}
