use settings::{AppSettings, merge_settings_file};
use std::fs;

#[test]
fn spatial_audio_save_restart_restored_both_states() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("settings.json");

    // 1. Default is enabled (`true`).
    let baseline = AppSettings::default();
    assert!(baseline.audio.spatial_audio);

    // 2. Toggle OFF (`false`), save to disk, simulate restart by reloading fresh from disk.
    let mut off = baseline.clone();
    off.audio.spatial_audio = false;
    merge_settings_file(&path, &baseline, &off).expect("save spatial_audio=false");

    let raw_off = fs::read_to_string(&path).expect("read saved settings (off)");
    let restored_off = AppSettings::load_json(&raw_off).expect("reload after restart (off)");
    assert!(!restored_off.audio.spatial_audio);

    // 3. Toggle ON (`true`), save to disk, simulate restart by reloading fresh from disk.
    let mut on = restored_off.clone();
    on.audio.spatial_audio = true;
    merge_settings_file(&path, &restored_off, &on).expect("save spatial_audio=true");

    let raw_on = fs::read_to_string(&path).expect("read saved settings (on)");
    let restored_on = AppSettings::load_json(&raw_on).expect("reload after restart (on)");
    assert!(restored_on.audio.spatial_audio);

    // 4. Backward compatibility: older JSON lacking `spatial_audio` defaults to `true`.
    let legacy = AppSettings::load_json(r#"{"schema_version":3,"audio":{"smart_timing":false}}"#)
        .expect("load legacy json");
    assert!(legacy.audio.spatial_audio);
    assert!(!legacy.audio.smart_timing);
}

#[test]
fn equivalence_fast_save_detects_every_non_default_scalar_and_unicode_field() {
    let def = AppSettings::default();
    let def_json = def.save_json().expect("default save");

    // Mutating scalar/bool/float/Unicode fields must bypass default fast path and round-trip identically.
    let mutations: [fn(&mut AppSettings); 14] = [
        |s| s.general.check_for_updates = false,
        |s| s.general.undo_levels = 201,
        |s| s.appearance.eye_comfort_strength = 61,
        |s| s.interface.show_col_cps = false,
        |s| s.audio.spatial_audio = false,
        |s| s.video.detached_video_x = -80,
        |s| s.video.detached_video_y = 81,
        |s| s.timing.adjacent_bias = 0.5,
        |s| s.autosave.keep_count = 11,
        |s| s.advanced.hardware_decode = false,
        |s| s.ui_state.audio_v_zoom = 2.0,
        |s| s.ui_state.video_zoom_fit = false,
        |s| s.ui_state.sort_key = "Tiếng Việt 🎵".to_owned(),
        |s| s.paths.autosave_dir = String::new(),
    ];

    for (idx, mutate) in mutations.iter().enumerate() {
        let mut s = def.clone();
        mutate(&mut s);
        let saved = s.save_json().expect("save mutated");
        assert_ne!(
            saved, def_json,
            "mutation {idx} wrongly hit default fast path"
        );
        let reloaded = AppSettings::load_json(&saved).expect("reload mutated");
        assert_eq!(reloaded, s, "roundtrip mismatch on mutation {idx}");
    }
}
