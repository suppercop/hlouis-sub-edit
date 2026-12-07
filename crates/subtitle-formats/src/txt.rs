//! Plain-text transcript (`.txt`) reader and writer.
//!
//! Matches Aegisub 3.5.1 `src/subtitle_format_txt.cpp`:
//! - Rejects `# timecode` files with a clear parse error
//! - Supports configurable actor separator (`:`), comment starter (`#`), and `include_blank_lines`
//! - On write, uses Aegisub's majority-actor heuristic (`num_actor_names > num_dialogue_lines / 2`)
//!   and strips ASS override tags.

use crate::SubtitleFormatError;
use ass_core::{AssEvent, AssTime, EventKind, ScriptFile};

/// Options matching Aegisub 3.5.1's Text import dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TxtImportOptions {
    /// Delimiter separating actor name from dialogue text (default `":"`).
    pub actor_separator: String,
    /// Prefix marking comment lines (default `"#"`).
    pub comment_starter: String,
    /// Whether blank lines produce empty dialogue lines (default `false`).
    pub include_blank_lines: bool,
}

impl Default for TxtImportOptions {
    fn default() -> Self {
        Self {
            actor_separator: ":".to_owned(),
            comment_starter: "#".to_owned(),
            include_blank_lines: false,
        }
    }
}

/// Parses a plain-text transcript into an untimed ASS [`ScriptFile`] using [`TxtImportOptions`].
pub fn open_txt_with_options(
    text: &str,
    opts: &TxtImportOptions,
) -> Result<(ScriptFile, Vec<String>), SubtitleFormatError> {
    if text.is_empty() {
        return Err(SubtitleFormatError::EmptyInput);
    }

    let (has_bom, line_ending, body) = crate::strip_bom_and_detect_line_ending(text);
    let mut script = ScriptFile::new_default();
    script.has_bom = has_bom;
    script.line_ending = line_ending;
    let mut warnings = Vec::new();
    let mut current_actor = String::new();
    let sec = script.ensure_events_section_mut();

    for raw_line in body.lines() {
        let mut value = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if value.is_empty() {
            if opts.include_blank_lines {
                sec.push_event(AssEvent::dialogue(AssTime::ZERO, AssTime::ZERO, ""));
            }
            continue;
        }

        if value.starts_with("# timecode") {
            return Err(SubtitleFormatError::ParseError(
                "file is a timecode file, cannot load as subtitles".to_owned(),
            ));
        }

        let mut is_comment = false;
        if !opts.comment_starter.is_empty()
            && let Some(after_comment) = value.strip_prefix(opts.comment_starter.as_str())
        {
            is_comment = true;
            value = after_comment;
        }

        if !is_comment
            && !opts.actor_separator.is_empty()
            && !value.is_empty()
            && !value.starts_with(' ')
            && !value.starts_with('\t')
            && let Some(pos) = value.find(opts.actor_separator.as_str())
        {
            current_actor.clear();
            current_actor.push_str(value[..pos].trim());
            value = &value[pos + opts.actor_separator.len()..];
        }

        value = value.trim_start();
        if value.is_empty() {
            is_comment = true;
        }

        let mut ev = AssEvent::dialogue(AssTime::ZERO, AssTime::ZERO, value);
        if is_comment {
            ev.set_kind(EventKind::Comment);
        } else if !current_actor.is_empty() {
            ev.set_name(current_actor.as_str());
        }
        sec.push_event(ev);
    }

    if sec.event_count() == 0 {
        warnings.push("plain-text file contains 0 subtitle lines".to_owned());
    }

    Ok((script, warnings))
}

/// Parses a plain-text transcript into an untimed ASS [`ScriptFile`].
pub fn open_txt(
    text: &str,
    actor_separator: char,
    comment_starter: char,
) -> Result<(ScriptFile, Vec<String>), SubtitleFormatError> {
    let mut actor_buf = [0u8; 4];
    let mut comment_buf = [0u8; 4];
    let opts = TxtImportOptions {
        actor_separator: actor_separator.encode_utf8(&mut actor_buf).to_owned(),
        comment_starter: comment_starter.encode_utf8(&mut comment_buf).to_owned(),
        include_blank_lines: false,
    };
    open_txt_with_options(text, &opts)
}

/// Strips `{...}` override blocks from ASS text into `out`.
pub(crate) fn strip_ass_tags_into(text: &str, out: &mut String) {
    out.clear();
    let bytes = text.as_bytes();
    let mut i = 0usize;
    let mut in_tag = false;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'{' {
            in_tag = true;
            i += 1;
            continue;
        }
        if b == b'}' && in_tag {
            in_tag = false;
            i += 1;
            continue;
        }
        if in_tag {
            i += 1;
            continue;
        }
        let start = i;
        i += 1;
        while i < bytes.len() && bytes[i] != b'{' && bytes[i] != b'}' {
            i += 1;
        }
        out.push_str(&text[start..i]);
    }
}

/// Serializes `script` to Aegisub-compatible plain text (`.txt`).
#[must_use]
pub fn write_txt(script: &ScriptFile) -> String {
    let mut num_actor_names = 0usize;
    let mut num_dialogue_lines = 0usize;
    for ev in script.events() {
        if ev.kind() == EventKind::Dialogue {
            num_dialogue_lines += 1;
            if !ev.name().is_empty() {
                num_actor_names += 1;
            }
        }
    }
    let write_actors = num_actor_names > num_dialogue_lines / 2;

    let mut out = String::with_capacity(64 + num_dialogue_lines * 48);
    out.push_str("# Exported by hlouis-sub-edit\n");

    let mut stripped = String::with_capacity(128);
    for ev in script.events() {
        strip_ass_tags_into(ev.text(), &mut stripped);
        if stripped.is_empty() {
            continue;
        }
        if ev.kind() == EventKind::Comment {
            out.push_str("# ");
        }
        if write_actors {
            out.push_str(ev.name());
            out.push_str(": ");
        }
        out.push_str(&stripped);
        out.push('\n');
    }

    out
}
