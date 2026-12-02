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
