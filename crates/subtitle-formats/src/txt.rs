//! Plain-text transcript (`.txt`) reader and writer.
//!
//! Matches Aegisub 3.5.1 `src/subtitle_format_txt.cpp`:
//! - Rejects `# timecode` files with a clear parse error
//! - Supports configurable actor separator (`:`) and comment starter (`#`)
//! - On write, uses Aegisub's majority-actor heuristic (`num_actor_names > num_dialogue_lines / 2`)
//!   and strips ASS override tags.

use crate::SubtitleFormatError;
use ass_core::{AssEvent, AssTime, EventKind, ScriptFile};

/// Parses a plain-text transcript into an untimed ASS [`ScriptFile`].
pub fn open_txt(
    text: &str,
    actor_separator: char,
    comment_starter: char,
) -> Result<(ScriptFile, Vec<String>), SubtitleFormatError> {
    if text.is_empty() {
        return Err(SubtitleFormatError::EmptyInput);
    }

    let body = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    let mut script = ScriptFile::new_default();
    let mut warnings = Vec::new();
    let mut current_actor = String::new();
    let sec = script.ensure_events_section_mut();

    for raw_line in body.lines() {
        let mut value = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if value.is_empty() {
            continue;
        }

        if value.starts_with("# timecode") {
            return Err(SubtitleFormatError::ParseError(
                "file is a timecode file, cannot load as subtitles".to_owned(),
            ));
        }

        let mut is_comment = false;
        if let Some(after_comment) = value.strip_prefix(comment_starter) {
            is_comment = true;
            value = after_comment;
        }

        if !is_comment
            && !value.is_empty()
            && !value.starts_with(' ')
            && !value.starts_with('\t')
            && let Some(pos) = value.find(actor_separator)
        {
            current_actor.clear();
            current_actor.push_str(value[..pos].trim());
            value = &value[pos + actor_separator.len_utf8()..];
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

/// Strips `{...}` override blocks from ASS text into `out`.
fn strip_ass_tags_into(text: &str, out: &mut String) {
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
