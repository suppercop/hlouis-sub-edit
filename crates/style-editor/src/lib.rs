//! Aegisub 3.5.1 Style Editor & Style Manager editing logic
//! (`src/dialog_style_editor.cpp` and `src/dialog_style_manager.cpp`).
//!
//! Handles all 23 V4+ Style fields, `&HAABBGGRR` colour/alpha conversion, border styles `1/3/4`,
//! encodings including `-1`, clamping/validation, atomic `apply` with rename propagation via
//! [`styles_catalog::propagate_style_rename_events`], copy/duplicate/delete with in-use warnings,
//! and sorting.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use ass_core::{AssStyle, EditCommand, ScriptFile};
use std::cmp::Ordering;
use thiserror::Error;

/// Errors returned by `style-editor`.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum StyleEditorError {
    /// Script has no `[V4+ Styles]` section.
    #[error("script has no [V4+ Styles] section")]
    MissingStylesSection,
    /// Style name cannot be empty after trimming/sanitizing.
    #[error("style name cannot be empty")]
    EmptyName,
    /// Target style was not found.
    #[error("style not found: {0}")]
    StyleNotFound(String),
    /// Duplicate style name conflict.
    #[error("style name already exists: {0}")]
    DuplicateName(String),
}

const HEX_UPPER: &[u8; 16] = b"0123456789ABCDEF";

/// ASS V4+ colour (`&HAABBGGRR`, where `alpha == 0` is opaque and `255` is fully transparent).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AssColor {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    /// ASS transparency byte (`0x00` = opaque, `0xFF` = transparent).
    pub alpha: u8,
}

impl AssColor {
    /// Parses `&HAABBGGRR` (or `&HBBGGRR`, or legacy decimal integer) strings from `[V4+ Styles]`.
    #[must_use]
    pub fn parse_ass(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        let val = if let Some(stripped) = trimmed
            .strip_prefix("&H")
            .or_else(|| trimmed.strip_prefix("&h"))
        {
            let hex = stripped.strip_suffix('&').unwrap_or(stripped);
            if hex.is_empty() || hex.len() > 8 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                return None;
            }
            u32::from_str_radix(hex, 16).ok()?
        } else {
            let signed = trimmed.parse::<i64>().ok()?;
            if signed < i64::from(i32::MIN) || signed > i64::from(u32::MAX) {
                return None;
            }
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            {
                signed as u32
            }
        };
        Some(Self {
            r: (val & 0xFF) as u8,
            g: ((val >> 8) & 0xFF) as u8,
            b: ((val >> 16) & 0xFF) as u8,
            alpha: ((val >> 24) & 0xFF) as u8,
        })
    }

    /// Formats as canonical ASS `&HAABBGGRR` into a 10-byte stack buffer without `fmt` overhead.
    #[must_use]
    pub fn to_ass_string(self) -> String {
        let buf = [
            b'&',
            b'H',
            HEX_UPPER[usize::from(self.alpha >> 4)],
            HEX_UPPER[usize::from(self.alpha & 0x0F)],
            HEX_UPPER[usize::from(self.b >> 4)],
            HEX_UPPER[usize::from(self.b & 0x0F)],
            HEX_UPPER[usize::from(self.g >> 4)],
            HEX_UPPER[usize::from(self.g & 0x0F)],
            HEX_UPPER[usize::from(self.r >> 4)],
            HEX_UPPER[usize::from(self.r & 0x0F)],
        ];
        String::from_utf8(buf.to_vec()).unwrap_or_default()
    }
}

/// Supported ASS border styles (`1` = outline + shadow, `3` = opaque box, `4` = libass shadow box).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BorderStyle {
    OutlineAndShadow = 1,
    OpaqueBox = 3,
    ShadowBox = 4,
}

impl BorderStyle {
    /// Converts an ASS integer (`1`, `3`, `4`) into [`BorderStyle`], defaulting to `1`.
    #[must_use]
    pub const fn from_i32(v: i32) -> Self {
        match v {
            3 => Self::OpaqueBox,
            4 => Self::ShadowBox,
            _ => Self::OutlineAndShadow,
        }
    }
}

#[inline]
fn strip_star(s: &str) -> &str {
    if s.as_bytes().first() == Some(&b'*') {
        s.trim_start_matches('*')
    } else {
        s
    }
}

#[inline]
#[must_use]
pub fn cmp_style_names(a: &str, b: &str) -> Ordering {
    for (ba, bb) in a.bytes().zip(b.bytes()) {
        let ord = ba.to_ascii_lowercase().cmp(&bb.to_ascii_lowercase());
        if ord != Ordering::Equal {
            return ord;
        }
    }
    a.len().cmp(&b.len())
}

/// Finds a style in `script` by exact name or `*`-stripped ASCII case-insensitive match.
#[must_use]
pub fn find_style<'a>(script: &'a ScriptFile, name: &str) -> Option<&'a AssStyle> {
    let trimmed = strip_star(name);
    let mut ci_match = None;
    for s in script.styles() {
        if s.name() == name {
            return Some(s);
        }
        if ci_match.is_none() && strip_star(s.name()).eq_ignore_ascii_case(trimmed) {
            ci_match = Some(s);
        }
    }
    ci_match
}

/// Editable draft of an [`AssStyle`] inside the Style Editor dialog.
#[derive(Debug, Clone, PartialEq)]
#[allow(clippy::struct_excessive_bools)]
pub struct StyleDraft {
    pub name: String,
    pub fontname: String,
    pub fontsize: f64,
    pub primary_color: AssColor,
    pub secondary_color: AssColor,
    pub outline_color: AssColor,
    pub back_color: AssColor,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strike_out: bool,
    pub scale_x: f64,
    pub scale_y: f64,
    pub spacing: f64,
    pub angle: f64,
    pub border_style: BorderStyle,
    pub outline: f64,
    pub shadow: f64,
    pub alignment: u8,
    pub margin_l: i32,
    pub margin_r: i32,
    pub margin_v: i32,
    /// Windows charset encoding (`-1` = auto / default, `0` = ANSI, `1` = Default, `128` = Shift-JIS, `163` = Vietnamese, etc.).
    pub encoding: i32,
    /// Preview sample text shown in the Style Editor preview pane.
    pub preview_text: String,
}

impl StyleDraft {
    /// Initializes a [`StyleDraft`] from an existing [`AssStyle`].
    #[must_use]
    pub fn from_style(style: &AssStyle) -> Self {
        Self {
            name: style.name().to_owned(),
            fontname: style.fontname().to_owned(),
            fontsize: style.fontsize(),
            primary_color: AssColor::parse_ass(style.primary_colour()).unwrap_or(AssColor {
                r: 255,
                g: 255,
                b: 255,
                alpha: 0,
            }),
            secondary_color: AssColor::parse_ass(style.secondary_colour()).unwrap_or(AssColor {
                r: 255,
                g: 0,
                b: 0,
                alpha: 0,
            }),
            outline_color: AssColor::parse_ass(style.outline_colour()).unwrap_or(AssColor {
                r: 0,
                g: 0,
                b: 0,
                alpha: 0,
            }),
            back_color: AssColor::parse_ass(style.back_colour()).unwrap_or(AssColor {
                r: 0,
                g: 0,
                b: 0,
                alpha: 0,
            }),
            bold: style.bold() < 0 || style.bold() == 1 || style.bold() >= 700,
            italic: style.italic() != 0,
            underline: style.underline() != 0,
            strike_out: style.strike_out() != 0,
            scale_x: style.scale_x(),
            scale_y: style.scale_y(),
            spacing: style.spacing(),
            angle: style.angle(),
            border_style: BorderStyle::from_i32(style.border_style()),
            outline: style.outline(),
            shadow: style.shadow(),
            alignment: u8::try_from(style.alignment().clamp(1, 9)).unwrap_or(2),
            margin_l: style.margin_l(),
            margin_r: style.margin_r(),
            margin_v: style.margin_v(),
            encoding: style.encoding(),
            preview_text: "HLouisSub\\N0123 日本語".to_owned(),
        }
    }

    /// Sanitizes and clamps all fields into valid ASS ranges.
    ///
    /// # Errors
    /// Returns [`StyleEditorError::EmptyName`] if `name` is empty after stripping forbidden
    /// characters, whitespace, or leading `*` markers.
    pub fn validate_and_clamp(&mut self) -> Result<(), StyleEditorError> {
        let needs_name_clean = self
            .name
            .bytes()
            .any(|b| matches!(b, b',' | b'\r' | b'\n' | b'\\' | b'}' | b'\0'))
            || self.name.trim().len() != self.name.len();
        if needs_name_clean {
            let cleaned: String = self
                .name
                .chars()
                .filter(|&c| !matches!(c, ',' | '\r' | '\n' | '\\' | '}' | '\0'))
                .collect();
            cleaned.trim().clone_into(&mut self.name);
        }
        if self.name.is_empty() || strip_star(&self.name).trim().is_empty() {
            return Err(StyleEditorError::EmptyName);
        }

        let needs_font_clean = self
            .fontname
            .bytes()
            .any(|b| matches!(b, b',' | b'\r' | b'\n' | b'\0'));
        if needs_font_clean {
            self.fontname = self
                .fontname
                .chars()
                .filter(|&c| !matches!(c, ',' | '\r' | '\n' | '\0'))
                .collect();
        }
        if self.fontname.trim().is_empty() {
            "Arial".clone_into(&mut self.fontname);
        }

        let clamp_f64 = |v: f64, lo: f64, hi: f64, fallback: f64| {
            if v.is_finite() {
                v.clamp(lo, hi)
            } else {
                fallback
            }
        };
        self.fontsize = clamp_f64(self.fontsize, 1.0, 9999.0, 20.0);
        self.scale_x = clamp_f64(self.scale_x, 0.0, 10_000.0, 100.0);
        self.scale_y = clamp_f64(self.scale_y, 0.0, 10_000.0, 100.0);
        self.spacing = clamp_f64(self.spacing, -1000.0, 1000.0, 0.0);
        self.angle = clamp_f64(self.angle, -3600.0, 3600.0, 0.0);
        self.outline = clamp_f64(self.outline, 0.0, 500.0, 2.0);
        self.shadow = clamp_f64(self.shadow, 0.0, 500.0, 2.0);
        self.alignment = self.alignment.clamp(1, 9);
        self.margin_l = self.margin_l.clamp(0, 9999);
        self.margin_r = self.margin_r.clamp(0, 9999);
        self.margin_v = self.margin_v.clamp(0, 9999);
        self.encoding = self.encoding.clamp(-1, 255);
        Ok(())
    }

    /// Writes draft fields onto an existing [`AssStyle`].
    pub fn write_into(&self, target: &mut AssStyle) {
        target.set_name(self.name.clone());
        target.set_fontname(self.fontname.clone());
        target.set_fontsize(self.fontsize);
        target.set_primary_colour(self.primary_color.to_ass_string());
        target.set_secondary_colour(self.secondary_color.to_ass_string());
        target.set_outline_colour(self.outline_color.to_ass_string());
        target.set_back_colour(self.back_color.to_ass_string());
        let cur_bold = target.bold() < 0 || target.bold() == 1 || target.bold() >= 700;
        if self.bold != cur_bold {
            target.set_bold(if self.bold { -1 } else { 0 });
        }
        target.set_italic(if self.italic { -1 } else { 0 });
        target.set_underline(if self.underline { -1 } else { 0 });
        target.set_strike_out(if self.strike_out { -1 } else { 0 });
        target.set_scale_x(self.scale_x);
        target.set_scale_y(self.scale_y);
        target.set_spacing(self.spacing);
        target.set_angle(self.angle);
        target.set_border_style(self.border_style as i32);
        target.set_outline(self.outline);
        target.set_shadow(self.shadow);
        target.set_alignment(i32::from(self.alignment));
        target.set_margin_l(self.margin_l);
        target.set_margin_r(self.margin_r);
        target.set_margin_v(self.margin_v);
        target.set_encoding(self.encoding);
    }
}

/// Applies a [`StyleDraft`] to `script` (replacing `original_name`), propagating any rename to
/// event `Style` fields and `\rOldName` tags via [`styles_catalog::propagate_style_rename_events`]
/// as ONE atomic [`EditCommand::Batch`].
///
/// # Errors
/// Returns [`StyleEditorError`] on validation failure, missing style, or duplicate target name.
pub fn apply_style_edit(
    script: &ScriptFile,
    original_name: &str,
    draft: &mut StyleDraft,
    propagate_rename: bool,
) -> Result<EditCommand, StyleEditorError> {
    draft.validate_and_clamp()?;
    let styles_sec = script
        .styles_section()
        .ok_or(StyleEditorError::MissingStylesSection)?;

    let orig_trimmed = strip_star(original_name);
    let draft_trimmed = strip_star(&draft.name);

    let mut target: Option<(usize, &AssStyle)> = None;
    for (i, s) in styles_sec.styles().enumerate() {
        let s_trimmed = strip_star(s.name());
        if target.is_none()
            && (s.name() == original_name || s_trimmed.eq_ignore_ascii_case(orig_trimmed))
        {
            target = Some((i, s));
        }
    }

    let (style_idx, target_style) =
        target.ok_or_else(|| StyleEditorError::StyleNotFound(original_name.to_owned()))?;
    let actually_renamed = draft.name != target_style.name();
    let duplicate = actually_renamed
        && styles_sec.styles().enumerate().any(|(i, s)| {
            i != style_idx && strip_star(s.name()).eq_ignore_ascii_case(draft_trimmed)
        });
    if duplicate {
        return Err(StyleEditorError::DuplicateName(draft.name.clone()));
    }
    let before = target_style.clone();
    let mut after = before.clone();
    draft.write_into(&mut after);

    if !actually_renamed {
        return Ok(EditCommand::ModifyStyle {
            index: style_idx,
            before: Box::new(before),
            after: Box::new(after),
        });
    }

    let mut cmds = Vec::with_capacity(if propagate_rename { 64 } else { 1 });
    cmds.push(EditCommand::ModifyStyle {
        index: style_idx,
        before: Box::new(before),
        after: Box::new(after),
    });
    if propagate_rename {
        styles_catalog::propagate_style_rename_events(
            script,
            original_name,
            &draft.name,
            &mut cmds,
        );
    }
    Ok(EditCommand::Batch(cmds))
}

/// Inserts a brand-new style from `draft` into `script` (creating `[V4+ Styles]` if missing),
/// optionally propagating any rename from an undefined `original_name` referenced by events.
///
/// # Errors
/// Returns [`StyleEditorError::EmptyName`] or [`StyleEditorError::DuplicateName`] on invalid or
/// colliding names.
pub fn insert_new_style(
    script: &ScriptFile,
    original_name: &str,
    draft: &mut StyleDraft,
    propagate_rename: bool,
) -> Result<EditCommand, StyleEditorError> {
    draft.validate_and_clamp()?;
    let draft_trimmed = strip_star(&draft.name);
    let insert_idx = if let Some(sec) = script.styles_section() {
        if sec
            .styles()
            .any(|s| strip_star(s.name()).eq_ignore_ascii_case(draft_trimmed))
        {
            return Err(StyleEditorError::DuplicateName(draft.name.clone()));
        }
        sec.style_count()
    } else {
        0
    };

    let mut new_style = AssStyle::default();
    draft.write_into(&mut new_style);
    let insert_cmd = EditCommand::InsertStyle {
        index: insert_idx,
        style: Box::new(new_style),
    };

    if propagate_rename && !strip_star(original_name).is_empty() && draft.name != original_name {
        let mut cmds = Vec::with_capacity(16);
        styles_catalog::propagate_style_rename_events(
            script,
            original_name,
            &draft.name,
            &mut cmds,
        );
        if !cmds.is_empty() {
            cmds.insert(0, insert_cmd);
            return Ok(EditCommand::Batch(cmds));
        }
    }
    Ok(insert_cmd)
}

/// Duplicates `style_name` with a unique suffix (`Copy of ...`) as an [`EditCommand::InsertStyle`].
///
/// # Errors
/// Returns [`StyleEditorError`] if `[V4+ Styles]` or `style_name` is missing.
pub fn duplicate_style(
    script: &ScriptFile,
    style_name: &str,
) -> Result<EditCommand, StyleEditorError> {
    duplicate_style_with_prefix(script, style_name, "Copy of")
}

/// Duplicates `style_name` using a localized prefix (e.g. `"Copy of"` or `"Bản sao của"`).
///
/// # Errors
/// Returns [`StyleEditorError`] if `[V4+ Styles]` or `style_name` is missing.
pub fn duplicate_style_with_prefix(
    script: &ScriptFile,
    style_name: &str,
    copy_prefix: &str,
) -> Result<EditCommand, StyleEditorError> {
    let sec = script
        .styles_section()
        .ok_or(StyleEditorError::MissingStylesSection)?;
    let target_trimmed = strip_star(style_name);
    let mut src: Option<&AssStyle> = None;
    let mut count = 0usize;
    for s in sec.styles() {
        count += 1;
        if src.is_none()
            && (s.name() == style_name || strip_star(s.name()).eq_ignore_ascii_case(target_trimmed))
        {
            src = Some(s);
        }
    }
    let src = src.ok_or_else(|| StyleEditorError::StyleNotFound(style_name.to_owned()))?;

    let prefix = copy_prefix.trim();
    let prefix = if prefix.is_empty() { "Copy of" } else { prefix };
    let name_exists = |cand: &str| {
        let cand_trimmed = strip_star(cand);
        sec.styles()
            .any(|s| strip_star(s.name()).eq_ignore_ascii_case(cand_trimmed))
    };
    let mut candidate = format!("{prefix} {}", src.name());
    let mut n = 2usize;
    while name_exists(&candidate) {
        candidate = format!("{prefix} {} ({n})", src.name());
        n += 1;
    }

    let mut cloned = src.clone();
    cloned.set_name(candidate);
    Ok(EditCommand::InsertStyle {
        index: count,
        style: Box::new(cloned),
    })
}

/// Outcome of preparing to delete a style, including the count of events currently using it.
#[derive(Debug, Clone)]
pub struct DeleteStylePlan {
    pub in_use_event_count: usize,
    pub command: EditCommand,
}

/// Prepares an atomic [`EditCommand::DeleteStyle`] along with an in-use event count warning.
///
/// # Errors
/// Returns [`StyleEditorError`] if `[V4+ Styles]` or `style_name` is missing.
pub fn prepare_delete_style(
    script: &ScriptFile,
    style_name: &str,
) -> Result<DeleteStylePlan, StyleEditorError> {
    let sec = script
        .styles_section()
        .ok_or(StyleEditorError::MissingStylesSection)?;
    let target_trimmed = strip_star(style_name);
    let (idx, target_style) = sec
        .styles()
        .enumerate()
        .find(|(_, s)| {
            s.name() == style_name || strip_star(s.name()).eq_ignore_ascii_case(target_trimmed)
        })
        .ok_or_else(|| StyleEditorError::StyleNotFound(style_name.to_owned()))?;

    let in_use = script
        .events()
        .filter(|e| {
            e.style_matches_ignore_ascii_case(target_trimmed)
                || styles_catalog::event_text_uses_r_style(e.text(), target_trimmed)
        })
        .count();
    Ok(DeleteStylePlan {
        in_use_event_count: in_use,
        command: EditCommand::DeleteStyle {
            index: idx,
            style: Box::new(target_style.clone()),
        },
    })
}

/// Sorts `[V4+ Styles]` alphabetically (case-insensitive) as one atomic [`EditCommand::Batch`].
///
/// # Errors
/// Returns [`StyleEditorError::MissingStylesSection`] if `[V4+ Styles]` is absent.
pub fn sort_styles(script: &ScriptFile) -> Result<EditCommand, StyleEditorError> {
    let sec = script
        .styles_section()
        .ok_or(StyleEditorError::MissingStylesSection)?;
    let styles: Vec<&AssStyle> = sec.styles().collect();
    let mut order: Vec<usize> = (0..styles.len()).collect();
    order.sort_by(|&a, &b| cmp_style_names(styles[a].name(), styles[b].name()));
    let mut cmds = Vec::new();
    for (dst, &src) in order.iter().enumerate() {
        if dst != src {
            cmds.push(EditCommand::ModifyStyle {
                index: dst,
                before: Box::new(styles[dst].clone()),
                after: Box::new(styles[src].clone()),
            });
        }
    }
    Ok(EditCommand::Batch(cmds))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn color_roundtrip_apply_rename_duplicate_delete_and_sort() {
        let col = AssColor::parse_ass("&H80332211").expect("col");
        assert_eq!(
            col,
            AssColor {
                r: 0x11,
                g: 0x22,
                b: 0x33,
                alpha: 0x80
            }
        );
        assert_eq!(col.to_ass_string(), "&H80332211");
        // Reject invalid signs / too-long hex, accept legacy decimal.
        assert_eq!(AssColor::parse_ass("&H+112233"), None);
        assert_eq!(AssColor::parse_ass("&H123456789"), None);
        assert_eq!(
            AssColor::parse_ass("16777215"),
            Some(AssColor {
                r: 0xFF,
                g: 0xFF,
                b: 0xFF,
                alpha: 0x00
            })
        );

        let mut script = ass_core::parse_ass(
            "[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Zebra,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,1,0,0,0,100,100,0,0,1,2,2,2,10,10,10,-1\nStyle: Alpha,Arial,36,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,3,2,2,8,10,10,10,1\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:03.00,Zebra,,0,0,0,,{\\rZebra}Hi\n",
        )
        .value;

        let z = script.styles().next().expect("z");
        assert_eq!(z.encoding(), -1);
        let mut draft = StyleDraft::from_style(z);
        assert!(draft.bold, "Bold: 1 must parse as bold");
        draft.name = "SignMain".to_owned();
        draft.border_style = BorderStyle::ShadowBox;
        draft.fontsize = 54.0;

        let cmd = apply_style_edit(&script, "Zebra", &mut draft, true).expect("apply");
        cmd.apply(&mut script).expect("exec");
        assert_eq!(script.events().next().expect("ev").style(), "SignMain");
        assert_eq!(
            script.events().next().expect("ev").text(),
            r"{\rSignMain}Hi"
        );

        let dup = duplicate_style(&script, "SignMain").expect("dup");
        dup.apply(&mut script).expect("apply dup");
        assert_eq!(script.styles().count(), 3);

        let del_plan = prepare_delete_style(&script, "SignMain").expect("del");
        assert_eq!(del_plan.in_use_event_count, 1);

        let sort_cmd = sort_styles(&script).expect("sort");
        sort_cmd.apply(&mut script).expect("apply sort");
        let names: Vec<&str> = script.styles().map(AssStyle::name).collect();
        assert_eq!(names, vec!["Alpha", "Copy of SignMain", "SignMain"]);
    }

    #[test]
    fn validate_strips_commas_before_empty_font_check_and_rejects_stars_only_name() {
        let mut draft = StyleDraft::from_style(&AssStyle::default());
        draft.name = "***".to_owned();
        assert_eq!(draft.validate_and_clamp(), Err(StyleEditorError::EmptyName));

        draft.name = "Valid".to_owned();
        draft.fontname = ",,,\r\n".to_owned();
        draft.fontsize = 1500.0;
        draft.validate_and_clamp().expect("valid");
        assert_eq!(draft.fontname, "Arial");
        assert!((draft.fontsize - 1500.0).abs() < f64::EPSILON);
    }

    #[test]
    fn delete_plan_and_undo_redo_with_nested_t_and_rnd_tags() {
        let raw = "\
[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1
Style: nd5,Arial,36,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,8,10,10,10,1
Style: Sign,Arial,36,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,8,10,10,10,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,{\\rnd5\\t(\\clip(0,0,10,10)\\rSign)}Hi
";
        let mut script = ass_core::parse_ass(raw).value;
        // `\rnd5` must NOT count as using style `nd5`.
        let nd5_plan = prepare_delete_style(&script, "nd5").expect("nd5");
        assert_eq!(nd5_plan.in_use_event_count, 0);
        // `\rSign` after nested `\clip(...)` inside `\t(...)` MUST count as using `Sign`.
        let sign_plan = prepare_delete_style(&script, "Sign").expect("Sign");
        assert_eq!(sign_plan.in_use_event_count, 1);

        // Undo/redo round-trip for rename propagation + sort.
        let mut history = ass_core::UndoHistory::default();
        let mut draft = StyleDraft::from_style(script.styles().nth(2).expect("Sign"));
        draft.name = "A_Sign".to_owned();
        let rename_cmd = apply_style_edit(&script, "Sign", &mut draft, true).expect("rename");
        history.execute(&mut script, rename_cmd).expect("exec");
        assert_eq!(
            script.events().next().expect("ev").text(),
            r"{\rnd5\t(\clip(0,0,10,10)\rA_Sign)}Hi"
        );
        let sort_cmd = sort_styles(&script).expect("sort");
        history.execute(&mut script, sort_cmd).expect("exec sort");
        let sorted_names: Vec<&str> = script.styles().map(AssStyle::name).collect();
        assert_eq!(sorted_names, vec!["A_Sign", "Default", "nd5"]);

        assert!(history.undo(&mut script).expect("undo sort"));
        assert!(history.undo(&mut script).expect("undo rename"));
        let restored_names: Vec<&str> = script.styles().map(AssStyle::name).collect();
        assert_eq!(restored_names, vec!["Default", "nd5", "Sign"]);
        assert_eq!(
            script.events().next().expect("ev").text(),
            r"{\rnd5\t(\clip(0,0,10,10)\rSign)}Hi"
        );
    }

    #[test]
    fn opus_58_style_draft_preserves_numeric_opentype_bold_weights_when_unchanged() {
        for raw_weight in [300_i32, 600, 700, 900] {
            let mut st = AssStyle::default();
            st.set_name("OpenType".to_owned());
            st.set_bold(raw_weight);
            let mut draft = StyleDraft::from_style(&st);
            assert_eq!(draft.bold, raw_weight >= 700);

            // Editing an unrelated property must not clobber numeric Bold weight.
            draft.margin_v = 25;
            let mut updated = st.clone();
            draft.write_into(&mut updated);
            assert_eq!(updated.bold(), raw_weight);
            assert_eq!(updated.margin_v(), 25);

            // Explicitly toggling Bold in the editor overrides with -1 / 0.
            draft.bold = !draft.bold;
            let mut toggled = st.clone();
            draft.write_into(&mut toggled);
            assert_eq!(toggled.bold(), if draft.bold { -1 } else { 0 });
        }
    }

    #[test]
    fn w24_insert_new_style_find_style_and_localized_duplicate_prefix() {
        let mut srt_script = ass_core::parse_ass(
            "[Script Info]\nScriptType: v4.00+\n\n\
             [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
             Dialogue: 0,0:00:01.00,0:00:03.00,Ghost,,0,0,0,,{\\rGhost}Hi\n",
        )
        .value;
        assert!(srt_script.styles_section().is_none());

        let mut draft = StyleDraft::from_style(&AssStyle::default());
        draft.name = "GhostFixed".to_owned();
        draft.fontsize = 44.0;
        let cmd = insert_new_style(&srt_script, "Ghost", &mut draft, true).expect("insert");
        let mut history = ass_core::UndoHistory::default();
        history.execute(&mut srt_script, cmd).expect("exec");
        assert!(srt_script.styles().any(|s| s.name() == "GhostFixed"));
        assert_eq!(
            srt_script.events().next().expect("ev").style(),
            "GhostFixed"
        );
        assert_eq!(
            srt_script.events().next().expect("ev").text(),
            r"{\rGhostFixed}Hi"
        );

        // Duplicate check against existing style.
        let mut dup_draft = draft.clone();
        assert_eq!(
            insert_new_style(&srt_script, "Other", &mut dup_draft, true),
            Err(StyleEditorError::DuplicateName("GhostFixed".to_owned()))
        );

        assert!(history.undo(&mut srt_script).expect("undo"));
        assert_eq!(srt_script.styles().count(), 0);
        assert_eq!(srt_script.events().next().expect("ev").style(), "Ghost");

        // find_style matches *Default / case-insensitively and cmp_style_names orders consistently.
        let mut sc = ScriptFile::new_default();
        let dup1 = duplicate_style_with_prefix(&sc, "*default", "Bản sao của").expect("dup vi");
        dup1.apply(&mut sc).expect("apply dup1");
        let dup2 = duplicate_style_with_prefix(&sc, "Default", "Bản sao của").expect("dup2 vi");
        dup2.apply(&mut sc).expect("apply dup2");
        let names: Vec<&str> = sc.styles().map(AssStyle::name).collect();
        assert_eq!(
            names,
            vec!["Default", "Bản sao của Default", "Bản sao của Default (2)"]
        );
        assert_eq!(
            find_style(&sc, "*default").map(AssStyle::name),
            Some("Default")
        );
        assert_eq!(
            cmp_style_names("zeta", "ßeta"),
            Ordering::Less,
            "cmp_style_names uses consistent ASCII CI ordering"
        );
    }
}
