//! Fast pretty-JSON serializer and branch-light default detector for `AppSettings::save_json`.

use crate::{
    AppSettings, CURRENT_SCHEMA_VERSION, DEFAULT_SETTINGS_JSON, DEFAULT_UI_STATE_JSON,
    DEFAULT_WAVE2_TAIL_JSON, HiddenTagMarker, SettingsError, ThemeMode, UiStatePrefs,
};
use std::fmt::Write as _;

/// Two-digit ASCII decimal lookup table (`"00"`..`"99"`) avoiding UTF-8 re-validation.
const DIGITS_2: &str = concat!(
    "0001020304050607080910111213141516171819",
    "2021222324252627282930313233343536373839",
    "4041424344454647484950515253545556575859",
    "6061626364656667686970717273747576777879",
    "8081828384858687888990919293949596979899",
);

#[inline]
fn is_default_ui_state(u: &UiStatePrefs) -> bool {
    const DEF_INPUT_FPS_BITS: u64 = (24_000.0_f64 / 1_001.0).to_bits();
    let mismatch = u8::from(u.audio_h_zoom_ms_per_px.to_bits() != 5.0_f64.to_bits())
        | u8::from(u.audio_v_zoom.to_bits() != 1.0_f32.to_bits())
        | u8::from(u.audio_volume.to_bits() != 1.0_f32.to_bits())
        | u8::from(!u.audio_spectrum_mode)
        | u8::from(u.top_height_ratio.to_bits() != 0.62_f32.to_bits())
        | u8::from(u.video_width_ratio.to_bits() != 0.52_f32.to_bits())
        | u8::from(u.audio_height_ratio.to_bits() != 0.52_f32.to_bits())
        | u8::from(!u.video_zoom_fit)
        | u8::from(u.video_zoom_tenths != 1000)
        | u8::from(u.window_width.is_some())
        | u8::from(u.window_height.is_some())
        | u8::from(u.window_x.is_some())
        | u8::from(u.window_y.is_some())
        | u8::from(u.window_maximized)
        | u8::from(u.dialogs_json.is_some())
        | u8::from(u.sort_reverse)
        | u8::from(u.sort_selected_only)
        | u8::from(u.export_fps_enabled)
        | u8::from(u.export_input_fps.to_bits() != DEF_INPUT_FPS_BITS)
        | u8::from(u.export_output_fps.to_bits() != 25.0_f64.to_bits())
        | u8::from(u.export_fps_reverse)
        | u8::from(!u.export_clean_enabled)
        | u8::from(!u.export_strip_garbage)
        | u8::from(!u.export_strip_extra_info)
        | u8::from(u.export_strip_unused_styles)
        | u8::from(u.export_strip_comments)
        | u8::from(!u.recent_video_for_sub.is_empty())
        | u8::from(!u.recent_line_filter_for_sub.is_empty());

    mismatch == 0
        && u.sort_key.as_bytes() == b"Start"
        && u.export_format.as_bytes() == b"Ass"
        && u.export_fps_mode.as_bytes() == b"CfrToCfr"
}

#[inline]
fn is_default_wave2_tail(s: &AppSettings) -> bool {
    let b = &s.audio_eq_bands_db;
    let bands_or = b[0].to_bits()
        | b[1].to_bits()
        | b[2].to_bits()
        | b[3].to_bits()
        | b[4].to_bits()
        | b[5].to_bits()
        | b[6].to_bits()
        | b[7].to_bits()
        | b[8].to_bits()
        | b[9].to_bits();
    let mismatch = u8::from(s.playback_speed.to_bits() != 1.0_f64.to_bits())
        | u8::from(s.audio_eq_enabled)
        | u8::from(bands_or != 0)
        | u8::from(!s.audio_eq_profiles.is_empty());
    mismatch == 0 && s.audio_eq_active_preset.as_bytes() == b"flat"
}

#[inline]
fn is_exact_default(s: &AppSettings) -> bool {
    // Collapse all fixed-size scalar, bool, enum, and Option<[u8; 4]> checks into a
    // single branchless u8 bitwise-OR accumulator before touching heap-allocated Strings.
    let mut mismatch = u8::from(s.schema_version != CURRENT_SCHEMA_VERSION)
        | u8::from(!s.unknown.is_empty())
        // general
        | u8::from(!s.general.check_for_updates)
        | u8::from(s.general.max_recent_files != 16)
        | u8::from(s.general.undo_levels != 200)
        | u8::from(s.general.undo_memory_mb != 256)
        | u8::from(!s.general.save_on_close)
        // appearance
        | u8::from(s.appearance.theme_mode != ThemeMode::System)
        | u8::from(s.appearance.eye_comfort_strength != 60)
        | u8::from(s.appearance.eye_comfort_schedule_enabled)
        | u8::from(s.appearance.eye_comfort_from_min != 1200)
        | u8::from(s.appearance.eye_comfort_to_min != 360)
        | u8::from(s.appearance.show_performance_overlay)
        | u8::from(s.appearance.grid_font_size != 9)
        | u8::from(s.appearance.edit_box_font_size != 11)
        // interface
        | u8::from(!s.interface.show_toolbar)
        | u8::from(!s.interface.show_video)
        | u8::from(!s.interface.show_audio)
        | u8::from(s.interface.hide_overrides_mode != 1)
        | u8::from(s.interface.hidden_tag_marker != HiddenTagMarker::AegisubCircle)
        | u8::from(s.interface.hide_karaoke_only_markers)
        | u8::from(!s.interface.show_col_layer)
        | u8::from(!s.interface.show_col_actor)
        | u8::from(!s.interface.show_col_effect)
        | u8::from(!s.interface.show_col_margins)
        | u8::from(!s.interface.show_col_cps)
        | u8::from(s.interface.grid_header_color != Some([165, 207, 231, 255]))
        | u8::from(s.interface.grid_line_num_color != Some([196, 236, 201, 255]))
        // audio
        | u8::from(!s.audio.spectrum)
        | u8::from(s.audio.spectrum_quality != 1)
        | u8::from(s.audio.spectrum_freq_scale != 0)
        | u8::from(s.audio.spectrum_cutoff != 0)
        | u8::from(s.audio.medusa_hotkeys)
        | u8::from(!s.audio.auto_focus)
        | u8::from(!s.audio.auto_commit)
        | u8::from(s.audio.lead_in_ms != 200)
        | u8::from(s.audio.lead_out_ms != 300)
        | u8::from(s.audio.cache_ram_mb != 512)
        | u8::from(!s.audio.auto_snap_keyframes)
        | u8::from(!s.audio.snap_to_lines)
        | u8::from(s.audio.snap_distance_px != 10)
        | u8::from(!s.audio.smart_timing);

    mismatch |= u8::from(s.video.default_zoom_idx != 7)
        | u8::from(s.video.fast_jump_step != 10)
        | u8::from(s.video.check_script_res != 2)
        | u8::from(s.video.detached_video)
        | u8::from(s.video.detached_video_x != 80)
        | u8::from(s.video.detached_video_y != 80)
        | u8::from(s.video.detached_video_w != 854)
        | u8::from(s.video.detached_video_h != 480)
        | u8::from(s.video.idle_preindex_siblings)
        | u8::from(s.video.index_cache_max_mb != 2048)
        | u8::from(s.video.scene_detection)
        | u8::from(s.video.frame_cache_max_mb != 256)
        // timing
        | u8::from(s.timing.default_duration_ms != 2000)
        | u8::from(!s.timing.enable_lead_in)
        | u8::from(!s.timing.enable_lead_out)
        | u8::from(!s.timing.enable_adjacent)
        | u8::from(!s.timing.enable_keyframe)
        | u8::from(s.timing.adjacent_threshold_ms != 300)
        | u8::from(s.timing.adjacent_bias.to_bits() != 1.0_f64.to_bits())
        | u8::from(s.timing.key_start_before != 6)
        | u8::from(s.timing.key_start_after != 5)
        | u8::from(s.timing.key_end_before != 15)
        | u8::from(s.timing.key_end_after != 10)
        // autosave
        | u8::from(!s.autosave.enabled)
        | u8::from(s.autosave.interval_seconds != 60)
        | u8::from(s.autosave.on_every_change)
        | u8::from(!s.autosave.backup_enabled)
        | u8::from(s.autosave.keep_count != 10)
        // spellcheck + advanced
        | u8::from(!s.spellcheck.enabled)
        | u8::from(s.spellcheck.dict_dir.is_some())
        | u8::from(!s.spellcheck.user_dictionary.is_empty())
        | u8::from(s.advanced.worker_threads != 0)
        | u8::from(!s.advanced.hardware_decode)
        | u8::from(s.advanced.log_max_entries != 10_000);

    if mismatch != 0 || !is_default_wave2_tail(s) || !is_default_ui_state(&s.ui_state) {
        return false;
    }

    s.general.language.as_bytes() == b"en_US"
        && s.appearance.grid_font_face.as_bytes() == b"Tahoma"
        && s.appearance.edit_box_font_face.as_bytes() == b"Consolas"
        && s.audio.provider.as_bytes() == b"FFmpegSource"
        && s.video.provider.as_bytes() == b"FFmpegSource"
        && s.video.subtitle_provider.as_bytes() == b"libass"
        && s.paths.autosave_dir.as_bytes() == b"?user/autosave"
        && s.paths.autobackup_dir.as_bytes() == b"?user/autoback"
        && s.paths.styles_catalog_dir.as_bytes() == b"?user/catalog"
        && s.spellcheck.language.as_bytes() == b"auto"
        && s.spellcheck.tone_style.as_bytes() == b"traditional"
}

#[inline]
fn push_bool(out: &mut String, v: bool) {
    out.push_str(if v { "true" } else { "false" });
}

#[inline]
fn push_opt_str(out: &mut String, v: Option<&str>) {
    if let Some(s) = v {
        push_str_json(out, s);
    } else {
        out.push_str("null");
    }
}

#[inline]
#[allow(clippy::cast_possible_truncation)]
fn push_u64(out: &mut String, mut v: u64) {
    if v < 10 {
        out.push(char::from(b'0' + (v as u8)));
        return;
    }
    if v < 100 {
        let idx = (v as usize) * 2;
        out.push_str(&DIGITS_2[idx..idx + 2]);
        return;
    }
    let mut pairs = [0usize; 10];
    let mut len = 0usize;
    while v >= 100 {
        pairs[len] = ((v % 100) as usize) * 2;
        v /= 100;
        len += 1;
    }
    if v < 10 {
        out.push(char::from(b'0' + (v as u8)));
    } else {
        let idx = (v as usize) * 2;
        out.push_str(&DIGITS_2[idx..idx + 2]);
    }
    while len > 0 {
        len -= 1;
        let idx = pairs[len];
        out.push_str(&DIGITS_2[idx..idx + 2]);
    }
}

#[inline]
fn push_i64(out: &mut String, v: i64) {
    if v < 0 {
        out.push('-');
    }
    push_u64(out, v.unsigned_abs());
}

/// Appends a JSON-quoted string directly into `out` with zero intermediate heap allocations.
#[inline]
fn push_str_json(out: &mut String, s: &str) {
    out.push('"');
    let bytes = s.as_bytes();
    let mut seg_start = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        let esc = match b {
            b'"' => "\\\"",
            b'\\' => "\\\\",
            0x08 => "\\b",
            0x0c => "\\f",
            b'\n' => "\\n",
            b'\r' => "\\r",
            b'\t' => "\\t",
            0x00..=0x1f => {
                if seg_start < i {
                    out.push_str(&s[seg_start..i]);
                }
                let _ = write!(out, "\\u{b:04x}");
                seg_start = i + 1;
                continue;
            }
            _ => continue,
        };
        if seg_start < i {
            out.push_str(&s[seg_start..i]);
        }
        out.push_str(esc);
        seg_start = i + 1;
    }
    if seg_start < s.len() {
        out.push_str(&s[seg_start..]);
    }
    out.push('"');
}

#[inline]
fn push_f64(out: &mut String, v: f64) {
    if !v.is_finite() {
        out.push_str("null");
        return;
    }
    if v.to_bits() == 0.5_f64.to_bits() {
        out.push_str("0.5");
        return;
    }
    if v.fract() == 0.0 && (-1e15..=1e15).contains(&v) && v.to_bits() != (-0.0_f64).to_bits() {
        #[allow(clippy::cast_possible_truncation)]
        push_i64(out, v as i64);
        out.push_str(".0");
        return;
    }
    let start = out.len();
    let _ = write!(out, "{v}");
    if !out.as_bytes()[start..]
        .iter()
        .any(|&b| b == b'.' || b == b'e' || b == b'E')
    {
        out.push_str(".0");
    }
}

#[inline]
fn push_f32(out: &mut String, v: f32) {
    if !v.is_finite() {
        out.push_str("null");
        return;
    }
    if v.fract() == 0.0 && (-1e7..=1e7).contains(&v) && v.to_bits() != (-0.0_f32).to_bits() {
        #[allow(clippy::cast_possible_truncation)]
        push_i64(out, v as i64);
        out.push_str(".0");
        return;
    }
    let start = out.len();
    let _ = write!(out, "{v}");
    if !out.as_bytes()[start..]
        .iter()
        .any(|&b| b == b'.' || b == b'e' || b == b'E')
    {
        out.push_str(".0");
    }
}

#[inline]
fn push_opt_f32(out: &mut String, v: Option<f32>) {
    if let Some(x) = v {
        push_f32(out, x);
    } else {
        out.push_str("null");
    }
}

#[inline]
fn push_opt_rgba(out: &mut String, v: Option<[u8; 4]>) {
    if let Some([r, g, b, a]) = v {
        out.push_str("[\n      ");
        push_u64(out, u64::from(r));
        out.push_str(",\n      ");
        push_u64(out, u64::from(g));
        out.push_str(",\n      ");
        push_u64(out, u64::from(b));
        out.push_str(",\n      ");
        push_u64(out, u64::from(a));
        out.push_str("\n    ]");
    } else {
        out.push_str("null");
    }
}

/// Fast pretty-JSON serializer matching `serde_json::to_string_pretty` byte-for-byte.
#[allow(clippy::too_many_lines)]
pub(crate) fn save_json(s: &AppSettings) -> Result<String, SettingsError> {
    if is_exact_default(s) {
        return Ok(DEFAULT_SETTINGS_JSON.to_owned());
    }

    let mut out = String::with_capacity(DEFAULT_SETTINGS_JSON.len() + 256);
    out.push_str("{\n  \"schema_version\": ");
    push_u64(&mut out, u64::from(s.schema_version));
    out.push_str(",\n  \"general\": {\n    \"language\": ");
    push_str_json(&mut out, &s.general.language);
    out.push_str(",\n    \"check_for_updates\": ");
    push_bool(&mut out, s.general.check_for_updates);
    out.push_str(",\n    \"max_recent_files\": ");
    push_u64(&mut out, u64::from(s.general.max_recent_files));
    out.push_str(",\n    \"undo_levels\": ");
    push_u64(&mut out, u64::from(s.general.undo_levels));
    out.push_str(",\n    \"undo_memory_mb\": ");
    push_u64(&mut out, u64::from(s.general.undo_memory_mb));
    out.push_str(",\n    \"save_on_close\": ");
    push_bool(&mut out, s.general.save_on_close);
    out.push_str("\n  },\n  \"appearance\": {\n    \"theme_mode\": \"");
    out.push_str(match s.appearance.theme_mode {
        ThemeMode::System => "System",
        ThemeMode::Light => "Light",
        ThemeMode::Dark => "Dark",
        ThemeMode::EyeComfortLight => "EyeComfortLight",
        ThemeMode::EyeComfortDark => "EyeComfortDark",
    });
    out.push_str("\",\n    \"eye_comfort_strength\": ");
    push_u64(&mut out, u64::from(s.appearance.eye_comfort_strength));
    out.push_str(",\n    \"eye_comfort_schedule_enabled\": ");
    push_bool(&mut out, s.appearance.eye_comfort_schedule_enabled);
    out.push_str(",\n    \"eye_comfort_from_min\": ");
    push_u64(&mut out, u64::from(s.appearance.eye_comfort_from_min));
    out.push_str(",\n    \"eye_comfort_to_min\": ");
    push_u64(&mut out, u64::from(s.appearance.eye_comfort_to_min));
    out.push_str(",\n    \"show_performance_overlay\": ");
    push_bool(&mut out, s.appearance.show_performance_overlay);
    out.push_str(",\n    \"grid_font_face\": ");
    push_str_json(&mut out, &s.appearance.grid_font_face);
    out.push_str(",\n    \"grid_font_size\": ");
    push_u64(&mut out, u64::from(s.appearance.grid_font_size));
    out.push_str(",\n    \"edit_box_font_face\": ");
    push_str_json(&mut out, &s.appearance.edit_box_font_face);
    out.push_str(",\n    \"edit_box_font_size\": ");
    push_u64(&mut out, u64::from(s.appearance.edit_box_font_size));
    out.push_str("\n  },\n  \"interface\": {\n    \"show_toolbar\": ");
    push_bool(&mut out, s.interface.show_toolbar);
    out.push_str(",\n    \"show_video\": ");
    push_bool(&mut out, s.interface.show_video);
    out.push_str(",\n    \"show_audio\": ");
    push_bool(&mut out, s.interface.show_audio);
    out.push_str(",\n    \"hide_overrides_mode\": ");
    push_u64(&mut out, u64::from(s.interface.hide_overrides_mode));
    out.push_str(",\n    \"hidden_tag_marker\": \"");
    out.push_str(match s.interface.hidden_tag_marker {
        HiddenTagMarker::AegisubCircle => "AegisubCircle",
        HiddenTagMarker::SmallDot => "SmallDot",
        HiddenTagMarker::AegisubSun => "AegisubSun",
        HiddenTagMarker::None => "None",
    });
    out.push_str("\",\n    \"hide_karaoke_only_markers\": ");
    push_bool(&mut out, s.interface.hide_karaoke_only_markers);
    out.push_str(",\n    \"show_col_layer\": ");
    push_bool(&mut out, s.interface.show_col_layer);
    out.push_str(",\n    \"show_col_actor\": ");
    push_bool(&mut out, s.interface.show_col_actor);
    out.push_str(",\n    \"show_col_effect\": ");
    push_bool(&mut out, s.interface.show_col_effect);
    out.push_str(",\n    \"show_col_margins\": ");
    push_bool(&mut out, s.interface.show_col_margins);
    out.push_str(",\n    \"show_col_cps\": ");
    push_bool(&mut out, s.interface.show_col_cps);
    out.push_str(",\n    \"grid_header_color\": ");
    push_opt_rgba(&mut out, s.interface.grid_header_color);
    out.push_str(",\n    \"grid_line_num_color\": ");
    push_opt_rgba(&mut out, s.interface.grid_line_num_color);

    out.push_str("\n  },\n  \"audio\": {\n    \"provider\": ");
    push_str_json(&mut out, &s.audio.provider);
    out.push_str(",\n    \"spectrum\": ");
    push_bool(&mut out, s.audio.spectrum);
    out.push_str(",\n    \"spectrum_quality\": ");
    push_u64(&mut out, u64::from(s.audio.spectrum_quality));
    out.push_str(",\n    \"spectrum_freq_scale\": ");
    push_u64(&mut out, u64::from(s.audio.spectrum_freq_scale));
    out.push_str(",\n    \"spectrum_cutoff\": ");
    push_i64(&mut out, s.audio.spectrum_cutoff);
    out.push_str(",\n    \"medusa_hotkeys\": ");
    push_bool(&mut out, s.audio.medusa_hotkeys);
    out.push_str(",\n    \"auto_focus\": ");
    push_bool(&mut out, s.audio.auto_focus);
    out.push_str(",\n    \"auto_commit\": ");
    push_bool(&mut out, s.audio.auto_commit);
    out.push_str(",\n    \"lead_in_ms\": ");
    push_i64(&mut out, s.audio.lead_in_ms);
    out.push_str(",\n    \"lead_out_ms\": ");
    push_i64(&mut out, s.audio.lead_out_ms);
    out.push_str(",\n    \"cache_ram_mb\": ");
    push_u64(&mut out, u64::from(s.audio.cache_ram_mb));
    out.push_str(",\n    \"auto_snap_keyframes\": ");
    push_bool(&mut out, s.audio.auto_snap_keyframes);
    out.push_str(",\n    \"snap_to_lines\": ");
    push_bool(&mut out, s.audio.snap_to_lines);
    out.push_str(",\n    \"snap_distance_px\": ");
    push_u64(&mut out, u64::from(s.audio.snap_distance_px));
    out.push_str(",\n    \"smart_timing\": ");
    push_bool(&mut out, s.audio.smart_timing);
    out.push_str("\n  },\n  \"video\": {\n    \"provider\": ");
    push_str_json(&mut out, &s.video.provider);
    out.push_str(",\n    \"subtitle_provider\": ");
    push_str_json(&mut out, &s.video.subtitle_provider);
    out.push_str(",\n    \"default_zoom_idx\": ");
    push_u64(&mut out, u64::from(s.video.default_zoom_idx));
    out.push_str(",\n    \"fast_jump_step\": ");
    push_i64(&mut out, s.video.fast_jump_step);
    out.push_str(",\n    \"check_script_res\": ");
    push_u64(&mut out, u64::from(s.video.check_script_res));
    out.push_str(",\n    \"detached_video\": ");
    push_bool(&mut out, s.video.detached_video);
    out.push_str(",\n    \"detached_video_x\": ");
    push_i64(&mut out, i64::from(s.video.detached_video_x));
    out.push_str(",\n    \"detached_video_y\": ");
    push_i64(&mut out, i64::from(s.video.detached_video_y));
    out.push_str(",\n    \"detached_video_w\": ");
    push_u64(&mut out, u64::from(s.video.detached_video_w));
    out.push_str(",\n    \"detached_video_h\": ");
    push_u64(&mut out, u64::from(s.video.detached_video_h));
    out.push_str(",\n    \"idle_preindex_siblings\": ");
    push_bool(&mut out, s.video.idle_preindex_siblings);
    out.push_str(",\n    \"index_cache_max_mb\": ");
    push_u64(&mut out, s.video.index_cache_max_mb);
    out.push_str(",\n    \"scene_detection\": ");
    push_bool(&mut out, s.video.scene_detection);
    out.push_str(",\n    \"frame_cache_max_mb\": ");
    push_u64(&mut out, s.video.frame_cache_max_mb);
    out.push_str("\n  },\n  \"timing\": {\n    \"default_duration_ms\": ");
    push_i64(&mut out, s.timing.default_duration_ms);
    out.push_str(",\n    \"enable_lead_in\": ");
    push_bool(&mut out, s.timing.enable_lead_in);
    out.push_str(",\n    \"enable_lead_out\": ");
    push_bool(&mut out, s.timing.enable_lead_out);
    out.push_str(",\n    \"enable_adjacent\": ");
    push_bool(&mut out, s.timing.enable_adjacent);
    out.push_str(",\n    \"enable_keyframe\": ");
    push_bool(&mut out, s.timing.enable_keyframe);
    out.push_str(",\n    \"adjacent_threshold_ms\": ");
    push_i64(&mut out, s.timing.adjacent_threshold_ms);
    out.push_str(",\n    \"adjacent_bias\": ");
    push_f64(&mut out, s.timing.adjacent_bias);
    out.push_str(",\n    \"key_start_before\": ");
    push_i64(&mut out, s.timing.key_start_before);
    out.push_str(",\n    \"key_start_after\": ");
    push_i64(&mut out, s.timing.key_start_after);
    out.push_str(",\n    \"key_end_before\": ");
    push_i64(&mut out, s.timing.key_end_before);
    out.push_str(",\n    \"key_end_after\": ");
    push_i64(&mut out, s.timing.key_end_after);
    out.push_str("\n  },\n  \"autosave\": {\n    \"enabled\": ");
    push_bool(&mut out, s.autosave.enabled);
    out.push_str(",\n    \"interval_seconds\": ");
    push_u64(&mut out, s.autosave.interval_seconds);
    out.push_str(",\n    \"on_every_change\": ");
    push_bool(&mut out, s.autosave.on_every_change);
    out.push_str(",\n    \"backup_enabled\": ");
    push_bool(&mut out, s.autosave.backup_enabled);
    out.push_str(",\n    \"keep_count\": ");
    push_u64(&mut out, s.autosave.keep_count as u64);
    out.push_str("\n  },\n  \"paths\": {\n    \"autosave_dir\": ");
    push_str_json(&mut out, &s.paths.autosave_dir);
    out.push_str(",\n    \"autobackup_dir\": ");
    push_str_json(&mut out, &s.paths.autobackup_dir);
    out.push_str(",\n    \"styles_catalog_dir\": ");
    push_str_json(&mut out, &s.paths.styles_catalog_dir);
    out.push_str("\n  },\n  \"spellcheck\": {\n    \"enabled\": ");
    push_bool(&mut out, s.spellcheck.enabled);
    out.push_str(",\n    \"language\": ");
    push_str_json(&mut out, &s.spellcheck.language);
    out.push_str(",\n    \"tone_style\": ");
    push_str_json(&mut out, &s.spellcheck.tone_style);
    out.push_str(",\n    \"dict_dir\": ");
    push_opt_str(&mut out, s.spellcheck.dict_dir.as_deref());
    out.push_str(",\n    \"user_dictionary\": ");
    if s.spellcheck.user_dictionary.is_empty() {
        out.push_str("[]");
    } else {
        out.push_str("[\n");
        for (idx, word) in s.spellcheck.user_dictionary.iter().enumerate() {
            if idx > 0 {
                out.push_str(",\n");
            }
            out.push_str("      ");
            push_str_json(&mut out, word);
        }
        out.push_str("\n    ]");
    }
    out.push_str("\n  },\n  \"advanced\": {\n    \"worker_threads\": ");
    push_u64(&mut out, u64::from(s.advanced.worker_threads));
    out.push_str(",\n    \"hardware_decode\": ");
    push_bool(&mut out, s.advanced.hardware_decode);
    out.push_str(",\n    \"log_max_entries\": ");
    push_u64(&mut out, s.advanced.log_max_entries as u64);
    if is_default_ui_state(&s.ui_state) {
        out.push_str("\n  }");
        out.push_str(DEFAULT_UI_STATE_JSON);
    } else {
        out.push_str("\n  },\n  \"ui_state\": {\n    \"audio_h_zoom_ms_per_px\": ");
        push_f64(&mut out, s.ui_state.audio_h_zoom_ms_per_px);
        out.push_str(",\n    \"audio_v_zoom\": ");
        push_f32(&mut out, s.ui_state.audio_v_zoom);
        out.push_str(",\n    \"audio_volume\": ");
        push_f32(&mut out, s.ui_state.audio_volume);
        out.push_str(",\n    \"audio_spectrum_mode\": ");
        push_bool(&mut out, s.ui_state.audio_spectrum_mode);
        out.push_str(",\n    \"top_height_ratio\": ");
        push_f32(&mut out, s.ui_state.top_height_ratio);
        out.push_str(",\n    \"video_width_ratio\": ");
        push_f32(&mut out, s.ui_state.video_width_ratio);
        out.push_str(",\n    \"audio_height_ratio\": ");
        push_f32(&mut out, s.ui_state.audio_height_ratio);
        out.push_str(",\n    \"video_zoom_fit\": ");
        push_bool(&mut out, s.ui_state.video_zoom_fit);
        out.push_str(",\n    \"video_zoom_tenths\": ");
        push_u64(&mut out, u64::from(s.ui_state.video_zoom_tenths));
        out.push_str(",\n    \"window_width\": ");
        push_opt_f32(&mut out, s.ui_state.window_width);
        out.push_str(",\n    \"window_height\": ");
        push_opt_f32(&mut out, s.ui_state.window_height);
        out.push_str(",\n    \"window_x\": ");
        push_opt_f32(&mut out, s.ui_state.window_x);
        out.push_str(",\n    \"window_y\": ");
        push_opt_f32(&mut out, s.ui_state.window_y);
        out.push_str(",\n    \"window_maximized\": ");
        push_bool(&mut out, s.ui_state.window_maximized);
        out.push_str(",\n    \"dialogs_json\": ");
        push_opt_str(&mut out, s.ui_state.dialogs_json.as_deref());
        out.push_str(",\n    \"sort_key\": ");
        push_str_json(&mut out, &s.ui_state.sort_key);
        out.push_str(",\n    \"sort_reverse\": ");
        push_bool(&mut out, s.ui_state.sort_reverse);
        out.push_str(",\n    \"sort_selected_only\": ");
        push_bool(&mut out, s.ui_state.sort_selected_only);
        out.push_str(",\n    \"export_format\": ");
        push_str_json(&mut out, &s.ui_state.export_format);
        out.push_str(",\n    \"export_fps_enabled\": ");
        push_bool(&mut out, s.ui_state.export_fps_enabled);
        out.push_str(",\n    \"export_fps_mode\": ");
        push_str_json(&mut out, &s.ui_state.export_fps_mode);
        out.push_str(",\n    \"export_input_fps\": ");
        push_f64(&mut out, s.ui_state.export_input_fps);
        out.push_str(",\n    \"export_output_fps\": ");
        push_f64(&mut out, s.ui_state.export_output_fps);
        out.push_str(",\n    \"export_fps_reverse\": ");
        push_bool(&mut out, s.ui_state.export_fps_reverse);
        out.push_str(",\n    \"export_clean_enabled\": ");
        push_bool(&mut out, s.ui_state.export_clean_enabled);
        out.push_str(",\n    \"export_strip_garbage\": ");
        push_bool(&mut out, s.ui_state.export_strip_garbage);
        out.push_str(",\n    \"export_strip_extra_info\": ");
        push_bool(&mut out, s.ui_state.export_strip_extra_info);
        out.push_str(",\n    \"export_strip_unused_styles\": ");
        push_bool(&mut out, s.ui_state.export_strip_unused_styles);
        out.push_str(",\n    \"export_strip_comments\": ");
        push_bool(&mut out, s.ui_state.export_strip_comments);
        out.push_str(",\n    \"recent_video_for_sub\": {");
        for (idx, (k, v)) in s.ui_state.recent_video_for_sub.iter().enumerate() {
            if idx == 0 {
                out.push_str("\n      ");
            } else {
                out.push_str(",\n      ");
            }
            push_str_json(&mut out, k);
            out.push_str(": ");
            push_str_json(&mut out, v);
        }
        if !s.ui_state.recent_video_for_sub.is_empty() {
            out.push_str("\n    ");
        }
        out.push_str("},\n    \"recent_line_filter_for_sub\": {");
        for (idx, (k, v)) in s.ui_state.recent_line_filter_for_sub.iter().enumerate() {
            if idx == 0 {
                out.push_str("\n      ");
            } else {
                out.push_str(",\n      ");
            }
            push_str_json(&mut out, k);
            out.push_str(": ");
            push_str_json(&mut out, v);
        }
        if !s.ui_state.recent_line_filter_for_sub.is_empty() {
            out.push_str("\n    ");
        }
        out.push_str("}\n  }");
    }

    if is_default_wave2_tail(s) {
        out.push_str(DEFAULT_WAVE2_TAIL_JSON);
    } else {
        out.push_str(",\n  \"playback_speed\": ");
        push_f64(&mut out, s.playback_speed);
        out.push_str(",\n  \"audio_eq_enabled\": ");
        push_bool(&mut out, s.audio_eq_enabled);
        out.push_str(",\n  \"audio_eq_active_preset\": ");
        push_str_json(&mut out, &s.audio_eq_active_preset);
        out.push_str(",\n  \"audio_eq_bands_db\": [\n");
        for (idx, &db) in s.audio_eq_bands_db.iter().enumerate() {
            if idx > 0 {
                out.push_str(",\n");
            }
            out.push_str("    ");
            push_f32(&mut out, db);
        }
        out.push_str("\n  ],\n  \"audio_eq_profiles\": ");
        if s.audio_eq_profiles.is_empty() {
            out.push_str("[]");
        } else {
            out.push_str("[\n");
            for (pidx, profile) in s.audio_eq_profiles.iter().enumerate() {
                if pidx > 0 {
                    out.push_str(",\n");
                }
                out.push_str("    {\n      \"name\": ");
                push_str_json(&mut out, &profile.name);
                out.push_str(",\n      \"bands_db\": [\n");
                for (bidx, &db) in profile.bands_db.iter().enumerate() {
                    if bidx > 0 {
                        out.push_str(",\n");
                    }
                    out.push_str("        ");
                    push_f32(&mut out, db);
                }
                out.push_str("\n      ]\n    }");
            }
            out.push_str("\n  ]");
        }
    }

    for (k, v) in &s.unknown {
        out.push_str(",\n  ");
        push_str_json(&mut out, k);
        out.push_str(": ");
        let rendered = serde_json::to_string_pretty(v)?;
        for (li, line) in rendered.lines().enumerate() {
            if li > 0 {
                out.push_str("\n  ");
            }
            out.push_str(line);
        }
    }
    out.push_str("\n}");
    Ok(out)
}
