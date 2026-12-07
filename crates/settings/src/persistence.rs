use crate::{AppSettings, AutomationPrefs, SettingsError};
use serde_json::Value;
use std::fs::{self, File};
use std::io::{ErrorKind, Write as _};
use std::path::Path;

const MAX_RECENT_VIDEO_FOR_SUB: usize = 64;

/// Atomically writes the fields changed since this instance last loaded or saved.
///
/// The sibling lock file is stable across renames and unlocked by Windows on
/// process exit. Readers may open the old or new file without taking the lock.
///
/// # Errors
/// Returns a typed error if locking, reading, merging or publishing fails.
pub fn merge_settings_file(
    path: &Path,
    baseline: &AppSettings,
    current: &AppSettings,
) -> Result<(), SettingsError> {
    let dir = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(dir)?;
    let mut lock_path = path.as_os_str().to_os_string();
    lock_path.push(".lock");
    let lock = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path)?;
    lock.lock()?;

    let merged = match fs::read_to_string(path) {
        Ok(raw) => {
            let clean = raw.strip_prefix('\u{FEFF}').unwrap_or(&raw);
            // Validate on-disk JSON first so malformed files report an error without overwrite.
            let _ = AppSettings::load_json(clean)?;
            if current == baseline {
                return Ok(());
            }
            let mut sanitized = current.clone();
            sanitized.validate_and_clamp_for_merge();
            let mut disk: Value = serde_json::from_str(clean)?;
            let mut old = serde_json::to_value(baseline)?;
            let mut new = serde_json::to_value(&sanitized)?;
            let default_auto = serde_json::to_value(AutomationPrefs::default())?;
            let touches_auto = disk.get("automation").is_some()
                || old.get("automation").is_some()
                || new.get("automation").is_some();
            if touches_auto {
                if let Some(m) = old.as_object_mut() {
                    m.entry("automation").or_insert_with(|| {
                        serde_json::to_value(&baseline.automation).unwrap_or(Value::Null)
                    });
                }
                if let Some(m) = new.as_object_mut() {
                    m.entry("automation").or_insert_with(|| {
                        serde_json::to_value(&sanitized.automation).unwrap_or(Value::Null)
                    });
                }
            }
            merge_fields(&mut disk, &old, &new);
            if touches_auto
                && let Some(disk_map) = disk.as_object_mut()
                && disk_map.get("automation") == Some(&default_auto)
            {
                disk_map.remove("automation");
            }
            cap_recent_sub_maps(&mut disk, &old, &new);
            serde_json::to_string_pretty(&disk)?
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {
            let mut sanitized = current.clone();
            sanitized.validate_and_clamp_for_merge();
            let json = sanitized.save_json()?;
            if sanitized.ui_state.recent_video_for_sub.len() > MAX_RECENT_VIDEO_FOR_SUB
                || sanitized.ui_state.recent_line_filter_for_sub.len() > MAX_RECENT_VIDEO_FOR_SUB
                || sanitized.ui_state.second_sub_per_file.len() > MAX_RECENT_VIDEO_FOR_SUB
            {
                let mut disk: Value = serde_json::to_value(&sanitized)?;
                let snapshot = disk.clone();
                let empty = Value::Object(serde_json::Map::new());
                cap_recent_sub_maps(&mut disk, &empty, &snapshot);
                serde_json::to_string_pretty(&disk)?
            } else {
                json
            }
        }
        Err(e) => return Err(e.into()),
    };
    let mut temp = tempfile::Builder::new().make_in(dir, |path| {
        File::options().write(true).create_new(true).open(path)
    })?;
    temp.write_all(merged.as_bytes())?;
    temp.as_file().sync_all()?;
    // std uses Windows POSIX rename semantics as a fallback when a reader
    // still has the previous file open with delete sharing.
    let staging = temp.into_temp_path();
    fs::rename(&staging, path)?;
    #[cfg(unix)]
    if let Ok(dir_file) = File::open(dir) {
        let _ = dir_file.sync_all();
    }
    Ok(())
}

fn merge_fields(disk: &mut Value, old: &Value, new: &Value) {
    merge_fields_with_key(None, disk, old, new);
}

fn merge_fields_with_key(field_key: Option<&str>, disk: &mut Value, old: &Value, new: &Value) {
    if old == new {
        return;
    }
    match (old, new) {
        (Value::Object(old_map), Value::Object(new_map)) => {
            if !disk.is_object() {
                *disk = new.clone();
                return;
            }
            if let Value::Object(disk_map) = disk {
                // Only remove a key from disk if this instance deleted it AND disk did not
                // concurrently modify it (protects e.g. concurrent `recent_video_for_sub` updates).
                disk_map.retain(|key, disk_val| {
                    !old_map.contains_key(key)
                        || new_map.contains_key(key)
                        || old_map.get(key) != Some(disk_val)
                });
                for (key, value) in new_map {
                    if let Some(previous) = old_map.get(key) {
                        if previous != value {
                            if let Some(existing) = disk_map.get_mut(key) {
                                merge_fields_with_key(
                                    Some(key.as_str()),
                                    existing,
                                    previous,
                                    value,
                                );
                            } else {
                                disk_map.insert(key.clone(), value.clone());
                            }
                        }
                    } else if let (Some(existing), Value::Object(_)) =
                        (disk_map.get_mut(key), value)
                        && existing.is_object()
                    {
                        let empty = Value::Object(serde_json::Map::new());
                        merge_fields_with_key(Some(key.as_str()), existing, &empty, value);
                    } else {
                        disk_map.insert(key.clone(), value.clone());
                    }
                }
            }
        }
        (Value::Array(old_arr), Value::Array(new_arr)) => {
            if field_key == Some("user_dictionary")
                && let Value::Array(disk_arr) = disk
                && old_arr.iter().all(Value::is_string)
                && new_arr.iter().all(Value::is_string)
                && disk_arr.iter().all(Value::is_string)
            {
                // 3-way set-preserving merge for unordered string sets (`spellcheck.user_dictionary`).
                // Ordered MRU lists such as `file_menu_recent_files` overwrite cleanly in newest-first order.
                disk_arr.retain(|item| !old_arr.contains(item) || new_arr.contains(item));
                for item in new_arr {
                    if !old_arr.contains(item) && !disk_arr.contains(item) {
                        disk_arr.push(item.clone());
                    }
                }
            } else {
                *disk = new.clone();
            }
        }
        (Value::Null, Value::String(new_s)) => {
            if let Value::String(disk_s) = disk
                && let (Ok(mut disk_obj), Ok(new_obj)) = (
                    serde_json::from_str::<Value>(disk_s),
                    serde_json::from_str::<Value>(new_s),
                )
                && disk_obj.is_object()
                && new_obj.is_object()
            {
                let old_empty = Value::Object(serde_json::Map::new());
                merge_fields_with_key(field_key, &mut disk_obj, &old_empty, &new_obj);
                if let Ok(reencoded) = serde_json::to_string(&disk_obj) {
                    *disk_s = reencoded;
                    return;
                }
            }
            *disk = new.clone();
        }
        (Value::String(old_s), Value::String(new_s)) => {
            if let Value::String(disk_s) = disk
                && let (Ok(mut disk_obj), Ok(old_obj), Ok(new_obj)) = (
                    serde_json::from_str::<Value>(disk_s),
                    serde_json::from_str::<Value>(old_s),
                    serde_json::from_str::<Value>(new_s),
                )
                && disk_obj.is_object()
                && old_obj.is_object()
                && new_obj.is_object()
            {
                merge_fields_with_key(field_key, &mut disk_obj, &old_obj, &new_obj);
                if let Ok(reencoded) = serde_json::to_string(&disk_obj) {
                    *disk_s = reencoded;
                    return;
                }
            }
            *disk = new.clone();
        }
        _ => {
            *disk = new.clone();
        }
    }
}

fn collect_touched_sub_keys(old: &Value, new: &Value, field: &str) -> Vec<String> {
    let Some(new_map) = new
        .get("ui_state")
        .and_then(|u| u.get(field))
        .and_then(Value::as_object)
    else {
        return Vec::new();
    };
    let old_map = old
        .get("ui_state")
        .and_then(|u| u.get(field))
        .and_then(Value::as_object);
    let mut touched = Vec::new();
    for (k, v) in new_map {
        if old_map.and_then(|m| m.get(k)) != Some(v) {
            touched.push(k.clone());
        }
    }
    touched
}

fn cap_recent_sub_maps(disk: &mut Value, old: &Value, new: &Value) {
    for (field, mru_key) in [
        ("recent_video_for_sub", "_recent_video_for_sub_mru"),
        (
            "recent_line_filter_for_sub",
            "_recent_line_filter_for_sub_mru",
        ),
        ("second_sub_per_file", "_second_sub_per_file_mru"),
    ] {
        let touched = collect_touched_sub_keys(old, new, field);
        let Some(ui_state) = disk.get_mut("ui_state").and_then(Value::as_object_mut) else {
            continue;
        };
        let mut mru: Vec<String> = ui_state
            .get(mru_key)
            .and_then(Value::as_array)
            .map_or_default(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                    .collect()
            });

        let Some(map) = ui_state.get_mut(field).and_then(Value::as_object_mut) else {
            ui_state.remove(mru_key);
            continue;
        };

        mru.retain(|k| map.contains_key(k));
        let mut seen = std::collections::HashSet::with_capacity(map.len());
        mru.retain(|k| seen.insert(k.clone()));

        for k in map.keys() {
            if !seen.contains(k) && !touched.contains(k) {
                mru.push(k.clone());
                seen.insert(k.clone());
            }
        }
        for k in &touched {
            if map.contains_key(k) {
                if let Some(pos) = mru.iter().position(|existing| existing == k) {
                    mru.remove(pos);
                }
                mru.push(k.clone());
            }
        }

        while map.len() > MAX_RECENT_VIDEO_FOR_SUB && !mru.is_empty() {
            let oldest = mru.remove(0);
            map.remove(&oldest);
        }

        if mru.is_empty() {
            ui_state.remove(mru_key);
        } else {
            ui_state.insert(
                mru_key.to_owned(),
                Value::Array(mru.into_iter().map(Value::String).collect()),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn preserves_unknown_nested_keys_and_merges_string_arrays_and_dialogs_json() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");

        let mut base = AppSettings::default();
        base.spellcheck.user_dictionary = vec!["alpha".to_owned()];
        base.ui_state.dialogs_json = Some(r#"{"find":"a","shift":10}"#.to_owned());
        let mut raw_val: Value = serde_json::from_str(&base.save_json().unwrap()).unwrap();
        raw_val["general"]["future_v4_flag"] = json!(true);
        fs::write(&path, serde_json::to_string_pretty(&raw_val).unwrap()).unwrap();

        // Instance A adds "beta" and changes dialogs.find; Instance B adds "gamma" and changes dialogs.shift.
        let mut inst_a = base.clone();
        inst_a.spellcheck.user_dictionary.push("beta".to_owned());
        inst_a.ui_state.dialogs_json = Some(r#"{"find":"b","shift":10}"#.to_owned());
        merge_settings_file(&path, &base, &inst_a).unwrap();

        let mut inst_b = base.clone();
        inst_b.spellcheck.user_dictionary.push("gamma".to_owned());
        inst_b.ui_state.dialogs_json = Some(r#"{"find":"a","shift":20}"#.to_owned());
        merge_settings_file(&path, &base, &inst_b).unwrap();

        let final_raw = fs::read_to_string(&path).unwrap();
        let final_val: Value = serde_json::from_str(&final_raw).unwrap();
        assert_eq!(final_val["general"]["future_v4_flag"], json!(true));
        let loaded = AppSettings::load_json(&final_raw).unwrap();
        assert_eq!(
            loaded.spellcheck.user_dictionary,
            vec!["alpha", "beta", "gamma"]
        );
        let dialogs: Value =
            serde_json::from_str(loaded.ui_state.dialogs_json.as_deref().unwrap()).unwrap();
        assert_eq!(dialogs["find"], json!("b"));
        assert_eq!(dialogs["shift"], json!(20));
    }

    #[test]
    fn merge_fields_preserves_missing_disk_object_subkeys_and_concurrent_map_updates() {
        let mut disk = json!({"a": "v2"});
        let old = json!({"a": "v1", "ext": {"keep": 1, "edit": 2}});
        let new = json!({"ext": {"keep": 1, "edit": 3}});
        merge_fields(&mut disk, &old, &new);
        // Disk concurrently modified "a" -> "v2", so deletion in old->new must not erase it.
        assert_eq!(disk["a"], json!("v2"));
        // "ext" was absent on disk, so both "keep" and "edit" must be preserved.
        assert_eq!(disk["ext"], json!({"keep": 1, "edit": 3}));
    }

    #[test]
    fn clamps_non_finite_floats_and_caps_recent_video_for_sub() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");

        let mut base = AppSettings::default();
        for i in 0..64 {
            base.ui_state
                .recent_video_for_sub
                .insert(format!("sub_{i:02}.ass"), format!("vid_{i:02}.mkv"));
        }
        merge_settings_file(&path, &base, &base).unwrap();

        let mut inst_a = base.clone();
        inst_a
            .ui_state
            .recent_video_for_sub
            .insert("z_extra_a.ass".to_owned(), "va.mkv".to_owned());
        merge_settings_file(&path, &base, &inst_a).unwrap();

        let mut inst_b = base.clone();
        inst_b
            .ui_state
            .recent_video_for_sub
            .insert("z_extra_b.ass".to_owned(), "vb.mkv".to_owned());
        inst_b.timing.adjacent_bias = f64::NAN;
        merge_settings_file(&path, &base, &inst_b).unwrap();

        let loaded = AppSettings::load_json(&fs::read_to_string(&path).unwrap()).unwrap();
        assert!(loaded.timing.adjacent_bias.is_finite());
        assert!(loaded.ui_state.recent_video_for_sub.len() <= MAX_RECENT_VIDEO_FOR_SUB);
    }

    #[test]
    fn recent_files_array_preserves_newest_first_order_across_merges() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");

        let mut base = AppSettings::default();
        let seed: Vec<serde_json::Value> = (1..=10)
            .rev()
            .map(|i| serde_json::Value::String(format!("sub_{i:02}.ass")))
            .collect();
        base.unknown.insert(
            "file_menu_recent_files".to_owned(),
            serde_json::Value::Array(seed),
        );
        merge_settings_file(&path, &base, &base).unwrap();

        let mut updated = base.clone();
        let next_list: Vec<serde_json::Value> = (2..=11)
            .rev()
            .map(|i| serde_json::Value::String(format!("sub_{i:02}.ass")))
            .collect();
        updated.unknown.insert(
            "file_menu_recent_files".to_owned(),
            serde_json::Value::Array(next_list.clone()),
        );
        merge_settings_file(&path, &base, &updated).unwrap();

        let loaded = AppSettings::load_json(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            loaded
                .unknown
                .get("file_menu_recent_files")
                .and_then(|v| v.as_array())
                .cloned(),
            Some(next_list),
            "ordered MRU recent_files must overwrite cleanly rather than unioning stale tail"
        );
    }

    #[test]
    fn g09_merges_dialogs_json_when_baseline_was_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");

        let mut base = AppSettings::default();
        base.ui_state.dialogs_json = None;
        merge_settings_file(&path, &base, &base).unwrap();

        let mut inst_a = base.clone();
        inst_a.ui_state.dialogs_json = Some(r#"{"find":"alpha"}"#.to_owned());
        merge_settings_file(&path, &base, &inst_a).unwrap();

        let mut inst_b = base.clone();
        inst_b.ui_state.dialogs_json = Some(r#"{"shift":25}"#.to_owned());
        merge_settings_file(&path, &base, &inst_b).unwrap();

        let loaded = AppSettings::load_json(&fs::read_to_string(&path).unwrap()).unwrap();
        let dialogs: Value =
            serde_json::from_str(loaded.ui_state.dialogs_json.as_deref().unwrap()).unwrap();
        assert_eq!(dialogs["find"], json!("alpha"));
        assert_eq!(dialogs["shift"], json!(25));
    }

    #[test]
    fn g20_lru_eviction_keeps_lexicographically_smallest_recent_entry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");

        let mut base = AppSettings::default();
        for i in 0..64 {
            base.ui_state
                .recent_video_for_sub
                .insert(format!("sub_{i:02}.ass"), format!("vid_{i:02}.mkv"));
        }
        // Create initial file with the 64 entries seeded.
        let mut init_base = AppSettings::default();
        merge_settings_file(&path, &init_base, &base).unwrap();
        init_base = base.clone();

        // Insert "A_newest.ass" (lexicographically smallest!) and ensure it survives capping.
        let mut updated = init_base.clone();
        updated
            .ui_state
            .recent_video_for_sub
            .insert("A_newest.ass".to_owned(), "A_vid.mkv".to_owned());
        merge_settings_file(&path, &init_base, &updated).unwrap();

        let loaded = AppSettings::load_json(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(loaded.ui_state.recent_video_for_sub.len(), 64);
        assert_eq!(
            loaded
                .ui_state
                .recent_video_for_sub
                .get("A_newest.ass")
                .map(String::as_str),
            Some("A_vid.mkv")
        );
    }

    #[test]
    fn three_way_merge_preserves_automation_reset_to_default_and_sibling_edits() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");

        let mut base = AppSettings::default();
        base.automation.trace_level = 1;
        fs::write(&path, base.save_json().unwrap()).unwrap();

        // Instance A concurrently adds an autoload dir while leaving trace_level = 1.
        let mut inst_a = base.clone();
        inst_a.automation.autoload_dirs = vec!["/opt/lua/shared".to_owned()];
        merge_settings_file(&path, &base, &inst_a).unwrap();

        // Instance B resets trace_level back to default (3), making inst_b.automation.is_default() == true!
        let mut inst_b = base.clone();
        inst_b.automation.trace_level = 3;
        assert!(inst_b.automation.is_default());
        merge_settings_file(&path, &base, &inst_b).unwrap();

        let loaded = AppSettings::load_json(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            loaded.automation.trace_level, 3,
            "3-way merge must propagate reset to default when sibling autoload_dirs was added"
        );
        assert_eq!(
            loaded.automation.autoload_dirs,
            vec!["/opt/lua/shared".to_owned()],
            "concurrent autoload_dirs edit must survive trace_level reset"
        );
    }

    #[test]
    fn w14_6b_ui_157_two_window_concurrent_second_sub_per_file_preserves_both_keys() {
        use crate::SecondSubFilePrefs;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");

        // Shared initial baseline with empty second_sub_per_file (key omitted on disk).
        let base = AppSettings::default();
        fs::write(&path, base.save_json().unwrap()).unwrap();

        let mut win_a = base.clone();
        win_a.ui_state.second_sub_per_file.insert(
            "c:/work/a.ass".to_owned(),
            SecondSubFilePrefs {
                path: Some("c:/work/a.en.srt".to_owned()),
                editable: false,
                show_column: true,
                ..SecondSubFilePrefs::default()
            },
        );
        merge_settings_file(&path, &base, &win_a).unwrap();

        let mut win_b = base.clone();
        win_b.ui_state.second_sub_per_file.insert(
            "c:/work/b.ass".to_owned(),
            SecondSubFilePrefs {
                mkv_path: Some("c:/work/b.mkv".to_owned()),
                mkv_track: Some(2),
                editable: true,
                show_column: true,
                ..SecondSubFilePrefs::default()
            },
        );
        merge_settings_file(&path, &base, &win_b).unwrap();

        let loaded = AppSettings::load_json(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(loaded.ui_state.second_sub_per_file.len(), 2);
        assert!(
            loaded
                .ui_state
                .second_sub_per_file
                .contains_key("c:/work/a.ass")
        );
        assert!(
            loaded
                .ui_state
                .second_sub_per_file
                .contains_key("c:/work/b.ass")
        );
    }
}
