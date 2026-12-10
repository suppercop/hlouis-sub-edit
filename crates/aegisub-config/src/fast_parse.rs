//! Fast zero-copy byte-slice parsers for Aegisub colors, `config.json`, and `hotkey.json`.
//!
//! Any backslash escape, malformed JSON, or non-object root returns `None` so callers fall back
//! to `serde_json` with 100% identical semantics and error reporting.

use crate::{
    AudioSettings, AutosaveSettings, GridColors, GridColumns, GridSettings, HotkeySettings,
    ImportedSettings, KeyCombo, LayoutSettings, MappedHotkey, RgbaColor, TimingSettings,
    UnmappedHotkey, VideoSettings, map_aegisub_command,
};

enum Parsed<T> {
    Value(T),
    Mismatch,
}

const SEEN_LANGUAGE: u8 = 1 << 0;
const SEEN_EDIT_FONT: u8 = 1 << 1;
const SEEN_GRID_FONT: u8 = 1 << 2;
const SEEN_VIDEO_PROVIDER: u8 = 1 << 3;
const SEEN_SUB_PROVIDER: u8 = 1 << 4;
const SEEN_AUDIO_PROVIDER: u8 = 1 << 5;
const SEEN_AUTOSAVE_DIR: u8 = 1 << 6;
const SEEN_AUTOBACKUP_DIR: u8 = 1 << 7;

#[inline]
const fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[inline]
const fn hex_byte(hi: u8, lo: u8) -> Option<u8> {
    let Some(h) = hex_nibble(hi) else {
        return None;
    };
    let Some(l) = hex_nibble(lo) else {
        return None;
    };
    Some((h << 4) | l)
}

#[inline]
fn skip_ascii_ws(bytes: &[u8], idx: &mut usize) {
    while *idx < bytes.len() && bytes[*idx].is_ascii_whitespace() {
        *idx += 1;
    }
}

#[inline]
fn parse_ascii_u8(bytes: &[u8], idx: &mut usize) -> Option<u8> {
    skip_ascii_ws(bytes, idx);
    let start = *idx;
    let mut val = 0u16;
    while *idx < bytes.len() {
        let d = bytes[*idx].wrapping_sub(b'0');
        if d > 9 {
            break;
        }
        val = val * 10 + u16::from(d);
        if val > 255 {
            return None;
        }
        *idx += 1;
    }
    if *idx == start {
        return None;
    }
    skip_ascii_ws(bytes, idx);
    #[allow(clippy::cast_possible_truncation)]
    Some(val as u8)
}

#[inline]
const fn is_rgba_prefix(bytes: &[u8]) -> bool {
    bytes.len() >= 6
        && (bytes[0] | 0x20) == b'r'
        && (bytes[1] | 0x20) == b'g'
        && (bytes[2] | 0x20) == b'b'
        && (bytes[3] | 0x20) == b'a'
        && bytes[4] == b'('
}

#[inline]
const fn is_rgb_prefix(bytes: &[u8]) -> bool {
    bytes.len() >= 5
        && (bytes[0] | 0x20) == b'r'
        && (bytes[1] | 0x20) == b'g'
        && (bytes[2] | 0x20) == b'b'
        && bytes[3] == b'('
}

#[inline]
fn parse_rgb_func(bytes: &[u8]) -> Option<RgbaColor> {
    let len = bytes.len();
    if is_rgba_prefix(bytes) {
        let inner = &bytes[5..len - 1];
        let mut idx = 0usize;
        let red = parse_ascii_u8(inner, &mut idx)?;
        if idx >= inner.len() || inner[idx] != b',' {
            return None;
        }
        idx += 1;
        let green = parse_ascii_u8(inner, &mut idx)?;
        if idx >= inner.len() || inner[idx] != b',' {
            return None;
        }
        idx += 1;
        let blue = parse_ascii_u8(inner, &mut idx)?;
        if idx >= inner.len() || inner[idx] != b',' {
            return None;
        }
        idx += 1;
        skip_ascii_ws(inner, &mut idx);
        let mut end = inner.len();
        while end > idx && inner[end - 1].is_ascii_whitespace() {
            end -= 1;
        }
        let a_bytes = &inner[idx..end];
        if a_bytes.is_empty() {
            return None;
        }
        let alpha = parse_alpha_component(a_bytes)?;
        return Some(RgbaColor {
            r: red,
            g: green,
            b: blue,
            a: alpha,
        });
    }
    if is_rgb_prefix(bytes) {
        let inner = &bytes[4..len - 1];
        let mut idx = 0usize;
        let red = parse_ascii_u8(inner, &mut idx)?;
        if idx >= inner.len() || inner[idx] != b',' {
            return None;
        }
        idx += 1;
        let green = parse_ascii_u8(inner, &mut idx)?;
        if idx >= inner.len() || inner[idx] != b',' {
            return None;
        }
        idx += 1;
        let blue = parse_ascii_u8(inner, &mut idx)?;
        if idx != inner.len() {
            return None;
        }
        return Some(RgbaColor::rgb(red, green, blue));
    }
    None
}

/// Fast byte-level parser for Aegisub color strings (`rgb(...)`, `rgba(...)`, `#RRGGBB[AA]`,
/// `&H[AA]BBGGRR&`).
#[must_use]
pub(crate) fn parse_aegisub_color(raw: &str) -> Option<RgbaColor> {
    let trimmed = raw.trim();
    let bytes = trimmed.as_bytes();
    let len = bytes.len();
    if len < 7 {
        return None;
    }

    match bytes[0] {
        b'#' => {
            if len == 7 {
                return Some(RgbaColor::rgb(
                    hex_byte(bytes[1], bytes[2])?,
                    hex_byte(bytes[3], bytes[4])?,
                    hex_byte(bytes[5], bytes[6])?,
                ));
            }
            if len == 9 {
                return Some(RgbaColor {
                    r: hex_byte(bytes[1], bytes[2])?,
                    g: hex_byte(bytes[3], bytes[4])?,
                    b: hex_byte(bytes[5], bytes[6])?,
                    a: hex_byte(bytes[7], bytes[8])?,
                });
            }
            None
        }
        b'&' if matches!(bytes[1], b'H' | b'h') => {
            let hex_end = if bytes[len - 1] == b'&' { len - 1 } else { len };
            let hex = &bytes[2..hex_end];
            if hex.len() == 6 {
                return Some(RgbaColor::rgb(
                    hex_byte(hex[4], hex[5])?,
                    hex_byte(hex[2], hex[3])?,
                    hex_byte(hex[0], hex[1])?,
                ));
            }
            if hex.len() == 8 {
                let ass_a = hex_byte(hex[0], hex[1])?;
                return Some(RgbaColor {
                    r: hex_byte(hex[6], hex[7])?,
                    g: hex_byte(hex[4], hex[5])?,
                    b: hex_byte(hex[2], hex[3])?,
                    a: 255 - ass_a,
                });
            }
            None
        }
        b'r' | b'R' if bytes[len - 1] == b')' => parse_rgb_func(bytes),
        _ => None,
    }
}

/// Precomputed `255.0 / 10^k` factors for `k = 0..=6` so fractional alpha parsing avoids division.
const INV_SCALE_255: [f32; 7] = [255.0, 25.5, 2.55, 0.255, 0.0255, 0.002_55, 0.000_255];

#[inline]
fn parse_alpha_component(a_bytes: &[u8]) -> Option<u8> {
    let n = a_bytes.len();
    // Fast path for fractional alpha `0.xx` or `1.0...` (up to 6 fractional digits, no division).
    if (3..=8).contains(&n)
        && a_bytes[1] == b'.'
        && (a_bytes[0] == b'0' || (a_bytes[0] == b'1' && a_bytes[2..].iter().all(|&b| b == b'0')))
    {
        let mut frac_int = u32::from(a_bytes[0] - b'0');
        let mut ok = true;
        for &ch in &a_bytes[2..] {
            let d = ch.wrapping_sub(b'0');
            if d > 9 {
                ok = false;
                break;
            }
            frac_int = frac_int * 10 + u32::from(d);
        }
        if ok {
            let scaled = (frac_int as f32) * INV_SCALE_255[n - 2];
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            return Some(scaled.min(255.0).round() as u8);
        }
    }

    // Pure integer alpha must be in 0..=255; out-of-range integer alphas (e.g. 256) are rejected.
    let mut int_val = 0u16;
    let mut all_digits = true;
    for &ch in a_bytes {
        let d = ch.wrapping_sub(b'0');
        if d > 9 {
            all_digits = false;
            break;
        }
        int_val = int_val.saturating_mul(10).saturating_add(u16::from(d));
    }
    if all_digits {
        if int_val > 255 {
            return None;
        }
        #[allow(clippy::cast_possible_truncation)]
        return Some(int_val as u8);
    }

    parse_alpha_fallback(a_bytes)
}

#[cold]
fn parse_alpha_fallback(a_bytes: &[u8]) -> Option<u8> {
    if a_bytes.contains(&b',') {
        return None;
    }
    let a_str = std::str::from_utf8(a_bytes).ok()?;
    let frac = a_str.parse::<f32>().ok()?;
    if !frac.is_finite() || !(0.0..=255.0).contains(&frac) {
        return None;
    }
    let byte_val = if frac <= 1.0 { frac * 255.0 } else { frac };
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    Some(byte_val.round().min(255.0) as u8)
}

// ---------------------------------------------------------------------------
// Zero-copy JSON byte scanner
// ---------------------------------------------------------------------------

struct JsonScanner<'a> {
    src: &'a str,
    b: &'a [u8],
    pos: usize,
}

impl<'a> JsonScanner<'a> {
    #[inline]
    const fn new(src: &'a str) -> Self {
        Self {
            src,
            b: src.as_bytes(),
            pos: 0,
        }
    }

    #[inline]
    fn skip_ws(&mut self) {
        let b = self.b;
        let mut p = self.pos;
        while p < b.len() && matches!(b[p], b' ' | b'\n' | b'\r' | b'\t') {
            p += 1;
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

    #[inline]
    fn at_end(&mut self) -> bool {
        self.skip_ws();
        self.pos == self.b.len()
    }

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

    fn skip_value(&mut self) -> Option<()> {
        const MAX_SKIP_DEPTH: usize = 128;
        self.skip_value_depth(MAX_SKIP_DEPTH)
    }

    fn skip_value_depth(&mut self, depth: usize) -> Option<()> {
        let ch = self.peek()?;
        match ch {
            b'"' => {
                let _ = self.str_slice()?;
                Some(())
            }
            b'{' => {
                let next_depth = depth.checked_sub(1)?;
                self.pos += 1;
                if self.eat(b'}') {
                    return Some(());
                }
                loop {
                    let _ = self.str_slice()?;
                    if !self.eat(b':') {
                        return None;
                    }
                    self.skip_value_depth(next_depth)?;
                    if self.eat(b',') {
                        continue;
                    }
                    return self.eat(b'}').then_some(());
                }
            }
            b'[' => {
                let next_depth = depth.checked_sub(1)?;
                self.pos += 1;
                if self.eat(b']') {
                    return Some(());
                }
                loop {
                    self.skip_value_depth(next_depth)?;
                    if self.eat(b',') {
                        continue;
                    }
                    return self.eat(b']').then_some(());
                }
            }
            b't' => self.eat_lit(b"true"),
            b'f' => self.eat_lit(b"false"),
            b'n' => self.eat_lit(b"null"),
            b'-' | b'0'..=b'9' => {
                let _ = self.number_slice()?;
                Some(())
            }
            _ => None,
        }
    }

    #[inline]
    fn eat_lit(&mut self, lit: &[u8]) -> Option<()> {
        let rest = self.b.get(self.pos..)?;
        if rest.len() >= lit.len() && &rest[..lit.len()] == lit {
            self.pos += lit.len();
            Some(())
        } else {
            None
        }
    }

    fn number_slice(&mut self) -> Option<&'a str> {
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
        let int_start = p;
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
        let int_digits = p - int_start;
        if p < b.len() && b[p] == b'.' {
            p += 1;
            if p >= b.len() || !b[p].is_ascii_digit() {
                return None;
            }
            while p < b.len() && b[p].is_ascii_digit() {
                p += 1;
            }
        }
        let mut has_exp = false;
        if p < b.len() && matches!(b[p], b'e' | b'E') {
            has_exp = true;
            p += 1;
            if p < b.len() && matches!(b[p], b'+' | b'-') {
                p += 1;
            }
            if p >= b.len() || !b[p].is_ascii_digit() {
                return None;
            }
            while p < b.len() && b[p].is_ascii_digit() {
                p += 1;
            }
        }
        let slice = &self.src[start..p];
        if (has_exp || int_digits > 308) && !slice.parse::<f64>().is_ok_and(f64::is_finite) {
            return None;
        }
        self.pos = p;
        Some(slice)
    }

    #[inline]
    fn tolerant_str(&mut self) -> Option<Parsed<&'a str>> {
        if self.peek()? == b'"' {
            Some(Parsed::Value(self.str_slice()?))
        } else {
            self.skip_value()?;
            Some(Parsed::Mismatch)
        }
    }

    #[inline]
    fn tolerant_bool(&mut self) -> Option<Parsed<bool>> {
        match self.peek()? {
            b't' => {
                self.eat_lit(b"true")?;
                Some(Parsed::Value(true))
            }
            b'f' => {
                self.eat_lit(b"false")?;
                Some(Parsed::Value(false))
            }
            _ => {
                self.skip_value()?;
                Some(Parsed::Mismatch)
            }
        }
    }

    #[inline]
    fn tolerant_i64(&mut self) -> Option<Parsed<i64>> {
        let first = self.peek()?;
        if !matches!(first, b'-' | b'0'..=b'9') {
            self.skip_value()?;
            return Some(Parsed::Mismatch);
        }
        let b = self.b;
        let saved = self.pos;
        let mut p = saved;
        let neg = if first == b'-' {
            p += 1;
            true
        } else {
            false
        };
        if p >= b.len() {
            return None;
        }
        let mut val: u64 = 0;
        let mut overflow = false;
        match b[p] {
            b'0' => {
                p += 1;
                if p < b.len() && b[p].is_ascii_digit() {
                    return None;
                }
            }
            b'1'..=b'9' => {
                while p < b.len() {
                    let d = b[p].wrapping_sub(b'0');
                    if d > 9 {
                        break;
                    }
                    if let Some(next) = val
                        .checked_mul(10)
                        .and_then(|v| v.checked_add(u64::from(d)))
                    {
                        val = next;
                    } else {
                        overflow = true;
                    }
                    p += 1;
                }
            }
            _ => return None,
        }
        if p < b.len() && matches!(b[p], b'.' | b'e' | b'E') {
            self.pos = saved;
            let _ = self.number_slice()?;
            return Some(Parsed::Mismatch);
        }
        self.pos = p;
        if overflow {
            if !self.src[saved..p].parse::<f64>().is_ok_and(f64::is_finite) {
                return None;
            }
            return Some(Parsed::Mismatch);
        }
        if neg {
            if val == 0 {
                return Some(Parsed::Mismatch);
            }
            if let Ok(pos_i64) = i64::try_from(val) {
                Some(Parsed::Value(-pos_i64))
            } else if val == i64::MIN.unsigned_abs() {
                Some(Parsed::Value(i64::MIN))
            } else {
                Some(Parsed::Mismatch)
            }
        } else {
            Some(i64::try_from(val).map_or(Parsed::Mismatch, Parsed::Value))
        }
    }

    #[inline]
    fn tolerant_u64(&mut self) -> Option<Parsed<u64>> {
        let first = self.peek()?;
        if !matches!(first, b'-' | b'0'..=b'9') {
            self.skip_value()?;
            return Some(Parsed::Mismatch);
        }
        if first == b'-' {
            let _ = self.number_slice()?;
            return Some(Parsed::Mismatch);
        }
        let b = self.b;
        let saved = self.pos;
        let mut p = saved;
        let mut val: u64 = 0;
        let mut overflow = false;
        match b[p] {
            b'0' => {
                p += 1;
                if p < b.len() && b[p].is_ascii_digit() {
                    return None;
                }
            }
            b'1'..=b'9' => {
                while p < b.len() {
                    let d = b[p].wrapping_sub(b'0');
                    if d > 9 {
                        break;
                    }
                    if let Some(next) = val
                        .checked_mul(10)
                        .and_then(|v| v.checked_add(u64::from(d)))
                    {
                        val = next;
                    } else {
                        overflow = true;
                    }
                    p += 1;
                }
            }
            _ => return None,
        }
        if p < b.len() && matches!(b[p], b'.' | b'e' | b'E') {
            self.pos = saved;
            let _ = self.number_slice()?;
            return Some(Parsed::Mismatch);
        }
        self.pos = p;
        if overflow {
            if !self.src[saved..p].parse::<f64>().is_ok_and(f64::is_finite) {
                return None;
            }
            return Some(Parsed::Mismatch);
        }
        Some(Parsed::Value(val))
    }

    #[inline]
    fn tolerant_f64(&mut self) -> Option<Parsed<f64>> {
        match self.peek()? {
            b'-' | b'0'..=b'9' => {
                let s = self.number_slice()?;
                let v = s.parse::<f64>().ok()?;
                if !v.is_finite() {
                    return None;
                }
                Some(Parsed::Value(v))
            }
            _ => {
                self.skip_value()?;
                Some(Parsed::Mismatch)
            }
        }
    }

    #[inline]
    fn set_str_tracked(&mut self, target: &mut String, seen: &mut u8, bit: u8) -> Option<()> {
        if let Parsed::Value(v) = self.tolerant_str()? {
            v.clone_into(target);
            *seen |= bit;
        }
        Some(())
    }

    #[inline]
    fn set_bool(&mut self, target: &mut bool) -> Option<()> {
        if let Parsed::Value(v) = self.tolerant_bool()? {
            *target = v;
        }
        Some(())
    }

    #[inline]
    fn set_i64(&mut self, target: &mut i64) -> Option<()> {
        if let Parsed::Value(v) = self.tolerant_i64()? {
            *target = v;
        }
        Some(())
    }

    #[inline]
    fn set_u64(&mut self, target: &mut u64) -> Option<()> {
        if let Parsed::Value(v) = self.tolerant_u64()? {
            *target = v;
        }
        Some(())
    }

    #[inline]
    fn set_u32(&mut self, target: &mut u32) -> Option<()> {
        if let Parsed::Value(v) = self.tolerant_u64()?
            && let Ok(v32) = u32::try_from(v)
        {
            *target = v32;
        }
        Some(())
    }

    #[inline]
    fn set_color(&mut self, target: &mut RgbaColor) -> Option<()> {
        if let Parsed::Value(v) = self.tolerant_str()?
            && let Some(c) = parse_aegisub_color(v)
        {
            *target = c;
        }
        Some(())
    }

    #[inline]
    fn visit_tolerant_object(
        &mut self,
        mut on_entry: impl FnMut(&mut Self, &'a str) -> Option<()>,
    ) -> Option<()> {
        if self.peek()? != b'{' {
            return self.skip_value();
        }
        self.pos += 1;
        if self.eat(b'}') {
            return Some(());
        }
        loop {
            let key = self.str_slice()?;
            if !self.eat(b':') {
                return None;
            }
            on_entry(self, key)?;
            if self.eat(b',') {
                continue;
            }
            return self.eat(b'}').then_some(());
        }
    }
}

fn new_empty_strings_settings() -> ImportedSettings {
    ImportedSettings {
        layout: LayoutSettings {
            language: String::new(),
            show_toolbar: true,
            show_video: true,
            show_audio: true,
            edit_box_font_face: String::new(),
            edit_box_font_size: 11,
        },
        grid: GridSettings {
            font_face: String::new(),
            font_size: 9,
            hide_overrides_mode: 1,
            columns: GridColumns::default(),
        },
        colors: GridColors::default(),
        video: VideoSettings {
            provider: String::new(),
            subtitle_provider: String::new(),
            default_zoom: 7,
            fast_jump_step: 10,
            check_script_res: 2,
        },
        audio: AudioSettings {
            provider: String::new(),
            spectrum: true,
            spectrum_quality: 1,
            spectrum_cutoff: 0,
            medusa_hotkeys: false,
            auto_focus: true,
            auto_commit: true,
            lead_in_ms: 200,
            lead_out_ms: 300,
        },
        timing: TimingSettings::default(),
        autosave: AutosaveSettings {
            enabled: true,
            interval_seconds: 60,
            on_every_change: false,
            backup_enabled: true,
            load_linked_files: 1,
            autosave_dir: String::new(),
            autobackup_dir: String::new(),
        },
        hotkeys: HotkeySettings::default(),
        unknown_top_level_keys: Vec::new(),
    }
}

#[inline]
fn populate_missing_string_defaults(out: &mut ImportedSettings, seen: u8) {
    if seen == 0xFF {
        return;
    }
    if seen & SEEN_LANGUAGE == 0 {
        "en_US".clone_into(&mut out.layout.language);
    }
    if seen & SEEN_EDIT_FONT == 0 {
        "Consolas".clone_into(&mut out.layout.edit_box_font_face);
    }
    if seen & SEEN_GRID_FONT == 0 {
        "Tahoma".clone_into(&mut out.grid.font_face);
    }
    if seen & SEEN_VIDEO_PROVIDER == 0 {
        "FFmpegSource".clone_into(&mut out.video.provider);
    }
    if seen & SEEN_SUB_PROVIDER == 0 {
        "libass".clone_into(&mut out.video.subtitle_provider);
    }
    if seen & SEEN_AUDIO_PROVIDER == 0 {
        "FFmpegSource".clone_into(&mut out.audio.provider);
    }
    if seen & SEEN_AUTOSAVE_DIR == 0 {
        "?user/autosave".clone_into(&mut out.autosave.autosave_dir);
    }
    if seen & SEEN_AUTOBACKUP_DIR == 0 {
        "?user/autoback".clone_into(&mut out.autosave.autobackup_dir);
    }
}

fn parse_app_section(
    s: &mut JsonScanner<'_>,
    out: &mut ImportedSettings,
    seen: &mut u8,
) -> Option<()> {
    s.visit_tolerant_object(|s, k| match k {
        "Language" => s.set_str_tracked(&mut out.layout.language, seen, SEEN_LANGUAGE),
        "Show Toolbar" => s.set_bool(&mut out.layout.show_toolbar),
        "Show Video" => s.set_bool(&mut out.layout.show_video),
        "Show Audio" => s.set_bool(&mut out.layout.show_audio),
        "Auto" => s.visit_tolerant_object(|s, k| match k {
            "Save" => s.set_bool(&mut out.autosave.enabled),
            "Save Every Seconds" => s.set_u64(&mut out.autosave.interval_seconds),
            "Save on Every Change" => s.set_bool(&mut out.autosave.on_every_change),
            "Backup" => s.set_bool(&mut out.autosave.backup_enabled),
            "Load Linked Files" => s.set_i64(&mut out.autosave.load_linked_files),
            _ => s.skip_value(),
        }),
        _ => s.skip_value(),
    })
}

fn parse_audio_section(
    s: &mut JsonScanner<'_>,
    out: &mut AudioSettings,
    seen: &mut u8,
) -> Option<()> {
    s.visit_tolerant_object(|s, k| match k {
        "Provider" => s.set_str_tracked(&mut out.provider, seen, SEEN_AUDIO_PROVIDER),
        "Spectrum" => s.set_bool(&mut out.spectrum),
        "Spectrum Quality" => s.set_i64(&mut out.spectrum_quality),
        "Spectrum Cutoff" => s.set_i64(&mut out.spectrum_cutoff),
        "Medusa Timing Hotkeys" => s.set_bool(&mut out.medusa_hotkeys),
        "Auto" => s.visit_tolerant_object(|s, k| match k {
            "Focus" => s.set_bool(&mut out.auto_focus),
            "Commit" => s.set_bool(&mut out.auto_commit),
            _ => s.skip_value(),
        }),
        "Lead" => s.visit_tolerant_object(|s, k| match k {
            "IN" => s.set_i64(&mut out.lead_in_ms),
            "OUT" => s.set_i64(&mut out.lead_out_ms),
            _ => s.skip_value(),
        }),
        _ => s.skip_value(),
    })
}

fn parse_colour_section(s: &mut JsonScanner<'_>, out: &mut GridColors) -> Option<()> {
    s.visit_tolerant_object(|s, k| match k {
        "Subtitle Grid" => s.visit_tolerant_object(|s, k| match k {
            "Background" => s.visit_tolerant_object(|s, k| match k {
                "Background" => s.set_color(&mut out.background),
                "Selection" => s.set_color(&mut out.selection),
                "Comment" => s.set_color(&mut out.comment),
                "Selected Comment" => s.set_color(&mut out.selected_comment),
                "Inframe" => s.set_color(&mut out.inframe),
                _ => s.skip_value(),
            }),
            "Standard" => s.set_color(&mut out.standard_text),
            "Collision" => s.set_color(&mut out.collision_text),
            "Header" => s.set_color(&mut out.header),
            "Active Border" => s.set_color(&mut out.active_border),
            _ => s.skip_value(),
        }),
        _ => s.skip_value(),
    })
}

fn parse_path_section(
    s: &mut JsonScanner<'_>,
    out: &mut AutosaveSettings,
    seen: &mut u8,
) -> Option<()> {
    s.visit_tolerant_object(|s, k| match k {
        "Auto" => s.visit_tolerant_object(|s, k| match k {
            "Save" => s.set_str_tracked(&mut out.autosave_dir, seen, SEEN_AUTOSAVE_DIR),
            "Backup" => s.set_str_tracked(&mut out.autobackup_dir, seen, SEEN_AUTOBACKUP_DIR),
            _ => s.skip_value(),
        }),
        _ => s.skip_value(),
    })
}

fn parse_subtitle_section(
    s: &mut JsonScanner<'_>,
    out: &mut ImportedSettings,
    seen: &mut u8,
) -> Option<()> {
    s.visit_tolerant_object(|s, k| match k {
        "Edit Box" => s.visit_tolerant_object(|s, k| match k {
            "Font Face" => {
                s.set_str_tracked(&mut out.layout.edit_box_font_face, seen, SEEN_EDIT_FONT)
            }
            "Font Size" => s.set_u32(&mut out.layout.edit_box_font_size),
            _ => s.skip_value(),
        }),
        "Grid" => s.visit_tolerant_object(|s, k| match k {
            "Font Face" => s.set_str_tracked(&mut out.grid.font_face, seen, SEEN_GRID_FONT),
            "Font Size" => s.set_u32(&mut out.grid.font_size),
            "Hide Overrides" => s.set_i64(&mut out.grid.hide_overrides_mode),
            "Column" => s.visit_tolerant_object(|s, k| match k {
                "Layer" => s.set_bool(&mut out.grid.columns.layer),
                "Start" => s.set_bool(&mut out.grid.columns.start),
                "End" => s.set_bool(&mut out.grid.columns.end),
                "Style" => s.set_bool(&mut out.grid.columns.style),
                "Actor" => s.set_bool(&mut out.grid.columns.actor),
                "Effect" => s.set_bool(&mut out.grid.columns.effect),
                "MarginL" => s.set_bool(&mut out.grid.columns.margin_l),
                "MarginR" => s.set_bool(&mut out.grid.columns.margin_r),
                "MarginV" => s.set_bool(&mut out.grid.columns.margin_v),
                "CPS" => s.set_bool(&mut out.grid.columns.cps),
                _ => s.skip_value(),
            }),
            _ => s.skip_value(),
        }),
        "Provider" => s.set_str_tracked(&mut out.video.subtitle_provider, seen, SEEN_SUB_PROVIDER),
        _ => s.skip_value(),
    })
}

fn parse_tool_section(s: &mut JsonScanner<'_>, out: &mut TimingSettings) -> Option<()> {
    s.visit_tolerant_object(|s, k| match k {
        "Timing Post Processor" => s.visit_tolerant_object(|s, k| match k {
            "Enable" => s.visit_tolerant_object(|s, k| match k {
                "Lead" => s.visit_tolerant_object(|s, k| match k {
                    "IN" => s.set_bool(&mut out.enable_lead_in),
                    "OUT" => s.set_bool(&mut out.enable_lead_out),
                    _ => s.skip_value(),
                }),
                "Adjacent" => s.set_bool(&mut out.enable_adjacent),
                "Keyframe" => s.set_bool(&mut out.enable_keyframe),
                _ => s.skip_value(),
            }),
            "Threshold" => s.visit_tolerant_object(|s, k| match k {
                "Adjacent" => s.set_i64(&mut out.adjacent_threshold_ms),
                "Key Start Before" => s.set_i64(&mut out.key_start_before),
                "Key Start After" => s.set_i64(&mut out.key_start_after),
                "Key End Before" => s.set_i64(&mut out.key_end_before),
                "Key End After" => s.set_i64(&mut out.key_end_after),
                _ => s.skip_value(),
            }),
            "Adjacent Bias" => {
                if let Parsed::Value(v) = s.tolerant_f64()? {
                    out.adjacent_bias = v;
                }
                Some(())
            }
            _ => s.skip_value(),
        }),
        _ => s.skip_value(),
    })
}

fn parse_video_section(
    s: &mut JsonScanner<'_>,
    out: &mut VideoSettings,
    seen: &mut u8,
) -> Option<()> {
    s.visit_tolerant_object(|s, k| match k {
        "Provider" => s.set_str_tracked(&mut out.provider, seen, SEEN_VIDEO_PROVIDER),
        "Default Zoom" => s.set_i64(&mut out.default_zoom),
        "Check Script Res" => s.set_i64(&mut out.check_script_res),
        "Slider" => s.visit_tolerant_object(|s, k| match k {
            "Fast Jump Step" => s.set_i64(&mut out.fast_jump_step),
            _ => s.skip_value(),
        }),
        _ => s.skip_value(),
    })
}

/// Fast zero-copy parser for `config.json`. Returns `None` to fall back to `serde_json`.
pub(crate) fn try_parse_config(raw: &str) -> Option<ImportedSettings> {
    let mut s = JsonScanner::new(raw);
    if !s.eat(b'{') {
        return None;
    }
    if s.eat(b'}') {
        return s.at_end().then(ImportedSettings::default);
    }
    let mut out = new_empty_strings_settings();
    let mut seen = 0u8;
    loop {
        let key = s.str_slice()?;
        if !s.eat(b':') {
            return None;
        }
        match key {
            "App" => parse_app_section(&mut s, &mut out, &mut seen)?,
            "Audio" => parse_audio_section(&mut s, &mut out.audio, &mut seen)?,
            "Colour" => parse_colour_section(&mut s, &mut out.colors)?,
            "Path" => parse_path_section(&mut s, &mut out.autosave, &mut seen)?,
            "Subtitle" => parse_subtitle_section(&mut s, &mut out, &mut seen)?,
            "Timing" => s.visit_tolerant_object(|s, k| match k {
                "Default Duration" => s.set_i64(&mut out.timing.default_duration_ms),
                _ => s.skip_value(),
            })?,
            "Tool" => parse_tool_section(&mut s, &mut out.timing)?,
            "Video" => parse_video_section(&mut s, &mut out.video, &mut seen)?,
            _ => {
                out.unknown_top_level_keys.push(key.to_owned());
                s.skip_value()?;
            }
        }
        if s.eat(b',') {
            continue;
        }
        if !s.eat(b'}') {
            return None;
        }
        if !s.at_end() {
            return None;
        }
        populate_missing_string_defaults(&mut out, seen);
        return Some(out);
    }
}

/// Fast zero-copy parser for `hotkey.json`. Returns `None` to fall back to `serde_json`.
pub(crate) fn try_parse_hotkey(raw: &str) -> Option<HotkeySettings> {
    let mut s = JsonScanner::new(raw);
    if !s.eat(b'{') {
        return None;
    }
    let mut out = HotkeySettings::default();
    if s.eat(b'}') {
        return s.at_end().then_some(out);
    }
    loop {
        let ctx_name = s.str_slice()?;
        if !s.eat(b':') {
            return None;
        }
        let mut mapped_list = Vec::new();
        s.visit_tolerant_object(|s, cmd_name| {
            let combos = parse_combos(s)?;
            if let Some(command) = map_aegisub_command(cmd_name) {
                mapped_list.push(MappedHotkey {
                    command,
                    aegisub_name: cmd_name.to_owned(),
                    combos,
                });
            } else {
                out.unmapped.push(UnmappedHotkey {
                    context: ctx_name.to_owned(),
                    aegisub_name: cmd_name.to_owned(),
                    combos,
                });
            }
            Some(())
        })?;
        if !mapped_list.is_empty() {
            out.by_context.insert(ctx_name.to_owned(), mapped_list);
        }
        if s.eat(b',') {
            continue;
        }
        if !s.eat(b'}') {
            return None;
        }
        return s.at_end().then_some(out);
    }
}

fn parse_combos(s: &mut JsonScanner<'_>) -> Option<Vec<KeyCombo>> {
    if s.peek()? != b'[' {
        s.skip_value()?;
        return Some(Vec::new());
    }
    s.pos += 1;
    if s.eat(b']') {
        return Some(Vec::new());
    }
    let mut out = Vec::with_capacity(1);
    loop {
        if let Parsed::Value(combo) = parse_single_combo(s)? {
            out.push(combo);
        }
        if s.eat(b',') {
            continue;
        }
        return s.eat(b']').then_some(out);
    }
}

fn parse_single_combo(s: &mut JsonScanner<'_>) -> Option<Parsed<KeyCombo>> {
    if s.peek()? != b'{' {
        s.skip_value()?;
        return Some(Parsed::Mismatch);
    }
    let mut key: Option<&str> = None;
    let mut modifiers: Vec<String> = Vec::new();
    s.visit_tolerant_object(|s, k| match k {
        "key" => {
            if let Parsed::Value(v) = s.tolerant_str()?
                && !v.is_empty()
                && ((v.is_ascii() && v.as_bytes()[0] > b' ') || !v.trim().is_empty())
            {
                key = Some(v);
            }
            Some(())
        }
        "modifiers" => {
            modifiers = parse_modifiers(s)?;
            Some(())
        }
        _ => s.skip_value(),
    })?;
    Some(key.map_or(Parsed::Mismatch, |k| {
        Parsed::Value(KeyCombo {
            modifiers,
            key: k.to_owned(),
        })
    }))
}

fn parse_modifiers(s: &mut JsonScanner<'_>) -> Option<Vec<String>> {
    if s.peek()? != b'[' {
        s.skip_value()?;
        return Some(Vec::new());
    }
    s.pos += 1;
    if s.eat(b']') {
        return Some(Vec::new());
    }
    let mut out = Vec::with_capacity(1);
    loop {
        if let Parsed::Value(v) = s.tolerant_str()? {
            out.push(v.to_owned());
        }
        if s.eat(b',') {
            continue;
        }
        return s.eat(b']').then_some(out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn color_parser_accepts_uppercase_rgb_and_rejects_out_of_range_integer_alpha() {
        assert_eq!(
            parse_aegisub_color("RGB(10, 20, 30)"),
            Some(RgbaColor::rgb(10, 20, 30))
        );
        assert_eq!(
            parse_aegisub_color("RGBA(10, 20, 30, 0.5)"),
            Some(RgbaColor {
                r: 10,
                g: 20,
                b: 30,
                a: 128,
            })
        );
        // Out-of-range integer alpha (> 255) must be rejected, not silently clamped to 255.
        assert_eq!(parse_aegisub_color("rgba(10, 20, 30, 256)"), None);
        assert_eq!(parse_aegisub_color("rgba(10, 20, 30, 9999)"), None);
    }

    #[test]
    fn opus_59_float_alpha_rejects_out_of_range_and_maps_1_to_255_consistently() {
        assert_eq!(
            parse_aegisub_color("rgba(10, 20, 30, 128.0)"),
            Some(RgbaColor {
                r: 10,
                g: 20,
                b: 30,
                a: 128,
            })
        );
        assert_eq!(
            parse_aegisub_color("rgba(10, 20, 30, 1.5)"),
            Some(RgbaColor {
                r: 10,
                g: 20,
                b: 30,
                a: 2,
            })
        );
        assert_eq!(parse_aegisub_color("rgba(10, 20, 30, -5)"), None);
        assert_eq!(parse_aegisub_color("rgba(10, 20, 30, 256.0)"), None);
        assert_eq!(parse_aegisub_color("rgba(10, 20, 30, NaN)"), None);
    }

    #[test]
    fn g26_hotkey_non_ascii_whitespace_matches_serde_trim() {
        let json = "{\"Default\":{\"cmd\":[{\"modifiers\":[],\"key\":\"\u{00A0}\"},{\"modifiers\":[\"Ctrl\"],\"key\":\"A\"}]}}";
        let fast = try_parse_hotkey(json).expect("fast parse");
        let via_serde = crate::import_hotkey_json_serde(json).expect("serde hotkey");
        assert_eq!(fast, via_serde);
        assert_eq!(fast.unmapped[0].combos.len(), 1);
        assert_eq!(fast.unmapped[0].combos[0].key, "A");
    }
}
