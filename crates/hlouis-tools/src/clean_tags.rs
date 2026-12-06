//! Pure-Rust ASS override tag cleaner: merges adjacent blocks, deduplicates stateful tags,
//! preserves transforms `\t(...)` & `{comments}`, and strips empty `{}` blocks.

use ass_core::{EditCommand, RawOverrideItem, ScriptFile, scan_override_block};

use crate::tag_util::sorted_unique_valid_rows;

const LAST_WINS_TAGS: &[&str] = &[
    "fn", "fs", "b", "i", "u", "s", "bord", "xbord", "ybord", "shad", "xshad", "yshad", "be",
    "blur", "fscx", "fscy", "fsp", "frz", "frx", "fry", "fax", "fay", "an", "a", "q", "fe", "c",
    "1c", "2c", "3c", "4c", "alpha", "1a", "2a", "3a", "4a",
];

const FIRST_WINS_TAGS: &[&str] = &["pos", "move", "org", "fad", "fade"];

enum BlockToken<'a> {
    Comment(&'a str),
    Tag { name: &'a str, raw_args: &'a str },
}

fn is_last_wins(name: &str) -> bool {
    LAST_WINS_TAGS.contains(&name)
}

fn first_wins_slot(name: &str) -> Option<usize> {
    FIRST_WINS_TAGS.iter().position(|&k| k == name)
}

fn flush_merged_block(tokens: &[BlockToken<'_>], seen_first: &mut [bool; 5], out: &mut String) {
    if tokens.is_empty() {
        return;
    }

    // Track which last-wins tags are kept (index of the final occurrence of each tag name).
    let mut keep = vec![true; tokens.len()];
    let mut seen_last: Vec<(&str, usize)> = Vec::new();
    for (idx, tok) in tokens.iter().enumerate() {
        match *tok {
            BlockToken::Comment(c) => {
                if c.is_empty() {
                    keep[idx] = false;
                }
            }
            BlockToken::Tag { name, .. } => {
                if name == "r" {
                    seen_last.clear();
                } else if let Some(slot) = first_wins_slot(name) {
                    if seen_first[slot] {
                        keep[idx] = false;
                    } else {
                        seen_first[slot] = true;
                    }
                } else if is_last_wins(name) {
                    if let Some(prev) = seen_last.iter_mut().find(|(n, _)| *n == name) {
                        keep[prev.1] = false;
                        prev.1 = idx;
                    } else {
                        seen_last.push((name, idx));
                    }
                }
            }
        }
    }

    let any_kept = keep.iter().any(|&k| k);
    if !any_kept {
        return;
    }

    out.push('{');
    for (idx, tok) in tokens.iter().enumerate() {
        if !keep[idx] {
            continue;
        }
        match *tok {
            BlockToken::Comment(c) => out.push_str(c),
            BlockToken::Tag { name, raw_args } => {
                out.push('\\');
                out.push_str(name);
                out.push_str(raw_args);
            }
        }
    }
    out.push('}');
}

/// Cleans adjacent/redundant ASS override tags inside one line without regex.
#[must_use]
pub fn clean_override_text(text: &str) -> String {
    if !text.contains('{') {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut tokens: Vec<BlockToken<'_>> = Vec::with_capacity(16);
    let mut seen_first = [false; 5];
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;

    while i < len {
        let Some(rel_open) = text[i..].find('{') else {
            out.push_str(&text[i..]);
            break;
        };
        out.push_str(&text[i..i + rel_open]);
        i += rel_open;

        tokens.clear();
        while i < len && bytes[i] == b'{' {
            let block_start = i;
            let (after, closed) = scan_override_block(text, i + 1, |item| match item {
                RawOverrideItem::Comment(c) => tokens.push(BlockToken::Comment(c)),
                RawOverrideItem::Tag { name, raw_args } => {
                    tokens.push(BlockToken::Tag { name, raw_args });
                }
            });
            if !closed {
                flush_merged_block(&tokens, &mut seen_first, &mut out);
                tokens.clear();
                out.push_str(&text[block_start..after]);
                i = after;
                break;
            }
            i = after;
        }
        flush_merged_block(&tokens, &mut seen_first, &mut out);
    }

    out
}

/// Deduplicates ASS override tags on `selected_rows`, returning ONE atomic [`EditCommand`] and
/// modified line count.
pub fn clean_override_tags(
    script: &ScriptFile,
    selected_rows: &[usize],
) -> Result<Option<(EditCommand, usize)>, String> {
    if selected_rows.is_empty() {
        return Ok(None);
    }
    let Some(sec) = script.events_section() else {
        return Ok(None);
    };
    let rows = sorted_unique_valid_rows(script, selected_rows);
    let mut cmds = Vec::new();
    for idx in rows {
        let Some(ev) = sec.get_event(idx) else {
            continue;
        };
        let before = ev.text();
        if !before.contains('{') {
            continue;
        }
        let after = clean_override_text(before);
        if after != before {
            cmds.push(EditCommand::ModifyEventText {
                index: idx,
                before: before.to_owned(),
                after,
            });
        }
    }
    if cmds.is_empty() {
        Ok(None)
    } else {
        let count = cmds.len();
        Ok(Some((EditCommand::Batch(cmds), count)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ass_core::{AssEvent, AssTime};

    #[test]
    fn merges_adjacent_blocks_dedups_last_and_first_wins_keeps_transforms_and_comments() {
        let input = r"{}{\b1\fs20}{\b0\fs24\pos(10,20)}{comment\pos(99,99)\t(0,500,\fs40)}Hello{}";
        let cleaned = clean_override_text(input);
        assert_eq!(cleaned, r"{\b0\fs24\pos(10,20)comment\t(0,500,\fs40)}Hello");
    }

    #[test]
    fn drops_duplicate_first_wins_across_separated_blocks() {
        let input = r"{\pos(100,200)\fad(100,100)}A{\pos(300,400)\fad(200,200)\b1}B";
        assert_eq!(
            clean_override_text(input),
            r"{\pos(100,200)\fad(100,100)}A{\b1}B"
        );
    }

    #[test]
    fn atomic_command_modifies_only_dirty_rows() {
        let mut s = ScriptFile::new_default();
        let sec = s.ensure_events_section_mut();
        sec.push_event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(100),
            r"{\b1}{\b0}Test",
        ));
        sec.push_event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(100),
            "Plain line",
        ));
        let (cmd, modified) = clean_override_tags(&s, &[0, 1])
            .expect("ok")
            .expect("changed");
        assert_eq!(modified, 1);
        cmd.apply(&mut s).expect("apply");
        assert_eq!(
            s.events_section()
                .expect("sec")
                .get_event(0)
                .expect("e0")
                .text(),
            r"{\b0}Test"
        );
    }
}
