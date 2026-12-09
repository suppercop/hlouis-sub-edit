//! Zero-buffering byte-slice fast path for `AppSettings::load_json`.
//! Returns `None` on any backslash escape, unknown key, or unusual syntax so the caller falls
//! back to `serde_json::from_str` with 100% identical semantics and error reporting.

use crate::{
    AdvancedPrefs, AppSettings, AppearancePrefs, AudioEqProfile, AudioPrefs, AutomationPrefs,
    AutosavePrefs, CURRENT_SCHEMA_VERSION, DEFAULT_SETTINGS_JSON, DEFAULT_UI_STATE_JSON,
    DEFAULT_WAVE2_TAIL_JSON, DeinterlaceMode, GeneralPrefs, HdrDisplayMode, HiddenTagMarker,
    InterfacePrefs, LinkedFilesMode, PathsPrefs, SpatialSoundMode, SpellcheckPrefs, ThemeMode,
    TimingPrefs, UiStatePrefs, VideoPrefs,
};
use serde_json::Map;
use std::collections::BTreeMap;

struct Scanner<'a> {
    src: &'a str,
    b: &'a [u8],
    pos: usize,
}

impl<'a> Scanner<'a> {
    #[inline]
    const fn new(s: &'a str) -> Self {
        Self {
            src: s,
            b: s.as_bytes(),
            pos: 0,
        }
    }

    #[inline]
    fn skip_ws(&mut self) {
        let b = self.b;
        let mut p = self.pos;
        while p < b.len() {
            let c = b[p];
            if c == b' ' || c == b'\n' || c == b'\r' || c == b'\t' {
                p += 1;
            } else {
                break;
            }
        }
        self.pos = p;
    }

    #[inline]
    fn eat(&mut self, ch: u8) -> bool {
        self.skip_ws();
        if self.pos < self.b.len() && self.b[self.pos] == ch {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    #[inline]
    fn peek(&mut self) -> Option<u8> {
        self.skip_ws();
        self.b.get(self.pos).copied()
    }

    /// Single-pass plain unescaped JSON string slice (returns `None` on `\` or control chars).
    #[inline]
    fn str_slice(&mut self) -> Option<&'a str> {
        self.skip_ws();
        let b = self.b;
        let mut p = self.pos;
        if p >= b.len() || b[p] != b'"' {
            return None;
        }
        p += 1;
        let start = p;
        while p < b.len() {
            let c = b[p];
            if c == b'"' {
                self.pos = p + 1;
                return Some(&self.src[start..p]);
            }
            if c == b'\\' || c < 0x20 {
                return None;
            }
            p += 1;
        }
        None
    }

    #[inline]
    fn set_string(&mut self, dst: &mut String) -> Option<()> {
        let s = self.str_slice()?;
        s.clone_into(dst);
        Some(())
    }

    #[inline]
    fn parse_opt_string(&mut self, dst: &mut Option<String>) -> Option<()> {
        self.skip_ws();
        let rest = self.b.get(self.pos..)?;
        if rest.len() >= 4 && &rest[..4] == b"null" {
            self.pos += 4;
            *dst = None;
            return Some(());
        }
        *dst = Some(self.str_slice()?.to_owned());
        Some(())
    }

    #[inline]
    fn bool_val(&mut self) -> Option<bool> {
        self.skip_ws();
        let rest = self.b.get(self.pos..)?;
        match *rest.first()? {
            b't' if rest.len() >= 4 && &rest[..4] == b"true" => {
                self.pos += 4;
                Some(true)
            }
            b'f' if rest.len() >= 5 && &rest[..5] == b"false" => {
                self.pos += 5;
                Some(false)
            }
            _ => None,
        }
    }

    #[inline]
    fn u64_val(&mut self) -> Option<u64> {
        self.skip_ws();
        self.u64_val_no_ws()
    }

    #[inline]
    fn u64_val_no_ws(&mut self) -> Option<u64> {
        let b = self.b;
        let mut p = self.pos;
        if p >= b.len() {
            return None;
        }
        let d0 = b[p].wrapping_sub(b'0');
        if d0 >= 10 {
            return None;
        }
        let mut v = u64::from(d0);
        p += 1;
        // RFC 8259 forbids leading zeros on multi-digit integers.
        if d0 == 0 && p < b.len() && b[p].is_ascii_digit() {
            return None;
        }
        while p < b.len() {
            let d = b[p].wrapping_sub(b'0');
            if d >= 10 {
                break;
            }
            v = v.checked_mul(10)?.checked_add(u64::from(d))?;
            p += 1;
        }
        self.pos = p;
        Some(v)
    }

    #[inline]
    fn i64_val(&mut self) -> Option<i64> {
        self.skip_ws();
        let neg = if self.pos < self.b.len() && self.b[self.pos] == b'-' {
            self.pos += 1;
            true
        } else {
            false
        };
        let u = self.u64_val_no_ws()?;
        if neg {
            i64::try_from(u).ok().and_then(i64::checked_neg)
        } else {
            i64::try_from(u).ok()
        }
    }

    #[inline]
    fn json_number_slice(&mut self) -> Option<&'a str> {
        self.skip_ws();
        let b = self.b;
        let start = self.pos;
        let mut p = start;
        if p < b.len() && b[p] == b'-' {
            p += 1;
        }
        if p >= b.len() {
            return None;
        }
        match b[p] {
            b'0' => {
                p += 1;
                if p < b.len() && b[p].is_ascii_digit() {
                    return None;
                }
            }
            b'1'..=b'9' => {
                p += 1;
                while p < b.len() && b[p].is_ascii_digit() {
                    p += 1;
                }
            }
            _ => return None,
        }
        if p < b.len() && b[p] == b'.' {
            p += 1;
            let frac_start = p;
            while p < b.len() && b[p].is_ascii_digit() {
                p += 1;
            }
            if p == frac_start {
                return None;
            }
        }
        if p < b.len() && (b[p] == b'e' || b[p] == b'E') {
            p += 1;
            if p < b.len() && (b[p] == b'+' || b[p] == b'-') {
                p += 1;
            }
            let exp_start = p;
            while p < b.len() && b[p].is_ascii_digit() {
                p += 1;
            }
            if p == exp_start {
                return None;
            }
        }
        self.pos = p;
        Some(&self.src[start..p])
    }

    #[inline]
    fn f64_val(&mut self) -> Option<f64> {
        let s = self.json_number_slice()?;
        match s {
            "0.0" | "0" => Some(0.0),
            "0.5" => Some(0.5),
            "0.75" => Some(0.75),
            "1.0" | "1" => Some(1.0),
            "1.25" => Some(1.25),
            "1.5" => Some(1.5),
            "2.0" | "2" => Some(2.0),
            "5.0" => Some(5.0),
            "25.0" => Some(25.0),
            _ => s.parse::<f64>().ok().filter(|v| v.is_finite()),
        }
    }

    #[inline]
    fn f32_val(&mut self) -> Option<f32> {
        let s = self.json_number_slice()?;
        match s {
            "0.0" | "0" => Some(0.0),
            "1.0" | "1" => Some(1.0),
            "0.62" => Some(0.62),
            "0.52" => Some(0.52),
            _ => s.parse::<f32>().ok().filter(|v| v.is_finite()),
        }
    }

    #[inline]
    fn parse_opt_f32(&mut self, dst: &mut Option<f32>) -> Option<()> {
        self.skip_ws();
        let rest = self.b.get(self.pos..)?;
        if rest.len() >= 4 && &rest[..4] == b"null" {
            self.pos += 4;
            *dst = None;
            return Some(());
        }
        *dst = Some(self.f32_val()?);
        Some(())
    }

    fn parse_f32_array<const N: usize>(&mut self, dst: &mut [f32; N]) -> Option<()> {
        if !self.eat(b'[') {
            return None;
        }
        for (i, slot) in dst.iter_mut().enumerate() {
            if i > 0 && !self.eat(b',') {
                return None;
            }
            *slot = self.f32_val()?;
        }
        if !self.eat(b']') {
            return None;
        }
        Some(())
    }

    #[inline]
    fn parse_opt_f32_array_12(&mut self, dst: &mut Option<[f32; 12]>) -> Option<()> {
        self.skip_ws();
        let rest = self.b.get(self.pos..)?;
        if rest.len() >= 4 && &rest[..4] == b"null" {
            self.pos += 4;
            *dst = None;
            return Some(());
        }
        let mut arr = [0.0f32; 12];
        self.parse_f32_array(&mut arr)?;
        *dst = Some(arr);
        Some(())
    }

    fn parse_eq_profiles(&mut self, dst: &mut Vec<AudioEqProfile>) -> Option<()> {
        if !self.eat(b'[') {
            return None;
        }
        dst.clear();
        if self.eat(b']') {
            return Some(());
        }
        loop {
            let mut name: Option<String> = None;
            let mut bands: Option<[f32; 10]> = None;
            let mut seen = 0u32;
            self.object(|k, s| {
                match k {
                    "name" => {
                        mark_seen(&mut seen, 0)?;
                        name = Some(s.str_slice()?.to_owned());
                    }
                    "bands_db" => {
                        mark_seen(&mut seen, 1)?;
                        let mut arr = [0.0f32; 10];
                        s.parse_f32_array(&mut arr)?;
                        bands = Some(arr);
                    }
                    _ => return None,
                }
                Some(())
            })?;
            dst.push(AudioEqProfile {
                name: name?,
                bands_db: bands?,
            });
            self.skip_ws();
            let c = *self.b.get(self.pos)?;
            self.pos += 1;
            if c == b',' {
                continue;
            }
            if c == b']' {
                return Some(());
            }
            return None;
        }
    }

    fn parse_string_map(&mut self, dst: &mut BTreeMap<String, String>) -> Option<()> {
        dst.clear();
        self.object(|k, s| {
            let v = s.str_slice()?;
            dst.insert(k.to_owned(), v.to_owned());
            Some(())
        })
    }

    fn parse_opt_rgba(&mut self, dst: &mut Option<[u8; 4]>) -> Option<()> {
        self.skip_ws();
        let rest = self.b.get(self.pos..)?;
        if rest.len() >= 4 && &rest[..4] == b"null" {
            self.pos += 4;
            *dst = None;
            return Some(());
        }
        if !self.eat(b'[') {
            return None;
        }
        let r = u8::try_from(self.u64_val()?).ok()?;
        if !self.eat(b',') {
            return None;
        }
        let g = u8::try_from(self.u64_val()?).ok()?;
        if !self.eat(b',') {
            return None;
        }
        let b = u8::try_from(self.u64_val()?).ok()?;
        if !self.eat(b',') {
            return None;
        }
        let a = u8::try_from(self.u64_val()?).ok()?;
        if !self.eat(b']') {
            return None;
        }
        *dst = Some([r, g, b, a]);
        Some(())
    }

    fn parse_string_vec(&mut self, dst: &mut Vec<String>) -> Option<()> {
        if !self.eat(b'[') {
            return None;
        }
        dst.clear();
        if self.eat(b']') {
            return Some(());
        }
        loop {
            dst.push(self.str_slice()?.to_owned());
            self.skip_ws();
            let c = *self.b.get(self.pos)?;
            self.pos += 1;
            if c == b',' {
                continue;
            }
            if c == b']' {
                return Some(());
            }
            return None;
        }
    }

    #[inline]
    fn object(&mut self, mut on_field: impl FnMut(&str, &mut Self) -> Option<()>) -> Option<()> {
        if !self.eat(b'{') {
            return None;
        }
        if self.eat(b'}') {
            return Some(());
        }
        loop {
            let key = self.str_slice()?;
            if !self.eat(b':') {
                return None;
            }
            on_field(key, self)?;
            self.skip_ws();
            let c = *self.b.get(self.pos)?;
            self.pos += 1;
            if c == b',' {
                continue;
            }
            if c == b'}' {
                return Some(());
            }
            return None;
        }
    }

    /// Matches `"key"` followed by optional whitespace and `:` in one slice prefix check.
    #[inline]
    fn key_colon(&mut self, quoted_key: &[u8]) -> bool {
        self.skip_ws();
        let b = self.b;
        let p = self.pos;
        let klen = quoted_key.len();
        if p + klen <= b.len() && &b[p..p + klen] == quoted_key {
            self.pos = p + klen;
            return self.eat(b':');
        }
        false
    }

    #[inline]
    fn comma_key_colon(&mut self, quoted_key: &[u8]) -> bool {
        let b = self.b;
        let p = self.pos;
        let klen = quoted_key.len();
        if p + 6 + klen + 2 <= b.len()
            && &b[p..p + 6] == b",\n    "
            && &b[p + 6..p + 6 + klen] == quoted_key
            && b[p + 6 + klen] == b':'
            && b[p + 6 + klen + 1] == b' '
        {
            self.pos = p + 6 + klen + 2;
            return true;
        }
        self.eat(b',') && self.key_colon(quoted_key)
    }
}

#[inline]
fn mark_seen(seen: &mut u32, bit: u32) -> Option<()> {
    let mask = 1u32 << bit;
    if *seen & mask != 0 {
        return None;
    }
    *seen |= mask;
    Some(())
}

#[inline]
fn mark_seen_u64(seen: &mut u64, bit: u32) -> Option<()> {
    let mask = 1u64 << bit;
    if *seen & mask != 0 {
        return None;
    }
    *seen |= mask;
    Some(())
}

#[inline]
fn parse_hdr_mode(s: &str) -> Option<HdrDisplayMode> {
    match s {
        "Auto" => Some(HdrDisplayMode::Auto),
        "HdrPassthrough" => Some(HdrDisplayMode::HdrPassthrough),
        "ToneMapSdr" => Some(HdrDisplayMode::ToneMapSdr),
        _ => None,
    }
}

#[inline]
fn parse_deinterlace_mode(s: &str) -> Option<DeinterlaceMode> {
    match s {
        "Auto" => Some(DeinterlaceMode::Auto),
        "TopFieldFirst" => Some(DeinterlaceMode::TopFieldFirst),
        "BottomFieldFirst" => Some(DeinterlaceMode::BottomFieldFirst),
        "Off" => Some(DeinterlaceMode::Off),
        _ => None,
    }
}

#[inline]
fn parse_spatial_mode(s: &str) -> Option<SpatialSoundMode> {
    match s {
        "Auto" => Some(SpatialSoundMode::Auto),
        "System" => Some(SpatialSoundMode::System),
        "HLouis" => Some(SpatialSoundMode::HLouis),
        "Off" => Some(SpatialSoundMode::Off),
        _ => None,
    }
}

#[inline]
fn parse_linked_files_mode(s: &str) -> Option<LinkedFilesMode> {
    match s {
        "Never" => Some(LinkedFilesMode::Never),
        "Ask" => Some(LinkedFilesMode::Ask),
        "Always" => Some(LinkedFilesMode::Always),
        _ => None,
    }
}

fn parse_general(sc: &mut Scanner<'_>, dst: &mut GeneralPrefs) -> Option<()> {
    let mut seen = 0u32;
    let mut has_lang = false;
    sc.object(|k, s| {
        match k {
            "language" => {
                mark_seen(&mut seen, 0)?;
                s.set_string(&mut dst.language)?;
                has_lang = true;
            }
            "check_for_updates" => {
                mark_seen(&mut seen, 1)?;
                dst.check_for_updates = s.bool_val()?;
            }
            "max_recent_files" => {
                mark_seen(&mut seen, 2)?;
                dst.max_recent_files = u32::try_from(s.u64_val()?).ok()?;
            }
            "undo_levels" => {
                mark_seen(&mut seen, 3)?;
                dst.undo_levels = u32::try_from(s.u64_val()?).ok()?;
            }
            "undo_memory_mb" => {
                mark_seen(&mut seen, 4)?;
                dst.undo_memory_mb = u32::try_from(s.u64_val()?).ok()?;
            }
            "save_on_close" => {
                mark_seen(&mut seen, 5)?;
                dst.save_on_close = s.bool_val()?;
            }
            "autoload_linked_files" => {
                mark_seen(&mut seen, 6)?;
                dst.autoload_linked_files = parse_linked_files_mode(s.str_slice()?)?;
            }
            "save_ui_state_in_script" => {
                mark_seen(&mut seen, 7)?;
                dst.save_ui_state_in_script = s.bool_val()?;
            }
            _ => return None,
        }
        Some(())
    })?;
    if !has_lang {
        "en_US".clone_into(&mut dst.language);
    }
    Some(())
}

fn parse_appearance(sc: &mut Scanner<'_>, dst: &mut AppearancePrefs) -> Option<()> {
    let mut seen = 0u32;
    let mut has_grid_font = false;
    let mut has_edit_font = false;
    sc.object(|k, s| {
        match k {
            "theme_mode" => {
                mark_seen(&mut seen, 0)?;
                dst.theme_mode = match s.str_slice()? {
                    "System" => ThemeMode::System,
                    "Light" => ThemeMode::Light,
                    "Dark" => ThemeMode::Dark,
                    "EyeComfortLight" => ThemeMode::EyeComfortLight,
                    "EyeComfortDark" => ThemeMode::EyeComfortDark,
                    "AquaSplash" => ThemeMode::AquaSplash,
                    "EyeComfortAquaSplash" => ThemeMode::EyeComfortAquaSplash,
                    _ => return None,
                };
            }
            "eye_comfort_strength" => {
                mark_seen(&mut seen, 1)?;
                dst.eye_comfort_strength = u8::try_from(s.u64_val()?).ok()?;
            }
            "eye_comfort_schedule_enabled" => {
                mark_seen(&mut seen, 2)?;
                dst.eye_comfort_schedule_enabled = s.bool_val()?;
            }
            "eye_comfort_from_min" => {
                mark_seen(&mut seen, 3)?;
                dst.eye_comfort_from_min = u16::try_from(s.u64_val()?).ok()?;
            }
            "eye_comfort_to_min" => {
                mark_seen(&mut seen, 4)?;
                dst.eye_comfort_to_min = u16::try_from(s.u64_val()?).ok()?;
            }
            "show_performance_overlay" => {
                mark_seen(&mut seen, 5)?;
                dst.show_performance_overlay = s.bool_val()?;
            }
            "grid_font_face" => {
                mark_seen(&mut seen, 6)?;
                s.set_string(&mut dst.grid_font_face)?;
                has_grid_font = true;
            }
            "grid_font_size" => {
                mark_seen(&mut seen, 7)?;
                dst.grid_font_size = u32::try_from(s.u64_val()?).ok()?;
            }
            "edit_box_font_face" => {
                mark_seen(&mut seen, 8)?;
                s.set_string(&mut dst.edit_box_font_face)?;
                has_edit_font = true;
            }
            "edit_box_font_size" => {
                mark_seen(&mut seen, 9)?;
                dst.edit_box_font_size = u32::try_from(s.u64_val()?).ok()?;
            }
            _ => return None,
        }
        Some(())
    })?;
    if !has_grid_font {
        "HLouis Sans".clone_into(&mut dst.grid_font_face);
    }
    if !has_edit_font {
        "HLouis Sans".clone_into(&mut dst.edit_box_font_face);
    }
    Some(())
}

#[allow(clippy::too_many_lines)]
fn parse_interface(sc: &mut Scanner<'_>, dst: &mut InterfacePrefs) -> Option<()> {
    let mut seen = 0u32;
    sc.object(|k, s| {
        match k {
            "show_toolbar" => {
                mark_seen(&mut seen, 0)?;
                dst.show_toolbar = s.bool_val()?;
            }
            "show_video" => {
                mark_seen(&mut seen, 1)?;
                dst.show_video = s.bool_val()?;
            }
            "show_audio" => {
                mark_seen(&mut seen, 2)?;
                dst.show_audio = s.bool_val()?;
            }
            "hide_overrides_mode" => {
                mark_seen(&mut seen, 3)?;
                dst.hide_overrides_mode = u8::try_from(s.u64_val()?).ok()?;
            }
            "hidden_tag_marker" => {
                mark_seen(&mut seen, 4)?;
                dst.hidden_tag_marker = match s.str_slice()? {
                    "AegisubCircle" => HiddenTagMarker::AegisubCircle,
                    "SmallDot" => HiddenTagMarker::SmallDot,
                    "AegisubSun" => HiddenTagMarker::AegisubSun,
                    "None" => HiddenTagMarker::None,
                    _ => return None,
                };
            }
            "hide_karaoke_only_markers" => {
                mark_seen(&mut seen, 5)?;
                dst.hide_karaoke_only_markers = s.bool_val()?;
            }
            "show_col_layer" => {
                mark_seen(&mut seen, 6)?;
                dst.show_col_layer = s.bool_val()?;
            }
            "show_col_actor" => {
                mark_seen(&mut seen, 7)?;
                dst.show_col_actor = s.bool_val()?;
            }
            "show_col_effect" => {
                mark_seen(&mut seen, 8)?;
                dst.show_col_effect = s.bool_val()?;
            }
            "show_col_margins" => {
                mark_seen(&mut seen, 9)?;
                dst.show_col_margins = s.bool_val()?;
            }
            "show_col_cps" => {
                mark_seen(&mut seen, 10)?;
                dst.show_col_cps = s.bool_val()?;
            }
            "grid_header_color" => {
                mark_seen(&mut seen, 11)?;
                s.parse_opt_rgba(&mut dst.grid_header_color)?;
            }
            "grid_line_num_color" => {
                mark_seen(&mut seen, 12)?;
                s.parse_opt_rgba(&mut dst.grid_line_num_color)?;
            }
            "enable_call_tips" => {
                mark_seen(&mut seen, 13)?;
                dst.enable_call_tips = s.bool_val()?;
            }
            "overwrite_time_boxes" => {
                mark_seen(&mut seen, 14)?;
                dst.overwrite_time_boxes = s.bool_val()?;
            }
            "shift_enter_adds_soft_break" => {
                mark_seen(&mut seen, 15)?;
                dst.shift_enter_adds_soft_break = s.bool_val()?;
            }
            "enable_syntax_highlighting" => {
                mark_seen(&mut seen, 16)?;
                dst.enable_syntax_highlighting = s.bool_val()?;
            }
            "skip_whitespace_translation" => {
                mark_seen(&mut seen, 17)?;
                dst.skip_whitespace_translation = s.bool_val()?;
            }
            "max_chars_per_line" => {
                mark_seen(&mut seen, 18)?;
                dst.max_chars_per_line = u32::try_from(s.u64_val()?).ok()?;
            }
            "cps_warn_threshold" => {
                mark_seen(&mut seen, 19)?;
                dst.cps_warn_threshold = u32::try_from(s.u64_val()?).ok()?;
            }
            "cps_error_threshold" => {
                mark_seen(&mut seen, 20)?;
                dst.cps_error_threshold = u32::try_from(s.u64_val()?).ok()?;
            }
            "ignore_whitespace" => {
                mark_seen(&mut seen, 21)?;
                dst.ignore_whitespace = s.bool_val()?;
            }
            "ignore_punctuation" => {
                mark_seen(&mut seen, 22)?;
                dst.ignore_punctuation = s.bool_val()?;
            }
            "highlight_visible_subtitles" => {
                mark_seen(&mut seen, 23)?;
                dst.highlight_visible_subtitles = s.bool_val()?;
            }
            _ => return None,
        }
        Some(())
    })
}

#[allow(clippy::too_many_lines)]
fn parse_audio(sc: &mut Scanner<'_>, dst: &mut AudioPrefs) -> Option<()> {
    let mut seen = 0u32;
    let mut has_prov = false;
    sc.object(|k, s| {
        match k {
            "provider" => {
                mark_seen(&mut seen, 0)?;
                s.set_string(&mut dst.provider)?;
                has_prov = true;
            }
            "spectrum" => {
                mark_seen(&mut seen, 1)?;
                dst.spectrum = s.bool_val()?;
            }
            "spectrum_quality" => {
                mark_seen(&mut seen, 2)?;
                dst.spectrum_quality = u8::try_from(s.u64_val()?).ok()?;
            }
            "spectrum_freq_scale" => {
                mark_seen(&mut seen, 3)?;
                dst.spectrum_freq_scale = u8::try_from(s.u64_val()?).ok()?;
            }
            "spectrum_cutoff" => {
                mark_seen(&mut seen, 4)?;
                dst.spectrum_cutoff = s.i64_val()?;
            }
            "medusa_hotkeys" => {
                mark_seen(&mut seen, 5)?;
                dst.medusa_hotkeys = s.bool_val()?;
            }
            "auto_focus" => {
                mark_seen(&mut seen, 6)?;
                dst.auto_focus = s.bool_val()?;
            }
            "auto_commit" => {
                mark_seen(&mut seen, 7)?;
                dst.auto_commit = s.bool_val()?;
            }
            "lead_in_ms" => {
                mark_seen(&mut seen, 8)?;
                dst.lead_in_ms = s.i64_val()?;
            }
            "lead_out_ms" => {
                mark_seen(&mut seen, 9)?;
                dst.lead_out_ms = s.i64_val()?;
            }
            "cache_ram_mb" => {
                mark_seen(&mut seen, 10)?;
                dst.cache_ram_mb = u32::try_from(s.u64_val()?).ok()?;
            }
            "auto_snap_keyframes" => {
                mark_seen(&mut seen, 11)?;
                dst.auto_snap_keyframes = s.bool_val()?;
            }
            "snap_to_lines" => {
                mark_seen(&mut seen, 12)?;
                dst.snap_to_lines = s.bool_val()?;
            }
            "snap_distance_px" => {
                mark_seen(&mut seen, 13)?;
                dst.snap_distance_px = u32::try_from(s.u64_val()?).ok()?;
            }
            "smart_timing" => {
                mark_seen(&mut seen, 14)?;
                dst.smart_timing = s.bool_val()?;
            }
            "spatial_audio" => {
                mark_seen(&mut seen, 15)?;
                dst.spatial_audio = s.bool_val()?;
            }
            "spectrum_scheme" => {
                mark_seen(&mut seen, 16)?;
                dst.spectrum_scheme = u8::try_from(s.u64_val()?).ok()?;
            }
            "wheel_default_zoom" => {
                mark_seen(&mut seen, 17)?;
                dst.wheel_default_zoom = s.bool_val()?;
            }
            "lock_scroll_on_cursor" => {
                mark_seen(&mut seen, 18)?;
                dst.lock_scroll_on_cursor = s.bool_val()?;
            }
            "play_on_video_step" => {
                mark_seen(&mut seen, 19)?;
                dst.play_on_video_step = s.bool_val()?;
            }
            "left_drag_moves_end" => {
                mark_seen(&mut seen, 20)?;
                dst.left_drag_moves_end = s.bool_val()?;
            }
            "inactive_lines_mode" => {
                mark_seen(&mut seen, 21)?;
                dst.inactive_lines_mode = u8::try_from(s.u64_val()?).ok()?;
            }
            "include_commented_inactive" => {
                mark_seen(&mut seen, 22)?;
                dst.include_commented_inactive = s.bool_val()?;
            }
            "draw_keyframes_dialogue" => {
                mark_seen(&mut seen, 23)?;
                dst.draw_keyframes_dialogue = s.bool_val()?;
            }
            "draw_keyframes_karaoke" => {
                mark_seen(&mut seen, 24)?;
                dst.draw_keyframes_karaoke = s.bool_val()?;
            }
            "draw_cursor_time" => {
                mark_seen(&mut seen, 25)?;
                dst.draw_cursor_time = s.bool_val()?;
            }
            "draw_video_position" => {
                mark_seen(&mut seen, 26)?;
                dst.draw_video_position = s.bool_val()?;
            }
            "spatial_mode" => {
                mark_seen(&mut seen, 27)?;
                dst.spatial_mode = parse_spatial_mode(s.str_slice()?)?;
            }
            _ => return None,
        }
        Some(())
    })?;
    if !has_prov {
        "FFmpegSource".clone_into(&mut dst.provider);
    }
    Some(())
}

#[allow(clippy::too_many_lines)]
fn parse_video(sc: &mut Scanner<'_>, dst: &mut VideoPrefs) -> Option<()> {
    let mut seen = 0u32;
    let mut has_prov = false;
    let mut has_sub = false;
    let mut has_screenshot = false;
    sc.object(|k, s| {
        match k {
            "provider" => {
                mark_seen(&mut seen, 0)?;
                s.set_string(&mut dst.provider)?;
                has_prov = true;
            }
            "subtitle_provider" => {
                mark_seen(&mut seen, 1)?;
                s.set_string(&mut dst.subtitle_provider)?;
                has_sub = true;
            }
            "default_zoom_idx" => {
                mark_seen(&mut seen, 2)?;
                dst.default_zoom_idx = u8::try_from(s.u64_val()?).ok()?;
            }
            "fast_jump_step" => {
                mark_seen(&mut seen, 3)?;
                dst.fast_jump_step = s.i64_val()?;
            }
            "check_script_res" => {
                mark_seen(&mut seen, 4)?;
                dst.check_script_res = u8::try_from(s.u64_val()?).ok()?;
            }
            "detached_video" => {
                mark_seen(&mut seen, 5)?;
                dst.detached_video = s.bool_val()?;
            }
            "detached_video_x" => {
                mark_seen(&mut seen, 6)?;
                dst.detached_video_x = i32::try_from(s.i64_val()?).ok()?;
            }
            "detached_video_y" => {
                mark_seen(&mut seen, 7)?;
                dst.detached_video_y = i32::try_from(s.i64_val()?).ok()?;
            }
            "detached_video_w" => {
                mark_seen(&mut seen, 8)?;
                dst.detached_video_w = u32::try_from(s.u64_val()?).ok()?;
            }
            "detached_video_h" => {
                mark_seen(&mut seen, 9)?;
                dst.detached_video_h = u32::try_from(s.u64_val()?).ok()?;
            }
            "idle_preindex_siblings" => {
                mark_seen(&mut seen, 10)?;
                dst.idle_preindex_siblings = s.bool_val()?;
            }
            "index_cache_max_mb" => {
                mark_seen(&mut seen, 11)?;
                dst.index_cache_max_mb = s.u64_val()?;
            }
            "scene_detection" => {
                mark_seen(&mut seen, 12)?;
                dst.scene_detection = s.bool_val()?;
            }
            "frame_cache_max_mb" => {
                mark_seen(&mut seen, 13)?;
                dst.frame_cache_max_mb = s.u64_val()?;
            }
            "auto_open_audio" => {
                mark_seen(&mut seen, 14)?;
                dst.auto_open_audio = s.bool_val()?;
            }
            "show_keyframes_slider" => {
                mark_seen(&mut seen, 15)?;
                dst.show_keyframes_slider = s.bool_val()?;
            }
            "visual_tools_on_hover_only" => {
                mark_seen(&mut seen, 16)?;
                dst.visual_tools_on_hover_only = s.bool_val()?;
            }
            "screenshot_path" => {
                mark_seen(&mut seen, 17)?;
                s.set_string(&mut dst.screenshot_path)?;
                has_screenshot = true;
            }
            "use_first_video_res" => {
                mark_seen(&mut seen, 18)?;
                dst.use_first_video_res = s.bool_val()?;
            }
            "default_res_x" => {
                mark_seen(&mut seen, 19)?;
                dst.default_res_x = u32::try_from(s.u64_val()?).ok()?;
            }
            "default_res_y" => {
                mark_seen(&mut seen, 20)?;
                dst.default_res_y = u32::try_from(s.u64_val()?).ok()?;
            }
            "hdr_mode" => {
                mark_seen(&mut seen, 21)?;
                dst.hdr_mode = parse_hdr_mode(s.str_slice()?)?;
            }
            "deinterlace_mode" => {
                mark_seen(&mut seen, 22)?;
                dst.deinterlace_mode = parse_deinterlace_mode(s.str_slice()?)?;
            }
            _ => return None,
        }
        Some(())
    })?;
    if !has_prov {
        "FFmpegSource".clone_into(&mut dst.provider);
    }
    if !has_sub {
        "libass".clone_into(&mut dst.subtitle_provider);
    }
    if !has_screenshot {
        "?video".clone_into(&mut dst.screenshot_path);
    }
    Some(())
}

fn parse_timing(sc: &mut Scanner<'_>, dst: &mut TimingPrefs) -> Option<()> {
    let mut seen = 0u32;
    sc.object(|k, s| {
        match k {
            "default_duration_ms" => {
                mark_seen(&mut seen, 0)?;
                dst.default_duration_ms = s.i64_val()?;
            }
            "enable_lead_in" => {
                mark_seen(&mut seen, 1)?;
                dst.enable_lead_in = s.bool_val()?;
            }
            "enable_lead_out" => {
                mark_seen(&mut seen, 2)?;
                dst.enable_lead_out = s.bool_val()?;
            }
            "enable_adjacent" => {
                mark_seen(&mut seen, 3)?;
                dst.enable_adjacent = s.bool_val()?;
            }
            "enable_keyframe" => {
                mark_seen(&mut seen, 4)?;
                dst.enable_keyframe = s.bool_val()?;
            }
            "adjacent_threshold_ms" => {
                mark_seen(&mut seen, 5)?;
                dst.adjacent_threshold_ms = s.i64_val()?;
            }
            "adjacent_bias" => {
                mark_seen(&mut seen, 6)?;
                dst.adjacent_bias = s.f64_val()?;
            }
            "key_start_before" => {
                mark_seen(&mut seen, 7)?;
                dst.key_start_before = s.i64_val()?;
            }
            "key_start_after" => {
                mark_seen(&mut seen, 8)?;
                dst.key_start_after = s.i64_val()?;
            }
            "key_end_before" => {
                mark_seen(&mut seen, 9)?;
                dst.key_end_before = s.i64_val()?;
            }
            "key_end_after" => {
                mark_seen(&mut seen, 10)?;
                dst.key_end_after = s.i64_val()?;
            }
            _ => return None,
        }
        Some(())
    })
}

fn parse_autosave(sc: &mut Scanner<'_>, dst: &mut AutosavePrefs) -> Option<()> {
    let mut seen = 0u32;
    sc.object(|k, s| {
        match k {
            "enabled" => {
                mark_seen(&mut seen, 0)?;
                dst.enabled = s.bool_val()?;
            }
            "interval_seconds" => {
                mark_seen(&mut seen, 1)?;
                dst.interval_seconds = s.u64_val()?;
            }
            "on_every_change" => {
                mark_seen(&mut seen, 2)?;
                dst.on_every_change = s.bool_val()?;
            }
            "backup_enabled" => {
                mark_seen(&mut seen, 3)?;
                dst.backup_enabled = s.bool_val()?;
            }
            "keep_count" => {
                mark_seen(&mut seen, 4)?;
                dst.keep_count = usize::try_from(s.u64_val()?).ok()?;
            }
            "max_age_days" => {
                mark_seen(&mut seen, 5)?;
                dst.max_age_days = u32::try_from(s.u64_val()?).ok()?;
            }
            _ => return None,
        }
        Some(())
    })
}

fn parse_paths(sc: &mut Scanner<'_>, dst: &mut PathsPrefs) -> Option<()> {
    let mut seen = 0u32;
    let mut m = 0u8;
    sc.object(|k, s| {
        match k {
            "autosave_dir" => {
                mark_seen(&mut seen, 0)?;
                s.set_string(&mut dst.autosave_dir)?;
                m |= 1;
            }
            "autobackup_dir" => {
                mark_seen(&mut seen, 1)?;
                s.set_string(&mut dst.autobackup_dir)?;
                m |= 2;
            }
            "styles_catalog_dir" => {
                mark_seen(&mut seen, 2)?;
                s.set_string(&mut dst.styles_catalog_dir)?;
                m |= 4;
            }
            _ => return None,
        }
        Some(())
    })?;
    if m & 1 == 0 {
        "?user/autosave".clone_into(&mut dst.autosave_dir);
    }
    if m & 2 == 0 {
        "?user/autoback".clone_into(&mut dst.autobackup_dir);
    }
    if m & 4 == 0 {
        "?user/catalog".clone_into(&mut dst.styles_catalog_dir);
    }
    Some(())
}

fn parse_spellcheck(sc: &mut Scanner<'_>, dst: &mut SpellcheckPrefs) -> Option<()> {
    let mut seen = 0u32;
    let mut m = 0u8;
    sc.object(|k, s| {
        match k {
            "enabled" => {
                mark_seen(&mut seen, 0)?;
                dst.enabled = s.bool_val()?;
            }
            "language" => {
                mark_seen(&mut seen, 1)?;
                s.set_string(&mut dst.language)?;
                m |= 1;
            }
            "tone_style" => {
                mark_seen(&mut seen, 2)?;
                s.set_string(&mut dst.tone_style)?;
                m |= 2;
            }
            "dict_dir" => {
                mark_seen(&mut seen, 3)?;
                s.parse_opt_string(&mut dst.dict_dir)?;
            }
            "user_dictionary" => {
                mark_seen(&mut seen, 4)?;
                s.parse_string_vec(&mut dst.user_dictionary)?;
            }
            _ => return None,
        }
        Some(())
    })?;
    if m & 1 == 0 {
        "auto".clone_into(&mut dst.language);
    }
    if m & 2 == 0 {
        "traditional".clone_into(&mut dst.tone_style);
    }
    Some(())
}

fn parse_automation(sc: &mut Scanner<'_>, dst: &mut AutomationPrefs) -> Option<()> {
    let mut seen = 0u32;
    let mut trace_set = false;
    let mut sandbox_set = false;
    sc.object(|k, s| {
        match k {
            "autoload_dirs" => {
                mark_seen(&mut seen, 0)?;
                s.parse_string_vec(&mut dst.autoload_dirs)?;
            }
            "extra_scripts" => {
                mark_seen(&mut seen, 1)?;
                s.parse_string_vec(&mut dst.extra_scripts)?;
            }
            "trace_level" => {
                mark_seen(&mut seen, 2)?;
                dst.trace_level = u8::try_from(s.u64_val()?).ok()?;
                trace_set = true;
            }
            "safe_sandbox" => {
                mark_seen(&mut seen, 3)?;
                dst.safe_sandbox = s.bool_val()?;
                sandbox_set = true;
            }
            _ => return None,
        }
        Some(())
    })?;
    if !trace_set {
        dst.trace_level = 3;
    }
    if !sandbox_set {
        dst.safe_sandbox = true;
    }
    Some(())
}

fn parse_advanced(sc: &mut Scanner<'_>, dst: &mut AdvancedPrefs) -> Option<()> {
    let mut seen = 0u32;
    sc.object(|k, s| {
        match k {
            "worker_threads" => {
                mark_seen(&mut seen, 0)?;
                dst.worker_threads = u16::try_from(s.u64_val()?).ok()?;
            }
            "hardware_decode" => {
                mark_seen(&mut seen, 1)?;
                dst.hardware_decode = s.bool_val()?;
            }
            "log_max_entries" => {
                mark_seen(&mut seen, 2)?;
                dst.log_max_entries = usize::try_from(s.u64_val()?).ok()?;
            }
            _ => return None,
        }
        Some(())
    })
}

#[allow(clippy::too_many_lines)]
fn parse_ui_state(sc: &mut Scanner<'_>, dst: &mut UiStatePrefs) -> Option<()> {
    let mut seen = 0u64;
    let mut m = 0u8;
    sc.object(|k, s| {
        match k {
            "audio_h_zoom_ms_per_px" => {
                mark_seen_u64(&mut seen, 0)?;
                dst.audio_h_zoom_ms_per_px = s.f64_val()?;
            }
            "audio_v_zoom" => {
                mark_seen_u64(&mut seen, 1)?;
                dst.audio_v_zoom = s.f32_val()?;
            }
            "audio_volume" => {
                mark_seen_u64(&mut seen, 2)?;
                dst.audio_volume = s.f32_val()?;
            }
            "audio_spectrum_mode" => {
                mark_seen_u64(&mut seen, 3)?;
                dst.audio_spectrum_mode = s.bool_val()?;
            }
            "top_height_ratio" => {
                mark_seen_u64(&mut seen, 4)?;
                dst.top_height_ratio = s.f32_val()?;
            }
            "video_width_ratio" => {
                mark_seen_u64(&mut seen, 5)?;
                dst.video_width_ratio = s.f32_val()?;
            }
            "audio_height_ratio" => {
                mark_seen_u64(&mut seen, 6)?;
                dst.audio_height_ratio = s.f32_val()?;
            }
            "video_zoom_fit" => {
                mark_seen_u64(&mut seen, 7)?;
                dst.video_zoom_fit = s.bool_val()?;
            }
            "video_zoom_tenths" => {
                mark_seen_u64(&mut seen, 8)?;
                dst.video_zoom_tenths = u16::try_from(s.u64_val()?).ok()?;
            }
            "window_width" => {
                mark_seen_u64(&mut seen, 9)?;
                s.parse_opt_f32(&mut dst.window_width)?;
            }
            "window_height" => {
                mark_seen_u64(&mut seen, 10)?;
                s.parse_opt_f32(&mut dst.window_height)?;
            }
            "window_x" => {
                mark_seen_u64(&mut seen, 11)?;
                s.parse_opt_f32(&mut dst.window_x)?;
            }
            "window_y" => {
                mark_seen_u64(&mut seen, 12)?;
                s.parse_opt_f32(&mut dst.window_y)?;
            }
            "window_maximized" => {
                mark_seen_u64(&mut seen, 13)?;
                dst.window_maximized = s.bool_val()?;
            }
            "dialogs_json" => {
                mark_seen_u64(&mut seen, 14)?;
                s.parse_opt_string(&mut dst.dialogs_json)?;
            }
            "sort_key" => {
                mark_seen_u64(&mut seen, 15)?;
                s.set_string(&mut dst.sort_key)?;
                m |= 1;
            }
            "sort_reverse" => {
                mark_seen_u64(&mut seen, 16)?;
                dst.sort_reverse = s.bool_val()?;
            }
            "sort_selected_only" => {
                mark_seen_u64(&mut seen, 17)?;
                dst.sort_selected_only = s.bool_val()?;
            }
            "export_format" => {
                mark_seen_u64(&mut seen, 18)?;
                s.set_string(&mut dst.export_format)?;
                m |= 2;
            }
            "export_fps_enabled" => {
                mark_seen_u64(&mut seen, 19)?;
                dst.export_fps_enabled = s.bool_val()?;
            }
            "export_fps_mode" => {
                mark_seen_u64(&mut seen, 20)?;
                s.set_string(&mut dst.export_fps_mode)?;
                m |= 4;
            }
            "export_input_fps" => {
                mark_seen_u64(&mut seen, 21)?;
                dst.export_input_fps = s.f64_val()?;
            }
            "export_output_fps" => {
                mark_seen_u64(&mut seen, 22)?;
                dst.export_output_fps = s.f64_val()?;
            }
            "export_fps_reverse" => {
                mark_seen_u64(&mut seen, 23)?;
                dst.export_fps_reverse = s.bool_val()?;
            }
            "export_clean_enabled" => {
                mark_seen_u64(&mut seen, 24)?;
                dst.export_clean_enabled = s.bool_val()?;
            }
            "export_strip_garbage" => {
                mark_seen_u64(&mut seen, 25)?;
                dst.export_strip_garbage = s.bool_val()?;
            }
            "export_strip_extra_info" => {
                mark_seen_u64(&mut seen, 26)?;
                dst.export_strip_extra_info = s.bool_val()?;
            }
            "export_strip_unused_styles" => {
                mark_seen_u64(&mut seen, 27)?;
                dst.export_strip_unused_styles = s.bool_val()?;
            }
            "export_strip_comments" => {
                mark_seen_u64(&mut seen, 28)?;
                dst.export_strip_comments = s.bool_val()?;
            }
            "recent_video_for_sub" => {
                mark_seen_u64(&mut seen, 29)?;
                s.parse_string_map(&mut dst.recent_video_for_sub)?;
            }
            "recent_line_filter_for_sub" => {
                mark_seen_u64(&mut seen, 30)?;
                s.parse_string_map(&mut dst.recent_line_filter_for_sub)?;
            }
            "audio_h_zoom" => {
                mark_seen_u64(&mut seen, 31)?;
                s.parse_opt_f32(&mut dst.audio_h_zoom)?;
            }
            "audio_link_zoom_volume" => {
                mark_seen_u64(&mut seen, 32)?;
                dst.audio_link_zoom_volume = s.bool_val()?;
            }
            "grid_column_widths" => {
                mark_seen_u64(&mut seen, 33)?;
                s.parse_opt_f32_array_12(&mut dst.grid_column_widths)?;
            }
            "layout_view_mode" => {
                mark_seen_u64(&mut seen, 34)?;
                s.set_string(&mut dst.layout_view_mode)?;
            }
            "recent_videos" => {
                mark_seen_u64(&mut seen, 35)?;
                s.parse_string_vec(&mut dst.recent_videos)?;
            }
            "recent_timecodes" => {
                mark_seen_u64(&mut seen, 36)?;
                s.parse_string_vec(&mut dst.recent_timecodes)?;
            }
            "recent_keyframes" => {
                mark_seen_u64(&mut seen, 37)?;
                s.parse_string_vec(&mut dst.recent_keyframes)?;
            }
            "recent_audios" => {
                mark_seen_u64(&mut seen, 38)?;
                s.parse_string_vec(&mut dst.recent_audios)?;
            }
            "_recent_video_for_sub_mru" => {
                mark_seen_u64(&mut seen, 39)?;
                s.parse_string_vec(&mut dst.recent_video_for_sub_mru)?;
            }
            "_recent_line_filter_for_sub_mru" => {
                mark_seen_u64(&mut seen, 40)?;
                s.parse_string_vec(&mut dst.recent_line_filter_for_sub_mru)?;
            }
            "_second_sub_per_file_mru" => {
                mark_seen_u64(&mut seen, 41)?;
                s.parse_string_vec(&mut dst.second_sub_per_file_mru)?;
            }
            // Delegate unknown fields, `second_sub_per_file`, and `layout_presets` to serde fallback.
            _ => return None,
        }
        Some(())
    })?;
    if m & 1 == 0 {
        "Start".clone_into(&mut dst.sort_key);
    }
    if m & 2 == 0 {
        "Ass".clone_into(&mut dst.export_format);
    }
    if m & 4 == 0 {
        "CfrToCfr".clone_into(&mut dst.export_fps_mode);
    }
    Some(())
}

/// Constructs a blank `AppSettings` with all scalar defaults set and all `String` fields empty
/// (zero heap allocations) so present JSON strings allocate only once.
#[allow(clippy::too_many_lines)]
fn empty_strings_default() -> AppSettings {
    AppSettings {
        schema_version: CURRENT_SCHEMA_VERSION,
        general: GeneralPrefs {
            language: String::new(),
            check_for_updates: true,
            max_recent_files: 10,
            undo_levels: 200,
            undo_memory_mb: 256,
            save_on_close: true,
            autoload_linked_files: LinkedFilesMode::Ask,
            save_ui_state_in_script: true,
        },
        appearance: AppearancePrefs {
            theme_mode: ThemeMode::Light,
            eye_comfort_strength: 60,
            eye_comfort_schedule_enabled: false,
            eye_comfort_from_min: 1200,
            eye_comfort_to_min: 360,
            show_performance_overlay: false,
            grid_font_face: String::new(),
            grid_font_size: 9,
            edit_box_font_face: String::new(),
            edit_box_font_size: 11,
        },
        interface: InterfacePrefs::default(),
        audio: AudioPrefs {
            provider: String::new(),
            spectrum: true,
            spectrum_quality: 1,
            spectrum_freq_scale: 0,
            spectrum_cutoff: 0,
            medusa_hotkeys: false,
            auto_focus: true,
            auto_commit: true,
            lead_in_ms: 200,
            lead_out_ms: 300,
            cache_ram_mb: 512,
            auto_snap_keyframes: true,
            snap_to_lines: true,
            snap_distance_px: 10,
            smart_timing: true,
            spatial_audio: true,
            spectrum_scheme: 0,
            wheel_default_zoom: false,
            lock_scroll_on_cursor: false,
            play_on_video_step: false,
            left_drag_moves_end: true,
            inactive_lines_mode: 1,
            include_commented_inactive: false,
            draw_keyframes_dialogue: true,
            draw_keyframes_karaoke: true,
            draw_cursor_time: true,
            draw_video_position: true,
            spatial_mode: SpatialSoundMode::Auto,
        },
        video: VideoPrefs {
            provider: String::new(),
            subtitle_provider: String::new(),
            default_zoom_idx: 8,
            fast_jump_step: 6,
            check_script_res: 2,
            detached_video: false,
            detached_video_x: 80,
            detached_video_y: 80,
            detached_video_w: 854,
            detached_video_h: 480,
            idle_preindex_siblings: false,
            index_cache_max_mb: 2048,
            scene_detection: false,
            frame_cache_max_mb: 256,
            auto_open_audio: true,
            show_keyframes_slider: true,
            visual_tools_on_hover_only: true,
            screenshot_path: String::new(),
            use_first_video_res: true,
            default_res_x: 1920,
            default_res_y: 1080,
            hdr_mode: HdrDisplayMode::Auto,
            deinterlace_mode: DeinterlaceMode::Off,
        },
        timing: TimingPrefs::default(),
        autosave: AutosavePrefs::default(),
        paths: PathsPrefs {
            autosave_dir: String::new(),
            autobackup_dir: String::new(),
            styles_catalog_dir: String::new(),
        },
        spellcheck: SpellcheckPrefs {
            enabled: true,
            language: String::new(),
            tone_style: String::new(),
            dict_dir: None,
            user_dictionary: Vec::new(),
        },
        advanced: AdvancedPrefs::default(),
        ui_state: UiStatePrefs {
            audio_h_zoom_ms_per_px: 5.0,
            audio_v_zoom: 1.0,
            audio_volume: 1.0,
            audio_spectrum_mode: true,
            top_height_ratio: 0.62,
            video_width_ratio: 0.52,
            audio_height_ratio: 0.52,
            video_zoom_fit: true,
            video_zoom_tenths: 1000,
            window_width: None,
            window_height: None,
            window_x: None,
            window_y: None,
            window_maximized: false,
            dialogs_json: None,
            sort_key: String::new(),
            sort_reverse: false,
            sort_selected_only: false,
            export_format: String::new(),
            export_fps_enabled: false,
            export_fps_mode: String::new(),
            export_input_fps: 24_000.0 / 1_001.0,
            export_output_fps: 25.0,
            export_fps_reverse: false,
            export_clean_enabled: true,
            export_strip_garbage: true,
            export_strip_extra_info: true,
            export_strip_unused_styles: false,
            export_strip_comments: false,
            recent_video_for_sub: BTreeMap::new(),
            recent_line_filter_for_sub: BTreeMap::new(),
            audio_h_zoom: None,
            audio_link_zoom_volume: true,
            grid_column_widths: None,
            layout_view_mode: String::new(),
            recent_videos: Vec::new(),
            recent_timecodes: Vec::new(),
            recent_keyframes: Vec::new(),
            recent_audios: Vec::new(),
            layout_presets: Vec::new(),
            second_sub_per_file: BTreeMap::new(),
            recent_video_for_sub_mru: Vec::new(),
            recent_line_filter_for_sub_mru: Vec::new(),
            second_sub_per_file_mru: Vec::new(),
        },
        unknown: Map::new(),
        playback_speed: 1.0,
        audio_eq_enabled: false,
        audio_eq_active_preset: String::new(),
        audio_eq_bands_db: [0.0; 10],
        audio_eq_profiles: Vec::new(),
        automation: AutomationPrefs::default(),
    }
}

#[allow(clippy::too_many_lines)]
fn try_parse_canonical(json: &str) -> Option<AppSettings> {
    // Fast path: unmodified canonical default settings JSON (single SIMD memcmp).
    if json == DEFAULT_SETTINGS_JSON {
        return Some(AppSettings::default());
    }

    let mut s = Scanner::new(json);
    let mut out = empty_strings_default();

    if !s.eat(b'{') || !s.key_colon(br#""schema_version""#) {
        return None;
    }
    out.schema_version = u32::try_from(s.u64_val()?).ok()?;

    // general
    if !s.comma_key_colon(br#""general""#) || !s.eat(b'{') || !s.key_colon(br#""language""#) {
        return None;
    }
    s.set_string(&mut out.general.language)?;
    if !s.comma_key_colon(br#""check_for_updates""#) {
        return None;
    }
    out.general.check_for_updates = s.bool_val()?;
    if !s.comma_key_colon(br#""max_recent_files""#) {
        return None;
    }
    out.general.max_recent_files = u32::try_from(s.u64_val()?).ok()?;
    if !s.comma_key_colon(br#""undo_levels""#) {
        return None;
    }
    out.general.undo_levels = u32::try_from(s.u64_val()?).ok()?;
    if !s.comma_key_colon(br#""undo_memory_mb""#) {
        return None;
    }
    out.general.undo_memory_mb = u32::try_from(s.u64_val()?).ok()?;
    if !s.comma_key_colon(br#""save_on_close""#) {
        return None;
    }
    out.general.save_on_close = s.bool_val()?;
    let pos_autoload = s.pos;
    if s.comma_key_colon(br#""autoload_linked_files""#) {
        out.general.autoload_linked_files = parse_linked_files_mode(s.str_slice()?)?;
    } else {
        s.pos = pos_autoload;
    }
    let pos_save_ui = s.pos;
    if s.comma_key_colon(br#""save_ui_state_in_script""#) {
        out.general.save_ui_state_in_script = s.bool_val()?;
    } else {
        s.pos = pos_save_ui;
    }
    if !s.eat(b'}') {
        return None;
    }

    // appearance
    if !s.comma_key_colon(br#""appearance""#) || !s.eat(b'{') || !s.key_colon(br#""theme_mode""#) {
        return None;
    }
    out.appearance.theme_mode = match s.str_slice()? {
        "System" => ThemeMode::System,
        "Light" => ThemeMode::Light,
        "Dark" => ThemeMode::Dark,
        "EyeComfortLight" => ThemeMode::EyeComfortLight,
        "EyeComfortDark" => ThemeMode::EyeComfortDark,
        "AquaSplash" => ThemeMode::AquaSplash,
        "EyeComfortAquaSplash" => ThemeMode::EyeComfortAquaSplash,
        _ => return None,
    };
    if !s.comma_key_colon(br#""eye_comfort_strength""#) {
        return None;
    }
    out.appearance.eye_comfort_strength = u8::try_from(s.u64_val()?).ok()?;
    if !s.comma_key_colon(br#""eye_comfort_schedule_enabled""#) {
        return None;
    }
    out.appearance.eye_comfort_schedule_enabled = s.bool_val()?;
    if !s.comma_key_colon(br#""eye_comfort_from_min""#) {
        return None;
    }
    out.appearance.eye_comfort_from_min = u16::try_from(s.u64_val()?).ok()?;
    if !s.comma_key_colon(br#""eye_comfort_to_min""#) {
        return None;
    }
    out.appearance.eye_comfort_to_min = u16::try_from(s.u64_val()?).ok()?;
    if !s.comma_key_colon(br#""show_performance_overlay""#) {
        return None;
    }
    out.appearance.show_performance_overlay = s.bool_val()?;
    if !s.comma_key_colon(br#""grid_font_face""#) {
        return None;
    }
    s.set_string(&mut out.appearance.grid_font_face)?;
    if !s.comma_key_colon(br#""grid_font_size""#) {
        return None;
    }
    out.appearance.grid_font_size = u32::try_from(s.u64_val()?).ok()?;
    if !s.comma_key_colon(br#""edit_box_font_face""#) {
        return None;
    }
    s.set_string(&mut out.appearance.edit_box_font_face)?;
    if !s.comma_key_colon(br#""edit_box_font_size""#) {
        return None;
    }
    out.appearance.edit_box_font_size = u32::try_from(s.u64_val()?).ok()?;
    if !s.eat(b'}') {
        return None;
    }

    // interface
    if !s.comma_key_colon(br#""interface""#) || !s.eat(b'{') || !s.key_colon(br#""show_toolbar""#) {
        return None;
    }
    out.interface.show_toolbar = s.bool_val()?;
    if !s.comma_key_colon(br#""show_video""#) {
        return None;
    }
    out.interface.show_video = s.bool_val()?;
    if !s.comma_key_colon(br#""show_audio""#) {
        return None;
    }
    out.interface.show_audio = s.bool_val()?;
    if !s.comma_key_colon(br#""hide_overrides_mode""#) {
        return None;
    }
    out.interface.hide_overrides_mode = u8::try_from(s.u64_val()?).ok()?;
    if !s.comma_key_colon(br#""hidden_tag_marker""#) {
        return None;
    }
    out.interface.hidden_tag_marker = match s.str_slice()? {
        "AegisubCircle" => HiddenTagMarker::AegisubCircle,
        "SmallDot" => HiddenTagMarker::SmallDot,
        "AegisubSun" => HiddenTagMarker::AegisubSun,
        "None" => HiddenTagMarker::None,
        _ => return None,
    };
    if !s.comma_key_colon(br#""hide_karaoke_only_markers""#) {
        return None;
    }
    out.interface.hide_karaoke_only_markers = s.bool_val()?;
    if !s.comma_key_colon(br#""show_col_layer""#) {
        return None;
    }
    out.interface.show_col_layer = s.bool_val()?;
    if !s.comma_key_colon(br#""show_col_actor""#) {
        return None;
    }
    out.interface.show_col_actor = s.bool_val()?;
    if !s.comma_key_colon(br#""show_col_effect""#) {
        return None;
    }
    out.interface.show_col_effect = s.bool_val()?;
    if !s.comma_key_colon(br#""show_col_margins""#) {
        return None;
    }
    out.interface.show_col_margins = s.bool_val()?;
    if !s.comma_key_colon(br#""show_col_cps""#) {
        return None;
    }
    out.interface.show_col_cps = s.bool_val()?;
    if !s.comma_key_colon(br#""grid_header_color""#) {
        return None;
    }
    s.parse_opt_rgba(&mut out.interface.grid_header_color)?;
    if !s.comma_key_colon(br#""grid_line_num_color""#) {
        return None;
    }
    s.parse_opt_rgba(&mut out.interface.grid_line_num_color)?;
    let p = s.pos;
    if s.comma_key_colon(br#""enable_call_tips""#) {
        out.interface.enable_call_tips = s.bool_val()?;
    } else {
        s.pos = p;
    }
    let p = s.pos;
    if s.comma_key_colon(br#""overwrite_time_boxes""#) {
        out.interface.overwrite_time_boxes = s.bool_val()?;
    } else {
        s.pos = p;
    }
    let p = s.pos;
    if s.comma_key_colon(br#""shift_enter_adds_soft_break""#) {
        out.interface.shift_enter_adds_soft_break = s.bool_val()?;
    } else {
        s.pos = p;
    }
    let p = s.pos;
    if s.comma_key_colon(br#""enable_syntax_highlighting""#) {
        out.interface.enable_syntax_highlighting = s.bool_val()?;
    } else {
        s.pos = p;
    }
    let p = s.pos;
    if s.comma_key_colon(br#""skip_whitespace_translation""#) {
        out.interface.skip_whitespace_translation = s.bool_val()?;
    } else {
        s.pos = p;
    }
    let p = s.pos;
    if s.comma_key_colon(br#""max_chars_per_line""#) {
        out.interface.max_chars_per_line = u32::try_from(s.u64_val()?).ok()?;
    } else {
        s.pos = p;
    }
    let p = s.pos;
    if s.comma_key_colon(br#""cps_warn_threshold""#) {
        out.interface.cps_warn_threshold = u32::try_from(s.u64_val()?).ok()?;
    } else {
        s.pos = p;
    }
    let p = s.pos;
    if s.comma_key_colon(br#""cps_error_threshold""#) {
        out.interface.cps_error_threshold = u32::try_from(s.u64_val()?).ok()?;
    } else {
        s.pos = p;
    }
    let p = s.pos;
    if s.comma_key_colon(br#""ignore_whitespace""#) {
        out.interface.ignore_whitespace = s.bool_val()?;
    } else {
        s.pos = p;
    }
    let p = s.pos;
    if s.comma_key_colon(br#""ignore_punctuation""#) {
        out.interface.ignore_punctuation = s.bool_val()?;
    } else {
        s.pos = p;
    }
    let p = s.pos;
    if s.comma_key_colon(br#""highlight_visible_subtitles""#) {
        out.interface.highlight_visible_subtitles = s.bool_val()?;
    } else {
        s.pos = p;
    }
    if !s.eat(b'}') {
        return None;
    }

    // audio
    if !s.comma_key_colon(br#""audio""#) || !s.eat(b'{') || !s.key_colon(br#""provider""#) {
        return None;
    }
    s.set_string(&mut out.audio.provider)?;
    if !s.comma_key_colon(br#""spectrum""#) {
        return None;
    }
    out.audio.spectrum = s.bool_val()?;
    if !s.comma_key_colon(br#""spectrum_quality""#) {
        return None;
    }
    out.audio.spectrum_quality = u8::try_from(s.u64_val()?).ok()?;
    if !s.comma_key_colon(br#""spectrum_freq_scale""#) {
        return None;
    }
    out.audio.spectrum_freq_scale = u8::try_from(s.u64_val()?).ok()?;
    if !s.comma_key_colon(br#""spectrum_cutoff""#) {
        return None;
    }
    out.audio.spectrum_cutoff = s.i64_val()?;
    if !s.comma_key_colon(br#""medusa_hotkeys""#) {
        return None;
    }
    out.audio.medusa_hotkeys = s.bool_val()?;
    if !s.comma_key_colon(br#""auto_focus""#) {
        return None;
    }
    out.audio.auto_focus = s.bool_val()?;
    if !s.comma_key_colon(br#""auto_commit""#) {
        return None;
    }
    out.audio.auto_commit = s.bool_val()?;
    if !s.comma_key_colon(br#""lead_in_ms""#) {
        return None;
    }
    out.audio.lead_in_ms = s.i64_val()?;
    if !s.comma_key_colon(br#""lead_out_ms""#) {
        return None;
    }
    out.audio.lead_out_ms = s.i64_val()?;
    if !s.comma_key_colon(br#""cache_ram_mb""#) {
        return None;
    }
    out.audio.cache_ram_mb = u32::try_from(s.u64_val()?).ok()?;
    if !s.comma_key_colon(br#""auto_snap_keyframes""#) {
        return None;
    }
    out.audio.auto_snap_keyframes = s.bool_val()?;
    if !s.comma_key_colon(br#""snap_to_lines""#) {
        return None;
    }
    out.audio.snap_to_lines = s.bool_val()?;
    if !s.comma_key_colon(br#""snap_distance_px""#) {
        return None;
    }
    out.audio.snap_distance_px = u32::try_from(s.u64_val()?).ok()?;
    if !s.comma_key_colon(br#""smart_timing""#) {
        return None;
    }
    out.audio.smart_timing = s.bool_val()?;
    if !s.comma_key_colon(br#""spatial_audio""#) {
        return None;
    }
    out.audio.spatial_audio = s.bool_val()?;
    let p = s.pos;
    if s.comma_key_colon(br#""spectrum_scheme""#) {
        out.audio.spectrum_scheme = u8::try_from(s.u64_val()?).ok()?;
    } else {
        s.pos = p;
    }
    let p = s.pos;
    if s.comma_key_colon(br#""wheel_default_zoom""#) {
        out.audio.wheel_default_zoom = s.bool_val()?;
    } else {
        s.pos = p;
    }
    let p = s.pos;
    if s.comma_key_colon(br#""lock_scroll_on_cursor""#) {
        out.audio.lock_scroll_on_cursor = s.bool_val()?;
    } else {
        s.pos = p;
    }
    let p = s.pos;
    if s.comma_key_colon(br#""play_on_video_step""#) {
        out.audio.play_on_video_step = s.bool_val()?;
    } else {
        s.pos = p;
    }
    let p = s.pos;
    if s.comma_key_colon(br#""left_drag_moves_end""#) {
        out.audio.left_drag_moves_end = s.bool_val()?;
    } else {
        s.pos = p;
    }
    let p = s.pos;
    if s.comma_key_colon(br#""inactive_lines_mode""#) {
        out.audio.inactive_lines_mode = u8::try_from(s.u64_val()?).ok()?;
    } else {
        s.pos = p;
    }
    let p = s.pos;
    if s.comma_key_colon(br#""include_commented_inactive""#) {
        out.audio.include_commented_inactive = s.bool_val()?;
    } else {
        s.pos = p;
    }
    let p = s.pos;
    if s.comma_key_colon(br#""draw_keyframes_dialogue""#) {
        out.audio.draw_keyframes_dialogue = s.bool_val()?;
    } else {
        s.pos = p;
    }
    let p = s.pos;
    if s.comma_key_colon(br#""draw_keyframes_karaoke""#) {
        out.audio.draw_keyframes_karaoke = s.bool_val()?;
    } else {
        s.pos = p;
    }
    let p = s.pos;
    if s.comma_key_colon(br#""draw_cursor_time""#) {
        out.audio.draw_cursor_time = s.bool_val()?;
    } else {
        s.pos = p;
    }
    let p = s.pos;
    if s.comma_key_colon(br#""draw_video_position""#) {
        out.audio.draw_video_position = s.bool_val()?;
    } else {
        s.pos = p;
    }
    let pos_before_spatial_mode = s.pos;
    if s.comma_key_colon(br#""spatial_mode""#) {
        out.audio.spatial_mode = parse_spatial_mode(s.str_slice()?)?;
    } else {
        s.pos = pos_before_spatial_mode;
    }
    if !s.eat(b'}') {
        return None;
    }

    // video
    if !s.comma_key_colon(br#""video""#) || !s.eat(b'{') || !s.key_colon(br#""provider""#) {
        return None;
    }
    s.set_string(&mut out.video.provider)?;
    if !s.comma_key_colon(br#""subtitle_provider""#) {
        return None;
    }
    s.set_string(&mut out.video.subtitle_provider)?;
    if !s.comma_key_colon(br#""default_zoom_idx""#) {
        return None;
    }
    out.video.default_zoom_idx = u8::try_from(s.u64_val()?).ok()?;
    if !s.comma_key_colon(br#""fast_jump_step""#) {
        return None;
    }
    out.video.fast_jump_step = s.i64_val()?;
    if !s.comma_key_colon(br#""check_script_res""#) {
        return None;
    }
    out.video.check_script_res = u8::try_from(s.u64_val()?).ok()?;
    if !s.comma_key_colon(br#""detached_video""#) {
        return None;
    }
    out.video.detached_video = s.bool_val()?;
    if !s.comma_key_colon(br#""detached_video_x""#) {
        return None;
    }
    out.video.detached_video_x = i32::try_from(s.i64_val()?).ok()?;
    if !s.comma_key_colon(br#""detached_video_y""#) {
        return None;
    }
    out.video.detached_video_y = i32::try_from(s.i64_val()?).ok()?;
    if !s.comma_key_colon(br#""detached_video_w""#) {
        return None;
    }
    out.video.detached_video_w = u32::try_from(s.u64_val()?).ok()?;
    if !s.comma_key_colon(br#""detached_video_h""#) {
        return None;
    }
    out.video.detached_video_h = u32::try_from(s.u64_val()?).ok()?;
    if !s.comma_key_colon(br#""idle_preindex_siblings""#) {
        return None;
    }
    out.video.idle_preindex_siblings = s.bool_val()?;
    if !s.comma_key_colon(br#""index_cache_max_mb""#) {
        return None;
    }
    out.video.index_cache_max_mb = s.u64_val()?;
    if !s.comma_key_colon(br#""scene_detection""#) {
        return None;
    }
    out.video.scene_detection = s.bool_val()?;
    if !s.comma_key_colon(br#""frame_cache_max_mb""#) {
        return None;
    }
    out.video.frame_cache_max_mb = s.u64_val()?;
    let p = s.pos;
    if s.comma_key_colon(br#""auto_open_audio""#) {
        out.video.auto_open_audio = s.bool_val()?;
    } else {
        s.pos = p;
    }
    let p = s.pos;
    if s.comma_key_colon(br#""show_keyframes_slider""#) {
        out.video.show_keyframes_slider = s.bool_val()?;
    } else {
        s.pos = p;
    }
    let p = s.pos;
    if s.comma_key_colon(br#""visual_tools_on_hover_only""#) {
        out.video.visual_tools_on_hover_only = s.bool_val()?;
    } else {
        s.pos = p;
    }
    let p = s.pos;
    if s.comma_key_colon(br#""screenshot_path""#) {
        s.set_string(&mut out.video.screenshot_path)?;
    } else {
        s.pos = p;
        out.video.screenshot_path.push_str("?video");
    }
    let p = s.pos;
    if s.comma_key_colon(br#""use_first_video_res""#) {
        out.video.use_first_video_res = s.bool_val()?;
    } else {
        s.pos = p;
    }
    let p = s.pos;
    if s.comma_key_colon(br#""default_res_x""#) {
        out.video.default_res_x = u32::try_from(s.u64_val()?).ok()?;
    } else {
        s.pos = p;
    }
    let p = s.pos;
    if s.comma_key_colon(br#""default_res_y""#) {
        out.video.default_res_y = u32::try_from(s.u64_val()?).ok()?;
    } else {
        s.pos = p;
    }
    let pos_before_hdr = s.pos;
    if s.comma_key_colon(br#""hdr_mode""#) {
        out.video.hdr_mode = parse_hdr_mode(s.str_slice()?)?;
    } else {
        s.pos = pos_before_hdr;
    }
    let pos_before_deint = s.pos;
    if s.comma_key_colon(br#""deinterlace_mode""#) {
        out.video.deinterlace_mode = parse_deinterlace_mode(s.str_slice()?)?;
    } else {
        s.pos = pos_before_deint;
    }
    if !s.eat(b'}') {
        return None;
    }

    // timing
    if !s.comma_key_colon(br#""timing""#)
        || !s.eat(b'{')
        || !s.key_colon(br#""default_duration_ms""#)
    {
        return None;
    }
    out.timing.default_duration_ms = s.i64_val()?;
    if !s.comma_key_colon(br#""enable_lead_in""#) {
        return None;
    }
    out.timing.enable_lead_in = s.bool_val()?;
    if !s.comma_key_colon(br#""enable_lead_out""#) {
        return None;
    }
    out.timing.enable_lead_out = s.bool_val()?;
    if !s.comma_key_colon(br#""enable_adjacent""#) {
        return None;
    }
    out.timing.enable_adjacent = s.bool_val()?;
    if !s.comma_key_colon(br#""enable_keyframe""#) {
        return None;
    }
    out.timing.enable_keyframe = s.bool_val()?;
    if !s.comma_key_colon(br#""adjacent_threshold_ms""#) {
        return None;
    }
    out.timing.adjacent_threshold_ms = s.i64_val()?;
    if !s.comma_key_colon(br#""adjacent_bias""#) {
        return None;
    }
    out.timing.adjacent_bias = s.f64_val()?;
    if !s.comma_key_colon(br#""key_start_before""#) {
        return None;
    }
    out.timing.key_start_before = s.i64_val()?;
    if !s.comma_key_colon(br#""key_start_after""#) {
        return None;
    }
    out.timing.key_start_after = s.i64_val()?;
    if !s.comma_key_colon(br#""key_end_before""#) {
        return None;
    }
    out.timing.key_end_before = s.i64_val()?;
    if !s.comma_key_colon(br#""key_end_after""#) {
        return None;
    }
    out.timing.key_end_after = s.i64_val()?;
    if !s.eat(b'}') {
        return None;
    }

    // autosave
    if !s.comma_key_colon(br#""autosave""#) || !s.eat(b'{') || !s.key_colon(br#""enabled""#) {
        return None;
    }
    out.autosave.enabled = s.bool_val()?;
    if !s.comma_key_colon(br#""interval_seconds""#) {
        return None;
    }
    out.autosave.interval_seconds = s.u64_val()?;
    if !s.comma_key_colon(br#""on_every_change""#) {
        return None;
    }
    out.autosave.on_every_change = s.bool_val()?;
    if !s.comma_key_colon(br#""backup_enabled""#) {
        return None;
    }
    out.autosave.backup_enabled = s.bool_val()?;
    if !s.comma_key_colon(br#""keep_count""#) {
        return None;
    }
    out.autosave.keep_count = usize::try_from(s.u64_val()?).ok()?;
    let pos_before_age = s.pos;
    if s.comma_key_colon(br#""max_age_days""#) {
        out.autosave.max_age_days = u32::try_from(s.u64_val()?).ok()?;
    } else {
        s.pos = pos_before_age;
    }
    if !s.eat(b'}') {
        return None;
    }

    // paths
    if !s.comma_key_colon(br#""paths""#) || !s.eat(b'{') || !s.key_colon(br#""autosave_dir""#) {
        return None;
    }
    s.set_string(&mut out.paths.autosave_dir)?;
    if !s.comma_key_colon(br#""autobackup_dir""#) {
        return None;
    }
    s.set_string(&mut out.paths.autobackup_dir)?;
    if !s.comma_key_colon(br#""styles_catalog_dir""#) {
        return None;
    }
    s.set_string(&mut out.paths.styles_catalog_dir)?;
    if !s.eat(b'}') {
        return None;
    }

    // spellcheck
    if !s.comma_key_colon(br#""spellcheck""#) || !s.eat(b'{') || !s.key_colon(br#""enabled""#) {
        return None;
    }
    out.spellcheck.enabled = s.bool_val()?;
    if !s.comma_key_colon(br#""language""#) {
        return None;
    }
    s.set_string(&mut out.spellcheck.language)?;
    if !s.comma_key_colon(br#""tone_style""#) {
        return None;
    }
    s.set_string(&mut out.spellcheck.tone_style)?;
    if !s.comma_key_colon(br#""dict_dir""#) {
        return None;
    }
    s.parse_opt_string(&mut out.spellcheck.dict_dir)?;
    if !s.comma_key_colon(br#""user_dictionary""#) {
        return None;
    }
    s.parse_string_vec(&mut out.spellcheck.user_dictionary)?;
    if !s.eat(b'}') {
        return None;
    }

    // advanced
    if !s.comma_key_colon(br#""advanced""#) || !s.eat(b'{') || !s.key_colon(br#""worker_threads""#)
    {
        return None;
    }
    out.advanced.worker_threads = u16::try_from(s.u64_val()?).ok()?;
    if !s.comma_key_colon(br#""hardware_decode""#) {
        return None;
    }
    out.advanced.hardware_decode = s.bool_val()?;
    if !s.comma_key_colon(br#""log_max_entries""#) {
        return None;
    }
    out.advanced.log_max_entries = usize::try_from(s.u64_val()?).ok()?;
    if !s.eat(b'}') {
        return None;
    }

    // ui_state
    if s.b
        .get(s.pos..)
        .is_some_and(|rest| rest.starts_with(DEFAULT_UI_STATE_JSON.as_bytes()))
    {
        s.pos += DEFAULT_UI_STATE_JSON.len();
        "Start".clone_into(&mut out.ui_state.sort_key);
        "Ass".clone_into(&mut out.ui_state.export_format);
        "CfrToCfr".clone_into(&mut out.ui_state.export_fps_mode);
    } else {
        // ui_state (non-default field-by-field)
        if !s.comma_key_colon(br#""ui_state""#)
            || !s.eat(b'{')
            || !s.key_colon(br#""audio_h_zoom_ms_per_px""#)
        {
            return None;
        }
        out.ui_state.audio_h_zoom_ms_per_px = s.f64_val()?;
        if !s.comma_key_colon(br#""audio_v_zoom""#) {
            return None;
        }
        out.ui_state.audio_v_zoom = s.f32_val()?;
        if !s.comma_key_colon(br#""audio_volume""#) {
            return None;
        }
        out.ui_state.audio_volume = s.f32_val()?;
        if !s.comma_key_colon(br#""audio_spectrum_mode""#) {
            return None;
        }
        out.ui_state.audio_spectrum_mode = s.bool_val()?;
        if !s.comma_key_colon(br#""top_height_ratio""#) {
            return None;
        }
        out.ui_state.top_height_ratio = s.f32_val()?;
        if !s.comma_key_colon(br#""video_width_ratio""#) {
            return None;
        }
        out.ui_state.video_width_ratio = s.f32_val()?;
        if !s.comma_key_colon(br#""audio_height_ratio""#) {
            return None;
        }
        out.ui_state.audio_height_ratio = s.f32_val()?;
        if !s.comma_key_colon(br#""video_zoom_fit""#) {
            return None;
        }
        out.ui_state.video_zoom_fit = s.bool_val()?;
        if !s.comma_key_colon(br#""video_zoom_tenths""#) {
            return None;
        }
        out.ui_state.video_zoom_tenths = u16::try_from(s.u64_val()?).ok()?;
        if !s.comma_key_colon(br#""window_width""#) {
            return None;
        }
        s.parse_opt_f32(&mut out.ui_state.window_width)?;
        if !s.comma_key_colon(br#""window_height""#) {
            return None;
        }
        s.parse_opt_f32(&mut out.ui_state.window_height)?;
        if !s.comma_key_colon(br#""window_x""#) {
            return None;
        }
        s.parse_opt_f32(&mut out.ui_state.window_x)?;
        if !s.comma_key_colon(br#""window_y""#) {
            return None;
        }
        s.parse_opt_f32(&mut out.ui_state.window_y)?;
        if !s.comma_key_colon(br#""window_maximized""#) {
            return None;
        }
        out.ui_state.window_maximized = s.bool_val()?;
        if !s.comma_key_colon(br#""dialogs_json""#) {
            return None;
        }
        s.parse_opt_string(&mut out.ui_state.dialogs_json)?;
        if !s.comma_key_colon(br#""sort_key""#) {
            return None;
        }
        s.set_string(&mut out.ui_state.sort_key)?;
        if !s.comma_key_colon(br#""sort_reverse""#) {
            return None;
        }
        out.ui_state.sort_reverse = s.bool_val()?;
        if !s.comma_key_colon(br#""sort_selected_only""#) {
            return None;
        }
        out.ui_state.sort_selected_only = s.bool_val()?;
        if !s.comma_key_colon(br#""export_format""#) {
            return None;
        }
        s.set_string(&mut out.ui_state.export_format)?;
        if !s.comma_key_colon(br#""export_fps_enabled""#) {
            return None;
        }
        out.ui_state.export_fps_enabled = s.bool_val()?;
        if !s.comma_key_colon(br#""export_fps_mode""#) {
            return None;
        }
        s.set_string(&mut out.ui_state.export_fps_mode)?;
        if !s.comma_key_colon(br#""export_input_fps""#) {
            return None;
        }
        out.ui_state.export_input_fps = s.f64_val()?;
        if !s.comma_key_colon(br#""export_output_fps""#) {
            return None;
        }
        out.ui_state.export_output_fps = s.f64_val()?;
        if !s.comma_key_colon(br#""export_fps_reverse""#) {
            return None;
        }
        out.ui_state.export_fps_reverse = s.bool_val()?;
        if !s.comma_key_colon(br#""export_clean_enabled""#) {
            return None;
        }
        out.ui_state.export_clean_enabled = s.bool_val()?;
        if !s.comma_key_colon(br#""export_strip_garbage""#) {
            return None;
        }
        out.ui_state.export_strip_garbage = s.bool_val()?;
        if !s.comma_key_colon(br#""export_strip_extra_info""#) {
            return None;
        }
        out.ui_state.export_strip_extra_info = s.bool_val()?;
        if !s.comma_key_colon(br#""export_strip_unused_styles""#) {
            return None;
        }
        out.ui_state.export_strip_unused_styles = s.bool_val()?;
        if !s.comma_key_colon(br#""export_strip_comments""#) {
            return None;
        }
        out.ui_state.export_strip_comments = s.bool_val()?;
        if !s.comma_key_colon(br#""recent_video_for_sub""#) {
            return None;
        }
        s.parse_string_map(&mut out.ui_state.recent_video_for_sub)?;
        if s.comma_key_colon(br#""recent_line_filter_for_sub""#) {
            s.parse_string_map(&mut out.ui_state.recent_line_filter_for_sub)?;
            let pos_before_hz = s.pos;
            if s.comma_key_colon(br#""audio_h_zoom""#) {
                s.parse_opt_f32(&mut out.ui_state.audio_h_zoom)?;
            } else {
                s.pos = pos_before_hz;
            }
            let pos_before_link = s.pos;
            if s.comma_key_colon(br#""audio_link_zoom_volume""#) {
                out.ui_state.audio_link_zoom_volume = s.bool_val()?;
            } else {
                s.pos = pos_before_link;
            }
            let pos_before_widths = s.pos;
            if s.comma_key_colon(br#""grid_column_widths""#) {
                s.parse_opt_f32_array_12(&mut out.ui_state.grid_column_widths)?;
            } else {
                s.pos = pos_before_widths;
            }
            let pos_before_layout = s.pos;
            if s.comma_key_colon(br#""layout_view_mode""#) {
                s.set_string(&mut out.ui_state.layout_view_mode)?;
            } else {
                s.pos = pos_before_layout;
            }
            let recent_vid_pos = s.pos;
            if s.comma_key_colon(br#""recent_videos""#) {
                s.parse_string_vec(&mut out.ui_state.recent_videos)?;
            } else {
                s.pos = recent_vid_pos;
            }
            let recent_tc_pos = s.pos;
            if s.comma_key_colon(br#""recent_timecodes""#) {
                s.parse_string_vec(&mut out.ui_state.recent_timecodes)?;
            } else {
                s.pos = recent_tc_pos;
            }
            let recent_kf_pos = s.pos;
            if s.comma_key_colon(br#""recent_keyframes""#) {
                s.parse_string_vec(&mut out.ui_state.recent_keyframes)?;
            } else {
                s.pos = recent_kf_pos;
            }
            let recent_aud_pos = s.pos;
            if s.comma_key_colon(br#""recent_audios""#) {
                s.parse_string_vec(&mut out.ui_state.recent_audios)?;
            } else {
                s.pos = recent_aud_pos;
            }
            let pos_before_presets = s.pos;
            if s.comma_key_colon(br#""layout_presets""#) {
                return None;
            }
            s.pos = pos_before_presets;
            let pos_before_second = s.pos;
            if s.comma_key_colon(br#""second_sub_per_file""#) {
                return None;
            }
            s.pos = pos_before_second;
            for (mru_key, dst_vec) in [
                (
                    br#""_recent_video_for_sub_mru""#.as_slice(),
                    &mut out.ui_state.recent_video_for_sub_mru,
                ),
                (
                    br#""_recent_line_filter_for_sub_mru""#.as_slice(),
                    &mut out.ui_state.recent_line_filter_for_sub_mru,
                ),
                (
                    br#""_second_sub_per_file_mru""#.as_slice(),
                    &mut out.ui_state.second_sub_per_file_mru,
                ),
            ] {
                let p = s.pos;
                if s.comma_key_colon(mru_key) {
                    s.parse_string_vec(dst_vec)?;
                } else {
                    s.pos = p;
                }
            }
            if !s.eat(b'}') {
                return None;
            }
        } else if !s.eat(b'}') {
            return None;
        }
    }

    // Wave 2 tail (optional for backwards compatibility with older settings.json)
    if s.b
        .get(s.pos..)
        .is_some_and(|rest| rest.starts_with(DEFAULT_WAVE2_TAIL_JSON.as_bytes()))
    {
        s.pos += DEFAULT_WAVE2_TAIL_JSON.len();
        "flat".clone_into(&mut out.audio_eq_active_preset);
        let pos_before_auto = s.pos;
        if s.comma_key_colon(br#""automation""#) {
            parse_automation(&mut s, &mut out.automation)?;
        } else {
            s.pos = pos_before_auto;
        }
        if !s.eat(b'}') || s.peek().is_some() {
            return None;
        }
        return Some(out);
    }

    if s.peek() == Some(b'}') {
        s.pos += 1;
        if s.peek().is_some() {
            return None;
        }
        "flat".clone_into(&mut out.audio_eq_active_preset);
        return Some(out);
    }

    if !s.comma_key_colon(br#""playback_speed""#) {
        return None;
    }
    out.playback_speed = s.f64_val()?;
    if !s.comma_key_colon(br#""audio_eq_enabled""#) {
        return None;
    }
    out.audio_eq_enabled = s.bool_val()?;
    if !s.comma_key_colon(br#""audio_eq_active_preset""#) {
        return None;
    }
    s.set_string(&mut out.audio_eq_active_preset)?;
    if !s.comma_key_colon(br#""audio_eq_bands_db""#) {
        return None;
    }
    s.parse_f32_array(&mut out.audio_eq_bands_db)?;
    if !s.comma_key_colon(br#""audio_eq_profiles""#) {
        return None;
    }
    s.parse_eq_profiles(&mut out.audio_eq_profiles)?;

    let pos_before_auto = s.pos;
    if s.comma_key_colon(br#""automation""#) {
        parse_automation(&mut s, &mut out.automation)?;
    } else {
        s.pos = pos_before_auto;
    }

    if !s.eat(b'}') || s.peek().is_some() {
        return None;
    }
    Some(out)
}

#[allow(clippy::too_many_lines)]
pub fn try_parse(json: &str) -> Option<AppSettings> {
    if let Some(parsed) = try_parse_canonical(json) {
        return Some(parsed);
    }
    let mut sc = Scanner::new(json);
    let mut out = empty_strings_default();
    let mut seen_sections = 0u16;
    let mut seen_top = 0u32;

    sc.object(|k, s| {
        match k {
            "schema_version" => {
                mark_seen(&mut seen_top, 0)?;
                out.schema_version = u32::try_from(s.u64_val()?).ok()?;
            }
            "general" => {
                mark_seen(&mut seen_top, 1)?;
                parse_general(s, &mut out.general)?;
                seen_sections |= 1 << 0;
            }
            "appearance" => {
                mark_seen(&mut seen_top, 2)?;
                parse_appearance(s, &mut out.appearance)?;
                seen_sections |= 1 << 1;
            }
            "interface" => {
                mark_seen(&mut seen_top, 3)?;
                parse_interface(s, &mut out.interface)?;
            }
            "audio" => {
                mark_seen(&mut seen_top, 4)?;
                parse_audio(s, &mut out.audio)?;
                seen_sections |= 1 << 2;
            }
            "video" => {
                mark_seen(&mut seen_top, 5)?;
                parse_video(s, &mut out.video)?;
                seen_sections |= 1 << 3;
            }
            "timing" => {
                mark_seen(&mut seen_top, 6)?;
                parse_timing(s, &mut out.timing)?;
            }
            "autosave" => {
                mark_seen(&mut seen_top, 7)?;
                parse_autosave(s, &mut out.autosave)?;
            }
            "paths" => {
                mark_seen(&mut seen_top, 8)?;
                parse_paths(s, &mut out.paths)?;
                seen_sections |= 1 << 4;
            }
            "spellcheck" => {
                mark_seen(&mut seen_top, 9)?;
                parse_spellcheck(s, &mut out.spellcheck)?;
                seen_sections |= 1 << 5;
            }
            "advanced" => {
                mark_seen(&mut seen_top, 10)?;
                parse_advanced(s, &mut out.advanced)?;
            }
            "ui_state" => {
                mark_seen(&mut seen_top, 11)?;
                parse_ui_state(s, &mut out.ui_state)?;
                seen_sections |= 1 << 6;
            }
            "playback_speed" => {
                mark_seen(&mut seen_top, 12)?;
                out.playback_speed = s.f64_val()?;
            }
            "audio_eq_enabled" => {
                mark_seen(&mut seen_top, 13)?;
                out.audio_eq_enabled = s.bool_val()?;
            }
            "audio_eq_active_preset" => {
                mark_seen(&mut seen_top, 14)?;
                s.set_string(&mut out.audio_eq_active_preset)?;
                seen_sections |= 1 << 7;
            }
            "audio_eq_bands_db" => {
                mark_seen(&mut seen_top, 15)?;
                s.parse_f32_array(&mut out.audio_eq_bands_db)?;
            }
            "audio_eq_profiles" => {
                mark_seen(&mut seen_top, 16)?;
                s.parse_eq_profiles(&mut out.audio_eq_profiles)?;
            }
            "automation" => {
                mark_seen(&mut seen_top, 17)?;
                parse_automation(s, &mut out.automation)?;
            }
            _ => return None,
        }
        Some(())
    })?;
    if sc.peek().is_some() {
        return None;
    }
    // Populate default Strings only for omitted sections (never on full settings files).
    if seen_sections != 0b1111_1111 {
        if seen_sections & (1 << 0) == 0 {
            "en_US".clone_into(&mut out.general.language);
        }
        if seen_sections & (1 << 1) == 0 {
            "HLouis Sans".clone_into(&mut out.appearance.grid_font_face);
            "HLouis Sans".clone_into(&mut out.appearance.edit_box_font_face);
        }
        if seen_sections & (1 << 2) == 0 {
            "FFmpegSource".clone_into(&mut out.audio.provider);
        }
        if seen_sections & (1 << 3) == 0 {
            "FFmpegSource".clone_into(&mut out.video.provider);
            "libass".clone_into(&mut out.video.subtitle_provider);
            "?video".clone_into(&mut out.video.screenshot_path);
        }
        if seen_sections & (1 << 4) == 0 {
            "?user/autosave".clone_into(&mut out.paths.autosave_dir);
            "?user/autoback".clone_into(&mut out.paths.autobackup_dir);
            "?user/catalog".clone_into(&mut out.paths.styles_catalog_dir);
        }
        if seen_sections & (1 << 5) == 0 {
            "auto".clone_into(&mut out.spellcheck.language);
            "traditional".clone_into(&mut out.spellcheck.tone_style);
        }
        if seen_sections & (1 << 6) == 0 {
            "Start".clone_into(&mut out.ui_state.sort_key);
            "Ass".clone_into(&mut out.ui_state.export_format);
            "CfrToCfr".clone_into(&mut out.ui_state.export_fps_mode);
        }
        if seen_sections & (1 << 7) == 0 {
            "flat".clone_into(&mut out.audio_eq_active_preset);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fast_load_and_fast_save_match_serde_across_all_spatial_sound_modes() {
        for mode in [
            SpatialSoundMode::Auto,
            SpatialSoundMode::System,
            SpatialSoundMode::HLouis,
            SpatialSoundMode::Off,
        ] {
            let mut s = AppSettings::default();
            s.audio.set_spatial_mode(mode);

            let saved = crate::fast_save::save_json(&s).expect("fast_save");
            let serde_pretty = serde_json::to_string_pretty(&s).expect("serde_pretty");
            assert_eq!(saved, serde_pretty, "mode={mode:?}: fast_save != serde");

            if matches!(mode, SpatialSoundMode::Auto) {
                assert!(!saved.contains("\"spatial_mode\""));
            } else {
                assert!(saved.contains("\"spatial_mode\""));
            }

            let canonical = try_parse(&saved).expect("canonical fast_load");
            let serde_back: AppSettings = serde_json::from_str(&saved).expect("serde load");
            assert_eq!(canonical, serde_back, "mode={mode:?}: canonical != serde");
            assert_eq!(canonical.audio.spatial_mode, mode);

            let compact = serde_json::to_string(&s).expect("compact serde");
            let general = try_parse(&compact).expect("general fast_load");
            assert_eq!(general, serde_back, "mode={mode:?}: general != serde");
        }
    }
}
