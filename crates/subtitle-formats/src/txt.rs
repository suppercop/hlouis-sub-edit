//! Plain-text transcript (`.txt`) reader and writer.
//!
//! Matches Aegisub 3.5.1 `src/subtitle_format_txt.cpp`:
//! - Rejects `# timecode` files with a clear parse error
//! - Supports configurable actor separator (`:`), comment starter (`#`), and `include_blank_lines`
//! - On write, uses Aegisub's majority-actor heuristic (`num_actor_names > num_dialogue_lines / 2`)
//!   and strips ASS override tags.

use crate::SubtitleFormatError;
use ass_core::extradata::event_extradata_prefix_len;
use ass_core::tags::{RawOverrideItem, scan_override_block};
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

    for mut value in crate::split_lines_any(body) {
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

#[inline]
fn is_plain_single_line_ass(bytes: &[u8]) -> bool {
    !bytes.iter().any(|&b| b <= b'\r' || b == b'{' || b == b'\\')
}

#[inline]
fn push_txt_row(out: &mut String, is_comment: bool, write_actors: bool, actor: &str, text: &str) {
    let extra = (usize::from(is_comment) * 2)
        + if write_actors { actor.len() + 2 } else { 0 }
        + text.len()
        + 1;
    out.reserve(extra);
    if is_comment {
        out.push_str("# ");
    }
    if write_actors {
        out.push_str(actor);
        out.push_str(": ");
    }
    out.push_str(text);
    out.push('\n');
}

/// Appends ASS text to `out` after stripping `{=id}` prefixes and `{...}` override blocks
/// (tracking `\p1..\p0` and `\r` drawing levels without swallowing unclosed `{`), mapping
/// `\N`/`\n` -> `nl` and `\h` -> `' '`.
pub(crate) fn append_stripped_ass_blocks_with_breaks(
    text: &str,
    nl: &str,
    strip_raw_newlines: bool,
    out: &mut String,
) {
    let all_bytes = text.as_bytes();
    if is_plain_single_line_ass(all_bytes) {
        out.push_str(text);
        return;
    }
    let prefix_len = if all_bytes.starts_with(b"{=") {
        event_extradata_prefix_len(text)
    } else {
        0
    };
    let body = &text[prefix_len..];
    let bytes = body.as_bytes();
    let len = bytes.len();
    let mut drawing_level = 0u32;
    let mut i = 0usize;

    while i < len {
        if bytes[i] == b'{' {
            if bytes[i + 1..].contains(&b'}') {
                let (next_i, _) = scan_override_block(body, i + 1, |item| {
                    let RawOverrideItem::Tag { name, raw_args } = item else {
                        return;
                    };
                    if name == "p" {
                        let raw_arg = raw_args.trim();
                        if raw_arg.is_empty() {
                            drawing_level = 0;
                        } else if let Ok(v) = raw_arg.parse::<i32>() {
                            drawing_level = v.max(0).cast_unsigned();
                        }
                    } else if name == "r" {
                        drawing_level = 0;
                    }
                });
                i = next_i;
                continue;
            }
            if drawing_level == 0 {
                out.push('{');
            }
            i += 1;
            continue;
        }
        if drawing_level > 0 {
            let next_brace = bytes[i..].iter().position(|&b| b == b'{');
            i = next_brace.map_or(len, |rel| i + rel);
            continue;
        }
        if bytes[i] == b'\\' && i + 1 < len {
            match bytes[i + 1] {
                b'N' | b'n' => {
                    out.push_str(nl);
                    i += 2;
                    continue;
                }
                b'h' => {
                    out.push(' ');
                    i += 2;
                    continue;
                }
                _ => {}
            }
        }
        if bytes[i] == b'\r' {
            i += 1;
            continue;
        }
        if bytes[i] == b'\n' {
            if !strip_raw_newlines {
                out.push_str(nl);
            }
            i += 1;
            continue;
        }
        let start = i;
        i += 1;
        while i < len {
            let b = bytes[i];
            if b == b'{' || b == b'\r' || b == b'\n' {
                break;
            }
            if b == b'\\' && i + 1 < len && matches!(bytes[i + 1], b'N' | b'n' | b'h') {
                break;
            }
            i += 1;
        }
        out.push_str(&body[start..i]);
    }
}

/// Clears `out` and formats stripped ASS text with `\N`/`\n` -> `nl` and `\h` -> `' '`.
pub(crate) fn strip_ass_blocks_with_breaks_into(
    text: &str,
    nl: &str,
    strip_raw_newlines: bool,
    out: &mut String,
) {
    out.clear();
    append_stripped_ass_blocks_with_breaks(text, nl, strip_raw_newlines, out);
}

/// Serializes `script` to Aegisub-compatible plain text (`.txt`).
#[must_use]
pub fn write_txt(script: &ScriptFile) -> String {
    let mut num_actor_names = 0usize;
    let mut num_dialogue_lines = 0usize;
    let mut num_events = 0usize;
    for ev in script.events() {
        num_events += 1;
        if ev.kind() == EventKind::Dialogue {
            num_dialogue_lines += 1;
            if !ev.name().is_empty() {
                num_actor_names += 1;
            }
        }
    }
    let write_actors = num_actor_names > num_dialogue_lines / 2;

    let mut out = String::with_capacity(64 + num_events * 48);
    out.push_str("# Exported by hlouis-sub-edit\n");

    let mut stripped = String::new();
    for ev in script.events() {
        let raw = ev.text();
        if raw.is_empty() {
            continue;
        }
        if is_plain_single_line_ass(raw.as_bytes()) {
            push_txt_row(
                &mut out,
                ev.kind() == EventKind::Comment,
                write_actors,
                ev.name(),
                raw,
            );
            continue;
        }
        strip_ass_blocks_with_breaks_into(raw, "\n", false, &mut stripped);
        if stripped.is_empty() {
            continue;
        }
        push_txt_row(
            &mut out,
            ev.kind() == EventKind::Comment,
            write_actors,
            ev.name(),
            &stripped,
        );
    }

    out
}
