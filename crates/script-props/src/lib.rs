//! Aegisub 3.5.1 Script Properties dialog logic and resolution / YCbCr mismatch decision engine
//! (`src/dialog_properties.cpp` and `src/video_controller.cpp`).
//!
//! Reads/writes all standard `[Script Info]` properties, computes "from video" resolution updates,
//! implements Aegisub's resolution-mismatch & YCbCr-mismatch prompt rules, and produces reversible
//! [`ScriptInfoEdit`] patches against [`ass_core::ScriptFile`].

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use ass_core::{EditCommand, KeyValueEntry, KeyValueSection, ScriptFile};
use std::borrow::Cow;
use thiserror::Error;

/// Errors returned by `script-props`.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ScriptPropsError {
    /// Script has no `[Script Info]` section.
    #[error("script has no [Script Info] section")]
    MissingScriptInfo,
}

/// ASS `WrapStyle` (`0..=3`, matches libass / Aegisub `src/dialog_properties.cpp`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WrapStyle {
    /// `0`: Smart wrapping, top line wider.
    #[default]
    SmartTopWider = 0,
    /// `1`: End-of-line word wrapping (only `\N` breaks).
    EndOfLine = 1,
    /// `2`: No word wrapping (`\n` and `\N` both break).
    NoWrap = 2,
    /// `3`: Smart wrapping, bottom line wider.
    SmartBottomWider = 3,
}

impl WrapStyle {
    /// Strictly parses `"0"`..`"3"` into [`WrapStyle`], returning `None` for unrecognized values.
    #[must_use]
    pub fn try_from_str_ass(s: &str) -> Option<Self> {
        match s.trim() {
            "0" => Some(Self::SmartTopWider),
            "1" => Some(Self::EndOfLine),
            "2" => Some(Self::NoWrap),
            "3" => Some(Self::SmartBottomWider),
            _ => None,
        }
    }

    /// Parses `"0"`..`"3"` into [`WrapStyle`], falling back to [`Self::SmartTopWider`] (`0`) when
    /// unrecognized. Prefer [`Self::try_from_str_ass`] or
    /// [`ScriptProperties::from_script_with_warnings`] when invalid inputs should be reported.
    #[must_use]
    pub fn from_str_ass(s: &str) -> Self {
        Self::try_from_str_ass(s).unwrap_or_default()
    }

    /// Formats as ASS integer string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SmartTopWider => "0",
            Self::EndOfLine => "1",
            Self::NoWrap => "2",
            Self::SmartBottomWider => "3",
        }
    }
}

/// Standard ASS `YCbCr Matrix` header values (`src/dialog_properties.cpp`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum YCbCrMatrix {
    #[default]
    None,
    Tv601,
    Pc601,
    Tv709,
    Pc709,
    TvFcc,
    PcFcc,
    Tv240m,
    Pc240m,
}

impl YCbCrMatrix {
    /// Strictly parses a recognized ASS `YCbCr Matrix` value string (`None`, `TV.601`, `PC.601`,
    /// `TV.709`, `PC.709`, `TV.FCC`, `PC.FCC`, `TV.240M`, `PC.240M`), returning `None` for
    /// unrecognized values.
    #[must_use]
    pub fn try_from_ass(s: &str) -> Option<Self> {
        let t = s.trim();
        if t.eq_ignore_ascii_case("None") {
            Some(Self::None)
        } else if t.eq_ignore_ascii_case("TV.601") {
            Some(Self::Tv601)
        } else if t.eq_ignore_ascii_case("PC.601") {
            Some(Self::Pc601)
        } else if t.eq_ignore_ascii_case("TV.709") {
            Some(Self::Tv709)
        } else if t.eq_ignore_ascii_case("PC.709") {
            Some(Self::Pc709)
        } else if t.eq_ignore_ascii_case("TV.FCC") {
            Some(Self::TvFcc)
        } else if t.eq_ignore_ascii_case("PC.FCC") {
            Some(Self::PcFcc)
        } else if t.eq_ignore_ascii_case("TV.240M") {
            Some(Self::Tv240m)
        } else if t.eq_ignore_ascii_case("PC.240M") {
            Some(Self::Pc240m)
        } else {
            None
        }
    }

    /// Parses an ASS `YCbCr Matrix` value string, falling back to [`Self::None`] when
    /// unrecognized. Prefer [`Self::try_from_ass`] or
    /// [`ScriptProperties::from_script_with_warnings`] when invalid inputs should be reported.
    #[must_use]
    pub fn from_ass(s: &str) -> Self {
        Self::try_from_ass(s).unwrap_or_default()
    }

    /// Formats as canonical ASS header value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "None",
            Self::Tv601 => "TV.601",
            Self::Pc601 => "PC.601",
            Self::Tv709 => "TV.709",
            Self::Pc709 => "PC.709",
            Self::TvFcc => "TV.FCC",
            Self::PcFcc => "PC.FCC",
            Self::Tv240m => "TV.240M",
            Self::Pc240m => "PC.240M",
        }
    }
}

/// ASS `Collisions` header values (`Normal` / `Reverse`, matching `src/dialog_properties.cpp`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Collisions {
    /// `Normal`: newer subtitles appear above older colliding subtitles (ASS default).
    #[default]
    Normal,
    /// `Reverse`: newer subtitles appear below older colliding subtitles.
    Reverse,
}

impl Collisions {
    /// Strictly parses `"Normal"` or `"Reverse"` (ASCII case-insensitive), returning `None` for
    /// unrecognized values.
    #[must_use]
    pub fn try_from_ass(s: &str) -> Option<Self> {
        let t = s.trim();
        if t.eq_ignore_ascii_case("Normal") {
            Some(Self::Normal)
        } else if t.eq_ignore_ascii_case("Reverse") {
            Some(Self::Reverse)
        } else {
            None
        }
    }

    /// Parses an ASS `Collisions` value string, falling back to [`Self::Normal`] when
    /// unrecognized. Prefer [`Self::try_from_ass`] or
    /// [`ScriptProperties::from_script_with_warnings`] when invalid inputs should be reported.
    #[must_use]
    pub fn from_ass(s: &str) -> Self {
        Self::try_from_ass(s).unwrap_or_default()
    }

    /// Formats as canonical ASS header value (`"Normal"` or `"Reverse"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "Normal",
            Self::Reverse => "Reverse",
        }
    }
}

/// Parses an ASS boolean header (`"yes"` or `"1"` -> `true`, matching libass/Aegisub).
#[inline]
fn parse_ass_bool(s: &str) -> bool {
    let t = s.trim();
    t.eq_ignore_ascii_case("yes") || t == "1"
}

/// Maps a `[Script Info]` key to its slot index `0..17`, or `None` if not a tracked property.
#[inline]
fn info_key_slot(key: &str) -> Option<usize> {
    let first = key.as_bytes().first()?.to_ascii_lowercase();
    match (first, key.len()) {
        (b't', 5) if key.eq_ignore_ascii_case("Title") => Some(0),
        (b'o', 15) if key.eq_ignore_ascii_case("Original Script") => Some(1),
        (b'o', 20) if key.eq_ignore_ascii_case("Original Translation") => Some(2),
        (b'o', 16) if key.eq_ignore_ascii_case("Original Editing") => Some(3),
        (b'o', 15) if key.eq_ignore_ascii_case("Original Timing") => Some(4),
        (b's', 11) if key.eq_ignore_ascii_case("Synch Point") => Some(5),
        (b's', 17) if key.eq_ignore_ascii_case("Script Updated By") => Some(6),
        (b'u', 14) if key.eq_ignore_ascii_case("Update Details") => Some(7),
        (b'p', 8) if key.eq_ignore_ascii_case("PlayResX") => Some(8),
        (b'p', 8) if key.eq_ignore_ascii_case("PlayResY") => Some(9),
        (b'l', 10) if key.eq_ignore_ascii_case("LayoutResX") => Some(10),
        (b'l', 10) if key.eq_ignore_ascii_case("LayoutResY") => Some(11),
        (b'w', 9) if key.eq_ignore_ascii_case("WrapStyle") => Some(12),
        (b's', 21) if key.eq_ignore_ascii_case("ScaledBorderAndShadow") => Some(13),
        (b'y', 12) if key.eq_ignore_ascii_case("YCbCr Matrix") => Some(14),
        (b'k', 7) if key.eq_ignore_ascii_case("Kerning") => Some(15),
        (b'c', 10) if key.eq_ignore_ascii_case("Collisions") => Some(16),
        _ => None,
    }
}

/// Sanitizes a `[Script Info]` header value: strips NULs and collapses `\r\n`, `\r`, `\n` to a
/// single space. Zero-allocation fast path when no control characters are present.
#[inline]
fn sanitize_header_value(raw: &str) -> Cow<'_, str> {
    if !raw.bytes().any(|b| matches!(b, b'\r' | b'\n' | b'\0')) {
        return Cow::Borrowed(raw);
    }
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\0' => {}
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push(' ');
            }
            '\n' => out.push(' '),
            _ => out.push(c),
        }
    }
    Cow::Owned(out)
}

/// Formats a `u32` into a 10-byte stack buffer without heap allocation.
#[inline]
fn format_u32_stack(mut v: u32, buf: &mut [u8; 10]) -> &str {
    if v == 0 {
        buf[9] = b'0';
        return "0";
    }
    let mut pos = 10usize;
    while v > 0 {
        pos -= 1;
        buf[pos] = b'0' + (v % 10) as u8;
        v /= 10;
    }
    std::str::from_utf8(&buf[pos..]).unwrap_or("0")
}

/// Extracts the first-match value for all 17 tracked `[Script Info]` slots in a single pass.
#[inline]
fn extract_existing_slots(info: &KeyValueSection) -> [Option<&str>; 17] {
    let mut existing: [Option<&str>; 17] = [None; 17];
    let mut seen_mask = 0u32;
    for entry in &info.entries {
        if let KeyValueEntry::KeyValue { key, value, .. } = entry
            && let Some(slot) = info_key_slot(key)
        {
            let bit = 1u32 << slot;
            if (seen_mask & bit) == 0 {
                seen_mask |= bit;
                existing[slot] = Some(value.as_str());
            }
        }
    }
    existing
}

#[inline]
fn push_u32_if_changed(
    changes: &mut Vec<ScriptInfoChange>,
    old: Option<&str>,
    key: &'static str,
    val: u32,
    num_buf: &mut [u8; 10],
) {
    if old.and_then(|s| s.trim().parse::<u32>().ok()) != Some(val) {
        changes.push(ScriptInfoChange {
            key,
            before: old.map(ToOwned::to_owned),
            after: format_u32_stack(val, num_buf).to_owned(),
        });
    }
}

/// Complete Script Properties model (`src/dialog_properties.cpp`).
///
/// Optional header fields (`title`, `wrap_style`, `scaled_border_and_shadow`, `ycbcr_matrix`)
/// distinguish an **absent** header (`None`) from an explicitly set value (`Some(...)`), including
/// distinguishing an absent `YCbCr Matrix` (`None`) from an explicit `YCbCr Matrix: None`
/// (`Some(YCbCrMatrix::None)`). Untouched scripts therefore produce zero diff changes and
/// round-trip byte-identical.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ScriptProperties {
    pub title: Option<String>,
    pub original_script: String,
    pub original_translation: String,
    pub original_editing: String,
    pub original_timing: String,
    pub synch_point: String,
    pub updated_by: String,
    pub update_details: String,
    pub play_res_x: u32,
    pub play_res_y: u32,
    pub layout_res_x: Option<u32>,
    pub layout_res_y: Option<u32>,
    pub wrap_style: Option<WrapStyle>,
    pub collisions: Option<Collisions>,
    pub scaled_border_and_shadow: Option<bool>,
    pub ycbcr_matrix: Option<YCbCrMatrix>,
    pub kerning: bool,
}

impl ScriptProperties {
    /// Reads all Script Properties from a [`ScriptFile`]'s `[Script Info]` section.
    #[must_use]
    pub fn from_script(script: &ScriptFile) -> Self {
        Self::from_script_inner(script, None)
    }

    /// Like [`ScriptProperties::from_script`] but also reports every property value (`PlayResX`,
    /// `PlayResY`, `LayoutResX`, `LayoutResY`, `WrapStyle`, `YCbCr Matrix`) that was present yet
    /// unparseable (and therefore replaced by a default).
    #[must_use]
    pub fn from_script_with_warnings(script: &ScriptFile) -> (Self, Vec<String>) {
        let mut warnings = Vec::new();
        let props = Self::from_script_inner(script, Some(&mut warnings));
        (props, warnings)
    }

    #[inline]
    fn parse_res_u32(
        value: &str,
        key_name: &str,
        warnings: &mut Option<&mut Vec<String>>,
    ) -> Option<u32> {
        if let Ok(v) = value.trim().parse::<u32>() {
            Some(v)
        } else {
            if let Some(w) = warnings.as_deref_mut() {
                w.push(format!(
                    "`{key_name}: {value}` is not a valid resolution; it was ignored"
                ));
            }
            None
        }
    }

    #[inline]
    fn apply_info_slot(
        &mut self,
        slot: usize,
        value: &str,
        warnings: &mut Option<&mut Vec<String>>,
    ) {
        match slot {
            0 => self.title = Some(value.to_owned()),
            1 => value.clone_into(&mut self.original_script),
            2 => value.clone_into(&mut self.original_translation),
            3 => value.clone_into(&mut self.original_editing),
            4 => value.clone_into(&mut self.original_timing),
            5 => value.clone_into(&mut self.synch_point),
            6 => value.clone_into(&mut self.updated_by),
            7 => value.clone_into(&mut self.update_details),
            8 => {
                if let Some(v) = Self::parse_res_u32(value, "PlayResX", warnings) {
                    self.play_res_x = v;
                }
            }
            9 => {
                if let Some(v) = Self::parse_res_u32(value, "PlayResY", warnings) {
                    self.play_res_y = v;
                }
            }
            10 => {
                if let Some(v) = Self::parse_res_u32(value, "LayoutResX", warnings) {
                    self.layout_res_x = Some(v);
                }
            }
            11 => {
                if let Some(v) = Self::parse_res_u32(value, "LayoutResY", warnings) {
                    self.layout_res_y = Some(v);
                }
            }
            12 => {
                if let Some(ws) = WrapStyle::try_from_str_ass(value) {
                    self.wrap_style = Some(ws);
                } else {
                    self.wrap_style = Some(WrapStyle::default());
                    if let Some(w) = warnings.as_deref_mut() {
                        w.push(format!(
                            "`WrapStyle: {value}` is not a valid wrap style (expected 0..=3); defaulted to 0"
                        ));
                    }
                }
            }
            13 => self.scaled_border_and_shadow = Some(parse_ass_bool(value)),
            14 => {
                if let Some(matrix) = YCbCrMatrix::try_from_ass(value) {
                    self.ycbcr_matrix = Some(matrix);
                } else {
                    self.ycbcr_matrix = Some(YCbCrMatrix::None);
                    if let Some(w) = warnings.as_deref_mut() {
                        w.push(format!(
                            "`YCbCr Matrix: {value}` is not a recognized matrix; defaulted to None"
                        ));
                    }
                }
            }
            15 => self.kerning = parse_ass_bool(value),
            16 => {
                if let Some(col) = Collisions::try_from_ass(value) {
                    self.collisions = Some(col);
                } else {
                    self.collisions = Some(Collisions::Normal);
                    if let Some(w) = warnings.as_deref_mut() {
                        w.push(format!(
                            "`Collisions: {value}` is not a recognized collision mode (expected Normal or Reverse); defaulted to Normal"
                        ));
                    }
                }
            }
            _ => {}
        }
    }

    fn from_script_inner(script: &ScriptFile, mut warnings: Option<&mut Vec<String>>) -> Self {
        let mut props = Self::default();
        let Some(info) = script.script_info() else {
            if let Some(w) = warnings {
                w.push("the script has no [Script Info] section; defaults were used".to_owned());
            }
            return props;
        };

        // Single-pass scan over `[Script Info]` entries; `seen_mask` preserves first-match-wins
        // semantics matching `KeyValueSection::get`.
        let mut seen_mask = 0u32;
        for entry in &info.entries {
            let KeyValueEntry::KeyValue { key, value, .. } = entry else {
                continue;
            };
            let Some(slot) = info_key_slot(key) else {
                continue;
            };
            let bit = 1u32 << slot;
            if (seen_mask & bit) != 0 {
                continue;
            }
            seen_mask |= bit;
            props.apply_info_slot(slot, value, &mut warnings);
        }
        props
    }

    /// Sets `PlayResX`/`PlayResY` from the loaded video's dimensions ("From video" button).
    pub fn set_from_video(&mut self, video_w: u32, video_h: u32) {
        self.play_res_x = video_w;
        self.play_res_y = video_h;
    }

    /// Computes a minimal reversible [`ScriptInfoEdit`] diffing `self` against `script`.
    ///
    /// Optional header fields left as `None` are never synthesized into a script that never had
    /// them.
    ///
    /// # Errors
    /// Returns [`ScriptPropsError::MissingScriptInfo`] if `[Script Info]` is absent.
    pub fn build_edit(&self, script: &ScriptFile) -> Result<ScriptInfoEdit, ScriptPropsError> {
        let info = script
            .script_info()
            .ok_or(ScriptPropsError::MissingScriptInfo)?;
        let existing = extract_existing_slots(info);
        let mut changes = Vec::new();

        let mut push_str_if_changed = |slot: usize, key: &'static str, new_raw: &str| {
            let sanitized = sanitize_header_value(new_raw);
            let old = existing[slot];
            if old != Some(sanitized.as_ref()) {
                changes.push(ScriptInfoChange {
                    key,
                    before: old.map(ToOwned::to_owned),
                    after: sanitized.into_owned(),
                });
            }
        };

        let mut removals: Vec<(&'static str, String)> = Vec::new();
        if let Some(ref title) = self.title {
            push_str_if_changed(0, "Title", title);
        } else if let Some(old_title) = existing[0] {
            removals.push(("Title", old_title.to_owned()));
        }
        for (slot, key, val) in [
            (1, "Original Script", self.original_script.as_str()),
            (
                2,
                "Original Translation",
                self.original_translation.as_str(),
            ),
            (3, "Original Editing", self.original_editing.as_str()),
            (4, "Original Timing", self.original_timing.as_str()),
            (5, "Synch Point", self.synch_point.as_str()),
            (6, "Script Updated By", self.updated_by.as_str()),
            (7, "Update Details", self.update_details.as_str()),
        ] {
            if !val.is_empty() || existing[slot].is_some() {
                push_str_if_changed(slot, key, val);
            }
        }

        let mut num_buf = [0u8; 10];
        if self.play_res_x > 0 || existing[8].is_some() {
            push_u32_if_changed(
                &mut changes,
                existing[8],
                "PlayResX",
                self.play_res_x,
                &mut num_buf,
            );
        }
        if self.play_res_y > 0 || existing[9].is_some() {
            push_u32_if_changed(
                &mut changes,
                existing[9],
                "PlayResY",
                self.play_res_y,
                &mut num_buf,
            );
        }
        self.push_optional_layout_and_render_changes(
            &existing,
            &mut changes,
            &mut removals,
            &mut num_buf,
        );

        Ok(ScriptInfoEdit { changes, removals })
    }

    fn push_optional_layout_and_render_changes(
        &self,
        existing: &[Option<&str>; 17],
        changes: &mut Vec<ScriptInfoChange>,
        removals: &mut Vec<(&'static str, String)>,
        num_buf: &mut [u8; 10],
    ) {
        for (key, value, prev) in [
            ("LayoutResX", self.layout_res_x, existing[10]),
            ("LayoutResY", self.layout_res_y, existing[11]),
        ] {
            match value {
                Some(0) => {
                    if let Some(old) = prev {
                        removals.push((key, old.to_owned()));
                    }
                }
                Some(dim) => push_u32_if_changed(changes, prev, key, dim, num_buf),
                None => {}
            }
        }
        if let Some(ws) = self.wrap_style
            && existing[12].and_then(WrapStyle::try_from_str_ass) != Some(ws)
        {
            changes.push(ScriptInfoChange {
                key: "WrapStyle",
                before: existing[12].map(ToOwned::to_owned),
                after: ws.as_str().to_owned(),
            });
        }
        if let Some(scaled) = self.scaled_border_and_shadow
            && existing[13].map(parse_ass_bool) != Some(scaled)
        {
            changes.push(ScriptInfoChange {
                key: "ScaledBorderAndShadow",
                before: existing[13].map(ToOwned::to_owned),
                after: if scaled { "yes" } else { "no" }.to_owned(),
            });
        }
        if let Some(matrix) = self.ycbcr_matrix
            && existing[14].and_then(YCbCrMatrix::try_from_ass) != Some(matrix)
        {
            changes.push(ScriptInfoChange {
                key: "YCbCr Matrix",
                before: existing[14].map(ToOwned::to_owned),
                after: matrix.as_str().to_owned(),
            });
        }
        if (self.kerning || existing[15].is_some())
            && existing[15].map(parse_ass_bool) != Some(self.kerning)
        {
            changes.push(ScriptInfoChange {
                key: "Kerning",
                before: existing[15].map(ToOwned::to_owned),
                after: if self.kerning { "yes" } else { "no" }.to_owned(),
            });
        }
        if let Some(collisions) = self.collisions
            && existing[16].and_then(Collisions::try_from_ass) != Some(collisions)
        {
            changes.push(ScriptInfoChange {
                key: "Collisions",
                before: existing[16].map(ToOwned::to_owned),
                after: collisions.as_str().to_owned(),
            });
        }
    }
}

/// Single key/value mutation in `[Script Info]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptInfoChange {
    pub key: &'static str,
    pub before: Option<String>,
    pub after: String,
}

/// Reversible atomic edit for `[Script Info]` properties.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScriptInfoEdit {
    pub changes: Vec<ScriptInfoChange>,
    removals: Vec<(&'static str, String)>,
}

impl ScriptInfoEdit {
    /// Returns `true` when there are neither value changes nor key removals.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.changes.is_empty() && self.removals.is_empty()
    }

    /// Converts this edit into an undoable [`ass_core::EditCommand`] (a `Batch` of
    /// `SetScriptInfo`), so header edits go through the normal undo/redo history.
    ///
    /// Returns `None` when there is nothing to change.
    #[must_use]
    pub fn to_command(&self) -> Option<EditCommand> {
        if self.is_empty() {
            return None;
        }
        let mut cmds: Vec<EditCommand> = self
            .changes
            .iter()
            .map(|ch| EditCommand::SetScriptInfo {
                key: ch.key.to_owned(),
                before: ch.before.clone(),
                after: Some(ch.after.clone()),
            })
            .collect();
        for (key, prev) in &self.removals {
            cmds.push(EditCommand::SetScriptInfo {
                key: (*key).to_owned(),
                before: Some(prev.clone()),
                after: None,
            });
        }
        Some(EditCommand::Batch(cmds))
    }

    /// Applies all changes forward directly to `script`'s `[Script Info]` section.
    ///
    /// Invalidates cached mixed per-line endings (`script.line_endings`) whenever entries are
    /// inserted so serialization stays aligned with the script's line count.
    ///
    /// # Errors
    /// Returns [`ScriptPropsError::MissingScriptInfo`] if `[Script Info]` is absent.
    pub fn apply(&self, script: &mut ScriptFile) -> Result<(), ScriptPropsError> {
        let info = script
            .script_info_mut()
            .ok_or(ScriptPropsError::MissingScriptInfo)?;
        let mut count_changed = false;
        for ch in &self.changes {
            let before_len = info.entries.len();
            info.set(ch.key, ch.after.as_str());
            if info.entries.len() != before_len {
                count_changed = true;
            }
        }
        for (key, _) in &self.removals {
            if info.remove(key).is_some() {
                count_changed = true;
            }
        }
        if count_changed {
            script.line_endings = None;
        }
        Ok(())
    }

    /// Reverts all changes back to their prior values (keys that did not exist are removed).
    ///
    /// Invalidates cached mixed per-line endings (`script.line_endings`) whenever entries are
    /// inserted or removed so serialization stays aligned with the script's line count.
    ///
    /// # Errors
    /// Returns [`ScriptPropsError::MissingScriptInfo`] if `[Script Info]` is absent.
    pub fn revert(&self, script: &mut ScriptFile) -> Result<(), ScriptPropsError> {
        let info = script
            .script_info_mut()
            .ok_or(ScriptPropsError::MissingScriptInfo)?;
        let mut count_changed = false;
        for (key, prev) in self.removals.iter().rev() {
            let before_len = info.entries.len();
            info.set(*key, prev.as_str());
            if info.entries.len() != before_len {
                count_changed = true;
            }
        }
        for ch in self.changes.iter().rev() {
            let before_len = info.entries.len();
            match &ch.before {
                Some(prev) => info.set(ch.key, prev.as_str()),
                None => {
                    info.remove(ch.key);
                }
            }
            if info.entries.len() != before_len {
                count_changed = true;
            }
        }
        if count_changed {
            script.line_endings = None;
        }
        Ok(())
    }
}

/// Configured policy for `Video/Check Script Res` (`src/video_controller.cpp`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResCheckPolicy {
    /// `0`: Never prompt or modify.
    Never,
    /// `1`: Ask user what to do.
    Ask,
    /// `2`: Automatically set `PlayRes` to video resolution ONLY when the script is blank
    /// (0 events or single blank default untitled event), and prompt the user otherwise.
    AutoBlankAskOtherwise,
    /// Explicitly auto-set `PlayRes` to video resolution without prompting.
    SetToVideo,
    /// `3`: Automatically resample script to video resolution.
    ResampleToVideo,
}

impl ResCheckPolicy {
    /// Maps persisted `VideoPrefs::check_script_res` (`0..=3`) to [`ResCheckPolicy`].
    #[must_use]
    pub const fn from_pref_value(value: u8) -> Self {
        match value {
            0 => Self::Never,
            1 => Self::Ask,
            3 => Self::ResampleToVideo,
            _ => Self::AutoBlankAskOtherwise,
        }
    }
}

/// Returns `true` when `script` counts as blank for [`ResCheckPolicy::AutoBlankAskOtherwise`]:
/// no non-`Default` custom styles, zero events or at most one empty-text default untitled event.
#[must_use]
pub fn is_script_blank_for_res_check(script: &ScriptFile) -> bool {
    if script
        .styles()
        .any(|s| !s.name().eq_ignore_ascii_case("Default"))
    {
        return false;
    }
    let mut count = 0usize;
    for ev in script.events() {
        count += 1;
        if count > 1 || !ev.text().is_empty() {
            return false;
        }
    }
    true
}

/// Decision emitted when video resolution differs from `PlayResX`/`PlayResY`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResMismatchDecision {
    NoAction,
    PromptUser {
        script_w: u32,
        script_h: u32,
        video_w: u32,
        video_h: u32,
    },
    SetToVideo {
        video_w: u32,
        video_h: u32,
    },
    ResampleToVideo {
        video_w: u32,
        video_h: u32,
    },
}

/// Evaluates Aegisub's resolution-mismatch rule on video open (`src/video_controller.cpp`).
#[must_use]
pub fn check_resolution_mismatch(
    props: &ScriptProperties,
    video_w: u32,
    video_h: u32,
    script_has_events: bool,
    policy: ResCheckPolicy,
) -> ResMismatchDecision {
    if video_w == 0 || video_h == 0 || policy == ResCheckPolicy::Never {
        return ResMismatchDecision::NoAction;
    }
    if props.play_res_x == video_w && props.play_res_y == video_h {
        return ResMismatchDecision::NoAction;
    }
    // Unset PlayRes (0x0): silently adopt video resolution as Aegisub does.
    if props.play_res_x == 0 && props.play_res_y == 0 {
        return ResMismatchDecision::SetToVideo { video_w, video_h };
    }
    match policy {
        ResCheckPolicy::Never => unreachable!("handled by early return above"),
        ResCheckPolicy::Ask => ResMismatchDecision::PromptUser {
            script_w: props.play_res_x,
            script_h: props.play_res_y,
            video_w,
            video_h,
        },
        ResCheckPolicy::AutoBlankAskOtherwise => {
            if script_has_events {
                ResMismatchDecision::PromptUser {
                    script_w: props.play_res_x,
                    script_h: props.play_res_y,
                    video_w,
                    video_h,
                }
            } else {
                ResMismatchDecision::SetToVideo { video_w, video_h }
            }
        }
        ResCheckPolicy::SetToVideo => ResMismatchDecision::SetToVideo { video_w, video_h },
        ResCheckPolicy::ResampleToVideo => {
            ResMismatchDecision::ResampleToVideo { video_w, video_h }
        }
    }
}

/// Convenience wrapper over [`check_resolution_mismatch`] that evaluates
/// [`is_script_blank_for_res_check`] on `script` so single-blank-line untitled documents count as
/// blank while any script with positioned/non-empty lines or multiple lines triggers
/// `PromptUser` under [`ResCheckPolicy::AutoBlankAskOtherwise`].
#[must_use]
pub fn check_script_resolution_mismatch(
    script: &ScriptFile,
    props: &ScriptProperties,
    video_w: u32,
    video_h: u32,
    policy: ResCheckPolicy,
) -> ResMismatchDecision {
    let has_non_blank_events = !is_script_blank_for_res_check(script);
    check_resolution_mismatch(props, video_w, video_h, has_non_blank_events, policy)
}

/// Decision emitted when video color matrix differs from `YCbCr Matrix` header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum YCbCrMismatchDecision {
    NoAction,
    SetHeader(YCbCrMatrix),
    PromptUser {
        script_matrix: YCbCrMatrix,
        video_matrix: YCbCrMatrix,
    },
}

/// Evaluates Aegisub's YCbCr matrix mismatch rule (`src/video_controller.cpp`).
///
/// Distinguishes an absent `YCbCr Matrix` header (`None` -> `SetHeader(video_matrix)`) from an
/// explicit `YCbCr Matrix: None` header (`Some(YCbCrMatrix::None)` -> `NoAction`, respecting the
/// author's explicit opt-out).
#[must_use]
pub fn check_ycbcr_mismatch(
    props: &ScriptProperties,
    video_matrix: YCbCrMatrix,
) -> YCbCrMismatchDecision {
    if video_matrix == YCbCrMatrix::None {
        return YCbCrMismatchDecision::NoAction;
    }
    match props.ycbcr_matrix {
        None => YCbCrMismatchDecision::SetHeader(video_matrix),
        Some(YCbCrMatrix::None) => YCbCrMismatchDecision::NoAction,
        Some(script_matrix) if script_matrix == video_matrix => YCbCrMismatchDecision::NoAction,
        Some(script_matrix) => YCbCrMismatchDecision::PromptUser {
            script_matrix,
            video_matrix,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn properties_roundtrip_revert_and_mismatch_decisions() {
        let mut script = ass_core::parse_ass(
            "[Script Info]\nTitle: Old\nPlayResX: 1280\nPlayResY: 720\nWrapStyle: 0\nScaledBorderAndShadow: yes\nYCbCr Matrix: TV.601\n",
        )
        .value;

        let mut props = ScriptProperties::from_script(&script);
        assert_eq!(props.play_res_x, 1280);
        assert_eq!(props.ycbcr_matrix, Some(YCbCrMatrix::Tv601));

        assert_eq!(
            check_resolution_mismatch(&props, 1920, 1080, true, ResCheckPolicy::Ask),
            ResMismatchDecision::PromptUser {
                script_w: 1280,
                script_h: 720,
                video_w: 1920,
                video_h: 1080
            }
        );
        assert_eq!(
            check_ycbcr_mismatch(&props, YCbCrMatrix::Tv709),
            YCbCrMismatchDecision::PromptUser {
                script_matrix: YCbCrMatrix::Tv601,
                video_matrix: YCbCrMatrix::Tv709
            }
        );

        props.set_from_video(1920, 1080);
        props.ycbcr_matrix = Some(YCbCrMatrix::Tv709);
        props.kerning = true;
        let edit = props.build_edit(&script).expect("edit");
        edit.apply(&mut script).expect("apply");
        assert_eq!(ScriptProperties::from_script(&script).play_res_x, 1920);
        assert!(ScriptProperties::from_script(&script).kerning);

        edit.revert(&mut script).expect("revert");
        assert_eq!(ScriptProperties::from_script(&script).play_res_x, 1280);
    }

    #[test]
    fn untouched_minimal_script_roundtrips_byte_identical_and_distinguishes_absent_ycbcr() {
        let raw_absent = "[Script Info]\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\n";
        let mut script_absent = ass_core::parse_ass(raw_absent).value;
        let props_absent = ScriptProperties::from_script(&script_absent);
        assert_eq!(props_absent.title, None);
        assert_eq!(props_absent.wrap_style, None);
        assert_eq!(props_absent.scaled_border_and_shadow, None);
        assert_eq!(props_absent.ycbcr_matrix, None);
        assert_eq!(
            check_ycbcr_mismatch(&props_absent, YCbCrMatrix::Tv709),
            YCbCrMismatchDecision::SetHeader(YCbCrMatrix::Tv709)
        );
        let edit_absent = props_absent.build_edit(&script_absent).expect("edit");
        assert!(
            edit_absent.changes.is_empty(),
            "untouched script must not synthesize absent headers: {:?}",
            edit_absent.changes
        );
        edit_absent.apply(&mut script_absent).expect("apply");
        assert_eq!(ass_core::serialize_ass(&script_absent), raw_absent);

        let raw_explicit_none = "[Script Info]\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\nYCbCr Matrix: None\n";
        let mut script_explicit = ass_core::parse_ass(raw_explicit_none).value;
        let props_explicit = ScriptProperties::from_script(&script_explicit);
        assert_eq!(props_explicit.ycbcr_matrix, Some(YCbCrMatrix::None));
        assert_eq!(
            check_ycbcr_mismatch(&props_explicit, YCbCrMatrix::Tv709),
            YCbCrMismatchDecision::NoAction
        );
        let edit_explicit = props_explicit.build_edit(&script_explicit).expect("edit");
        assert_eq!(edit_explicit.changes, [] as [ScriptInfoChange; 0]);
        edit_explicit.apply(&mut script_explicit).expect("apply");
        assert_eq!(ass_core::serialize_ass(&script_explicit), raw_explicit_none);
    }

    #[test]
    fn edit_goes_through_undo_history() {
        let mut script =
            ass_core::parse_ass("[Script Info]\nTitle: Old\nPlayResX: 1280\nPlayResY: 720\n").value;
        let mut props = ScriptProperties::from_script(&script);
        props.set_from_video(1920, 1080);
        props.kerning = true;
        let edit = props.build_edit(&script).expect("edit");
        let cmd = edit.to_command().expect("changes");
        let mut history = ass_core::UndoHistory::default();
        history.execute(&mut script, cmd).expect("execute");
        assert_eq!(ScriptProperties::from_script(&script).play_res_x, 1920);
        assert!(history.undo(&mut script).expect("undo"));
        let after_undo = ScriptProperties::from_script(&script);
        assert_eq!(after_undo.play_res_x, 1280);
        assert!(!after_undo.kerning);
        assert!(
            script
                .script_info()
                .is_some_and(|i| i.get("Kerning").is_none())
        );
        assert!(history.redo(&mut script).expect("redo"));
        assert_eq!(ScriptProperties::from_script(&script).play_res_x, 1920);
    }

    #[test]
    fn invalid_resolution_wrap_style_and_ycbcr_are_reported() {
        let script = ass_core::parse_ass(
            "[Script Info]\nPlayResX: wide\nPlayResY: 480\nWrapStyle: 9\nYCbCr Matrix: BT.2020\n",
        )
        .value;
        let (props, warnings) = ScriptProperties::from_script_with_warnings(&script);
        assert_eq!(props.play_res_y, 480);
        assert_eq!(props.wrap_style, Some(WrapStyle::SmartTopWider));
        assert_eq!(props.ycbcr_matrix, Some(YCbCrMatrix::None));
        assert_eq!(warnings.len(), 3, "{warnings:?}");
        assert!(warnings[0].contains("PlayResX"));
        assert!(warnings[1].contains("WrapStyle"));
        assert!(warnings[2].contains("YCbCr Matrix"));

        // Valid values (including explicit `0` and `None`) must produce zero warnings.
        let valid = ass_core::parse_ass(
            "[Script Info]\nPlayResX: 1920\nPlayResY: 1080\nWrapStyle: 0\nYCbCr Matrix: None\n",
        )
        .value;
        let (valid_props, valid_warnings) = ScriptProperties::from_script_with_warnings(&valid);
        assert_eq!(valid_props.wrap_style, Some(WrapStyle::SmartTopWider));
        assert_eq!(valid_props.ycbcr_matrix, Some(YCbCrMatrix::None));
        assert!(valid_warnings.is_empty(), "{valid_warnings:?}");
    }

    #[test]
    fn apply_and_revert_invalidate_mixed_line_endings_when_entry_count_changes() {
        let raw = "[Script Info]\r\nTitle: Old\nPlayResX: 1280\r\nPlayResY: 720\n";
        let mut script = ass_core::parse_ass(raw).value;
        assert!(script.line_endings.is_some());

        // In-place modification preserves mixed line endings.
        let mut props_inplace = ScriptProperties::from_script(&script);
        props_inplace.play_res_x = 1920;
        let edit_inplace = props_inplace.build_edit(&script).expect("inplace edit");
        edit_inplace.apply(&mut script).expect("apply inplace");
        assert!(
            script.line_endings.is_some(),
            "in-place value edit should preserve mixed line_endings"
        );
        edit_inplace.revert(&mut script).expect("revert inplace");
        assert!(script.line_endings.is_some());

        // Adding a new key changes entry count -> must invalidate `line_endings`.
        let mut props_add = ScriptProperties::from_script(&script);
        props_add.kerning = true;
        let edit_add = props_add.build_edit(&script).expect("add edit");
        edit_add.apply(&mut script).expect("apply add");
        assert!(
            script.line_endings.is_none(),
            "inserting a new [Script Info] key must clear stale line_endings"
        );

        // Removing a key in revert also changes entry count -> must invalidate `line_endings`.
        let raw_with_kerning =
            "[Script Info]\r\nTitle: Old\nPlayResX: 1280\r\nPlayResY: 720\nKerning: yes\r\n";
        let mut script2 = ass_core::parse_ass(raw_with_kerning).value;
        assert!(script2.line_endings.is_some());
        edit_add.revert(&mut script2).expect("revert remove");
        assert!(
            script2.line_endings.is_none(),
            "removing a [Script Info] key on revert must clear stale line_endings"
        );
    }

    #[test]
    fn non_canonical_casing_and_numeric_bool_produce_no_spurious_diff() {
        let raw = "[Script Info]\nScaledBorderAndShadow: 1\nYCbCr Matrix: tv.709\nWrapStyle: 0\nPlayResX: 1920\nPlayResY: 1080\n";
        let script = ass_core::parse_ass(raw).value;
        let props = ScriptProperties::from_script(&script);
        assert_eq!(props.scaled_border_and_shadow, Some(true));
        assert_eq!(props.ycbcr_matrix, Some(YCbCrMatrix::Tv709));
        let edit = props.build_edit(&script).expect("edit");
        assert!(
            edit.changes.is_empty(),
            "unexpected diff: {:?}",
            edit.changes
        );
    }

    #[test]
    fn crlf_and_nul_sanitized_cleanly_and_single_zero_res_prompts() {
        let script =
            ass_core::parse_ass("[Script Info]\nTitle: A\nPlayResX: 1280\nPlayResY: 0\n").value;
        let mut props = ScriptProperties::from_script(&script);
        assert_eq!(
            check_resolution_mismatch(&props, 1920, 1080, true, ResCheckPolicy::Ask),
            ResMismatchDecision::PromptUser {
                script_w: 1280,
                script_h: 0,
                video_w: 1920,
                video_h: 1080,
            }
        );
        props.title = Some("Line1\r\nLine2\0!".to_owned());
        let edit = props.build_edit(&script).expect("edit");
        assert_eq!(edit.changes.len(), 1);
        assert_eq!(edit.changes[0].after, "Line1 Line2!");
    }

    #[test]
    fn g27_build_edit_resets_play_res_zero_and_clears_title() {
        let raw = "[Script Info]\nTitle: Old\nPlayResX: 1280\nPlayResY: 720\n";
        let mut script = ass_core::parse_ass(raw).value;
        let mut props = ScriptProperties::from_script(&script);
        props.title = None;
        props.play_res_x = 0;
        props.play_res_y = 0;

        let edit = props.build_edit(&script).expect("build edit");
        edit.apply(&mut script).expect("apply");
        let after = ScriptProperties::from_script(&script);
        assert_eq!(after.title, None);
        assert_eq!(after.play_res_x, 0);
        assert_eq!(after.play_res_y, 0);
        assert!(
            script
                .script_info()
                .is_some_and(|i| i.get("Title").is_none())
        );

        edit.revert(&mut script).expect("revert");
        let reverted = ScriptProperties::from_script(&script);
        assert_eq!(reverted.title.as_deref(), Some("Old"));
        assert_eq!(reverted.play_res_x, 1280);
        assert_eq!(reverted.play_res_y, 720);
    }

    #[test]
    fn clear_layout_res_zero_removes_entries_with_full_undo() {
        let raw =
            "[Script Info]\nPlayResX: 1920\nPlayResY: 1080\nLayoutResX: 1920\nLayoutResY: 1080\n";
        let mut script = ass_core::parse_ass(raw).value;
        let mut props = ScriptProperties::from_script(&script);
        props.layout_res_x = Some(0);
        props.layout_res_y = Some(0);

        let edit = props.build_edit(&script).expect("build edit");
        assert_eq!(edit.changes, [] as [ScriptInfoChange; 0]);
        assert!(edit.to_command().is_some());
        edit.apply(&mut script).expect("apply");

        let info = script.script_info().expect("script info");
        assert_eq!(info.get("LayoutResX"), None);
        assert_eq!(info.get("LayoutResY"), None);

        let after = ScriptProperties::from_script(&script);
        assert_eq!(after.layout_res_x, None);
        assert_eq!(after.layout_res_y, None);

        // When absent, Some(0) or None produces no spurious entry.
        let mut noop_props = after;
        noop_props.layout_res_x = Some(0);
        noop_props.layout_res_y = Some(0);
        assert!(
            noop_props
                .build_edit(&script)
                .expect("noop edit")
                .is_empty()
        );

        edit.revert(&mut script).expect("revert");
        let reverted = ScriptProperties::from_script(&script);
        assert_eq!(reverted.layout_res_x, Some(1920));
        assert_eq!(reverted.layout_res_y, Some(1080));
    }

    #[test]
    fn opus_05_auto_blank_ask_otherwise_prompts_when_script_has_dialogue_and_auto_sets_when_blank()
    {
        // Default policy index 2 maps to AutoBlankAskOtherwise.
        let policy = ResCheckPolicy::from_pref_value(2);
        assert_eq!(policy, ResCheckPolicy::AutoBlankAskOtherwise);

        // Script with 1280x720 + positioned line -> attaching 1920x1080 MUST prompt user, NOT overwrite PlayRes!
        let positioned_ass = "[Script Info]\nPlayResX: 1280\nPlayResY: 720\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:02.00,Default,,0,0,0,,{\\pos(100,200)}Title\n";
        let positioned_script = ass_core::parse_ass(positioned_ass).value;
        let positioned_props = ScriptProperties::from_script(&positioned_script);
        assert!(!is_script_blank_for_res_check(&positioned_script));
        assert_eq!(
            check_script_resolution_mismatch(
                &positioned_script,
                &positioned_props,
                1920,
                1080,
                policy
            ),
            ResMismatchDecision::PromptUser {
                script_w: 1280,
                script_h: 720,
                video_w: 1920,
                video_h: 1080,
            }
        );

        // Script with 1 blank default untitled event (0..1 empty text) -> counts as blank & auto-sets to video.
        let blank_single_ass = "[Script Info]\nPlayResX: 1280\nPlayResY: 720\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:05.00,Default,,0,0,0,,\n";
        let blank_single_script = ass_core::parse_ass(blank_single_ass).value;
        let blank_single_props = ScriptProperties::from_script(&blank_single_script);
        assert!(is_script_blank_for_res_check(&blank_single_script));
        assert_eq!(
            check_script_resolution_mismatch(
                &blank_single_script,
                &blank_single_props,
                1920,
                1080,
                policy
            ),
            ResMismatchDecision::SetToVideo {
                video_w: 1920,
                video_h: 1080,
            }
        );

        // Two events (even empty text) count as non-blank and prompt!
        let two_empty_ass = "[Script Info]\nPlayResX: 1280\nPlayResY: 720\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:05.00,Default,,0,0,0,,\nDialogue: 0,0:00:05.00,0:00:10.00,Default,,0,0,0,,\n";
        let two_empty_script = ass_core::parse_ass(two_empty_ass).value;
        assert!(!is_script_blank_for_res_check(&two_empty_script));
        assert!(matches!(
            check_script_resolution_mismatch(
                &two_empty_script,
                &ScriptProperties::from_script(&two_empty_script),
                1920,
                1080,
                policy
            ),
            ResMismatchDecision::PromptUser { .. }
        ));

        // Opus #10: PlayRes != 0 with 0 events still honors Ask and ResampleToVideo policies,
        // and scripts with custom non-Default styles are not blank for AutoBlankAskOtherwise.
        let template_ass = "[Script Info]\nPlayResX: 1280\nPlayResY: 720\n\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Title720p,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:05.00,Default,,0,0,0,,\n";
        let template_script = ass_core::parse_ass(template_ass).value;
        let template_props = ScriptProperties::from_script(&template_script);
        assert!(!is_script_blank_for_res_check(&template_script));
        assert_eq!(
            check_resolution_mismatch(&template_props, 1920, 1080, false, ResCheckPolicy::Ask),
            ResMismatchDecision::PromptUser {
                script_w: 1280,
                script_h: 720,
                video_w: 1920,
                video_h: 1080,
            }
        );
        assert_eq!(
            check_resolution_mismatch(
                &template_props,
                1920,
                1080,
                false,
                ResCheckPolicy::ResampleToVideo
            ),
            ResMismatchDecision::ResampleToVideo {
                video_w: 1920,
                video_h: 1080,
            }
        );
        assert!(matches!(
            check_script_resolution_mismatch(
                &template_script,
                &template_props,
                1920,
                1080,
                ResCheckPolicy::AutoBlankAskOtherwise
            ),
            ResMismatchDecision::PromptUser { .. }
        ));
    }

    #[test]
    fn w24_n6_collisions_normal_reverse_roundtrip_case_warning_and_undo() {
        // 1. Absent Collisions stays None and does not synthesize a header.
        let raw_absent = "[Script Info]\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\n";
        let script_absent = ass_core::parse_ass(raw_absent).value;
        let props_absent = ScriptProperties::from_script(&script_absent);
        assert_eq!(props_absent.collisions, None);
        assert!(
            props_absent
                .build_edit(&script_absent)
                .expect("edit")
                .is_empty()
        );

        // 2. Case-insensitive existing Collisions round-trips with zero spurious diff.
        let mut script = ass_core::parse_ass(
            "[Script Info]\nScriptType: v4.00+\nCollisions: reverse\nPlayResX: 1920\nPlayResY: 1080\n",
        )
        .value;
        let mut props = ScriptProperties::from_script(&script);
        assert_eq!(props.collisions, Some(Collisions::Reverse));
        assert!(props.build_edit(&script).expect("noop edit").is_empty());

        // 3. Updating Collisions goes cleanly through UndoHistory and reverts to original string.
        props.collisions = Some(Collisions::Normal);
        let cmd = props
            .build_edit(&script)
            .expect("edit")
            .to_command()
            .expect("change");
        let mut history = ass_core::UndoHistory::default();
        history.execute(&mut script, cmd).expect("execute");
        assert_eq!(
            ScriptProperties::from_script(&script).collisions,
            Some(Collisions::Normal)
        );
        assert_eq!(
            script.script_info().and_then(|i| i.get("Collisions")),
            Some("Normal")
        );
        assert!(history.undo(&mut script).expect("undo"));
        assert_eq!(
            ScriptProperties::from_script(&script).collisions,
            Some(Collisions::Reverse)
        );
        assert_eq!(
            script.script_info().and_then(|i| i.get("Collisions")),
            Some("reverse")
        );

        // 4. Invalid Collisions surfaces a warning in from_script_with_warnings.
        let bad_script = ass_core::parse_ass("[Script Info]\nCollisions: Diagonal\n").value;
        let (bad_props, warnings) = ScriptProperties::from_script_with_warnings(&bad_script);
        assert_eq!(bad_props.collisions, Some(Collisions::Normal));
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("Collisions"));
        assert_eq!(Collisions::from_ass("Diagonal"), Collisions::Normal);
    }
}
