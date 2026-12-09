//! Pure-Rust fast single-pass override tag stripper (`Strip tags`).

use ass_core::{EditCommand, ScriptFile};

use crate::tag_util::sorted_unique_valid_rows;

/// Removes all balanced `{...}` override blocks from `text` while preserving `{=id}` extradata
/// prefix, `\N`, `\n`, `\h`.
#[must_use]
pub fn strip_override_text(text: &str) -> String {
    let plen = ass_core::extradata::event_extradata_prefix_len(text);
    let prefix = &text[..plen];
    let body = &text[plen..];
    if !body.contains('{') {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    out.push_str(prefix);
    let mut i = 0usize;
    let len = body.len();
    while i < len {
        let Some(rel_open) = body[i..].find('{') else {
            out.push_str(&body[i..]);
            break;
        };
        out.push_str(&body[i..i + rel_open]);
        let open_pos = i + rel_open;
        if let Some(rel_close) = body[open_pos + 1..].find('}') {
            i = open_pos + 1 + rel_close + 1;
        } else {
            out.push_str(&body[open_pos..]);
            break;
        }
    }
    out
}

/// Strips all `{...}` override blocks from `selected_rows`, returning ONE atomic [`EditCommand`]
/// and modified line count.
pub fn strip_override_tags(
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
        let after = strip_override_text(before);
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
    fn strips_blocks_while_keeping_ass_linebreaks_and_plain_text() {
        assert_eq!(
            strip_override_text(r"{\fad(100,100)\pos(1,2)}Xin chào\Nthế\hgiới{\r}!"),
            r"Xin chào\Nthế\hgiới!"
        );
    }

    #[test]
    fn strips_selected_rows_only_and_supports_atomic_undo() {
        let mut s = ScriptFile::new_default();
        let sec = s.ensure_events_section_mut();
        sec.push_event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(100),
            r"{\i1}Line 1",
        ));
        sec.push_event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(100),
            r"{\b1}Untouched",
        ));
        let (cmd, count) = strip_override_tags(&s, &[0]).expect("ok").expect("edit");
        assert_eq!(count, 1);
        cmd.apply(&mut s).expect("apply");
        let sec = s.events_section().expect("sec");
        assert_eq!(sec.get_event(0).expect("e0").text(), "Line 1");
        assert_eq!(sec.get_event(1).expect("e1").text(), r"{\b1}Untouched");
    }

    #[test]
    fn strip_tags_preserves_leading_extradata_prefix() {
        assert_eq!(strip_override_text(r"{=1}{\i1}Plain"), "{=1}Plain");
        let mut s = ScriptFile::new_default();
        s.ensure_events_section_mut().push_event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(100),
            "{=1}Plain",
        ));
        assert!(strip_override_tags(&s, &[0]).expect("ok").is_none());
    }
}
