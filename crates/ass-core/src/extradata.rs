//! Aegisub 3.2+ / 3.5 / `arch1t3cht` `[Aegisub Extradata]` parser & writer with full support for
//! `_aegi_folddata` line folding (`Data: <id>,_aegi_folddata,e<side>;<collapsed>;<fold_id>` and
//! inline `{=<id>...}` event prefixes).

use crate::model::{RawSection, ScriptFile, Section};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;

/// Extradata key used by `arch1t3cht/Aegisub` and `TypesettingTools/Aegisub` for grid line folds.
pub const FOLD_DATA_KEY: &str = "_aegi_folddata";

/// Section header for Aegisub extradata.
pub const EXTRADATA_HEADER: &str = "[Aegisub Extradata]";

/// One `Data: <id>,<key>,<type><value>` entry inside `[Aegisub Extradata]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtradataEntry {
    pub id: u32,
    pub key: String,
    /// `'e'` for inline-string escaped values, `'u'` for uuencoded values.
    pub kind: char,
    pub value: String,
}

/// One logical fold spanning inclusive event indices `start..=end` (nested folds supported).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FoldRange {
    pub id: u32,
    pub start: usize,
    pub end: usize,
    pub collapsed: bool,
}

/// Decodes Aegisub's inline-string escaping (`#XX` hex escapes used by `e`-typed extradata).
#[must_use]
pub fn decode_inline_string(raw: &str) -> String {
    if !raw.contains('#') {
        return raw.to_owned();
    }
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'#'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

/// Encodes a string with Aegisub's inline-string escaping (`#`, `,`, `:`, `|`, control chars).
#[must_use]
pub fn encode_inline_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if ch.is_ascii() && ((ch as u8) < 0x20 || matches!(ch, '#' | ',' | ':' | '|' | '\x7F')) {
            let _ = write!(out, "#{:02X}", ch as u8);
        } else {
            out.push(ch);
        }
    }
    out
}

#[inline]
const fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Parses all `Data:` lines from the `[Aegisub Extradata]` section of `script`.
#[must_use]
pub fn parse_extradata(script: &ScriptFile) -> Vec<ExtradataEntry> {
    let mut out = Vec::new();
    for sec in &script.sections {
        if let Section::Unknown(raw) = sec
            && raw.header.trim().eq_ignore_ascii_case(EXTRADATA_HEADER)
        {
            for line in &raw.lines {
                if let Some(entry) = parse_data_line(line) {
                    out.push(entry);
                }
            }
        }
    }
    out
}

fn is_data_line(line: &str) -> bool {
    line.len() >= 5 && line.as_bytes()[..5].eq_ignore_ascii_case(b"Data:")
}

fn parse_data_line(line: &str) -> Option<ExtradataEntry> {
    if !is_data_line(line) {
        return None;
    }
    let rest = line[5..].trim_start();
    let (id_str, rest) = rest.split_once(',')?;
    let id = id_str.trim().parse::<u32>().ok()?;
    let (key_raw, val_raw) = rest.split_once(',')?;
    let key = decode_inline_string(key_raw.trim());
    let mut chars = val_raw.chars();
    let kind = chars.next()?;
    let payload = chars.as_str();
    let value = if kind == 'e' {
        decode_inline_string(payload)
    } else {
        payload.to_owned()
    };
    Some(ExtradataEntry {
        id,
        key,
        kind,
        value,
    })
}

/// Returns the byte length of a valid leading `{=<id1>=<id2>...}` extradata prefix without
/// heap allocations (or `0` if `text` does not begin with a valid extradata prefix).
#[inline]
#[must_use]
pub fn event_extradata_prefix_len(text: &str) -> usize {
    let Some(after_open) = text.strip_prefix("{=") else {
        return 0;
    };
    let Some(close_idx) = after_open.find('}') else {
        return 0;
    };
    let inner = &after_open[..close_idx];
    let mut any_id = false;
    for part in inner.split('=') {
        if part.is_empty() {
            continue;
        }
        if part.parse::<u32>().is_err() {
            return 0;
        }
        any_id = true;
    }
    if any_id { 2 + close_idx + 1 } else { 0 }
}

/// Splits all consecutive numeric metadata blocks from the visible body, without allocating.
/// A literal or malformed block belongs to the body, even when it starts with "{=".
#[inline]
#[must_use]
pub fn split_event_extradata_prefixes(text: &str) -> (&str, &str) {
    let mut body = text;
    while body.as_bytes().starts_with(b"{=") {
        let len = event_extradata_prefix_len(body);
        if len == 0 {
            break;
        }
        body = &body[len..];
    }
    text.split_at(text.len() - body.len())
}

/// Extracts leading `{=<id1>=<id2>...}` extradata IDs from an ASS event text and returns
/// `(ids, rest_of_text)`.
#[must_use]
pub fn parse_event_extradata_prefix(text: &str) -> (Vec<u32>, &str) {
    let Some(after_open) = text.strip_prefix("{=") else {
        return (Vec::new(), text);
    };
    let Some(close_idx) = after_open.find('}') else {
        return (Vec::new(), text);
    };
    let inner = &after_open[..close_idx];
    let mut ids = Vec::new();
    for part in inner.split('=') {
        if part.is_empty() {
            continue;
        }
        let Ok(id) = part.parse::<u32>() else {
            return (Vec::new(), text);
        };
        ids.push(id);
    }
    if ids.is_empty() {
        return (Vec::new(), text);
    }
    (ids, &after_open[close_idx + 1..])
}

/// Formats a leading `{=<id1>=<id2>...}` prefix (or empty string if `ids` is empty) before `body`.
#[must_use]
pub fn format_event_extradata_prefix(ids: &[u32], body: &str) -> String {
    if ids.is_empty() {
        return body.to_owned();
    }
    let mut out = String::with_capacity(body.len() + ids.len() * 4 + 2);
    out.push('{');
    for &id in ids {
        let _ = write!(out, "={id}");
    }
    out.push('}');
    out.push_str(body);
    out
}

/// Parses one `_aegi_folddata` payload (`"<side>;<collapsed>;<fold_id>"`).
/// `side`: `0` = fold start, `1` = fold end.
#[must_use]
fn parse_fold_payload(val: &str) -> Option<(u8, bool, u32)> {
    let mut parts = val.split(';');
    let side = parts.next()?.trim().parse::<u8>().ok()?;
    let collapsed = parts.next()?.trim().parse::<u8>().ok()? != 0;
    let fold_id = parts.next()?.trim().parse::<u32>().ok()?;
    if side > 1 {
        return None;
    }
    Some((side, collapsed, fold_id))
}

/// Extracts all valid [`FoldRange`] entries from `script`'s `[Aegisub Extradata]` `_aegi_folddata`
/// entries and event `{=id}` prefixes, sorted by `(start, Reverse(end))` (outermost first).
#[must_use]
pub fn extract_folds(script: &ScriptFile) -> Vec<FoldRange> {
    let entries = parse_extradata(script);
    if entries.is_empty() {
        return Vec::new();
    }
    let mut fold_by_extra_id: HashMap<u32, (u8, bool, u32)> = HashMap::new();
    for e in entries {
        if e.key == FOLD_DATA_KEY
            && let Some(parsed) = parse_fold_payload(&e.value)
        {
            fold_by_extra_id.insert(e.id, parsed);
        }
    }
    if fold_by_extra_id.is_empty() {
        return Vec::new();
    }

    // Track start and end row indices per fold_id.
    let mut starts: HashMap<u32, (usize, bool)> = HashMap::new();
    let mut ends: HashMap<u32, (usize, bool)> = HashMap::new();
    for (row_idx, ev) in script.events().enumerate() {
        let (ids, _) = parse_event_extradata_prefix(ev.text());
        for extra_id in ids {
            if let Some(&(side, collapsed, fold_id)) = fold_by_extra_id.get(&extra_id) {
                if side == 0 {
                    starts.entry(fold_id).or_insert((row_idx, collapsed));
                } else {
                    ends.insert(fold_id, (row_idx, collapsed));
                }
            }
        }
    }

    let mut folds = Vec::new();
    for (fold_id, (start_row, start_col)) in starts {
        if let Some(&(end_row, end_col)) = ends.get(&fold_id)
            && end_row > start_row
        {
            folds.push(FoldRange {
                id: fold_id,
                start: start_row,
                end: end_row,
                collapsed: start_col || end_col,
            });
        }
    }
    folds.sort_by_key(|f| (f.start, std::cmp::Reverse(f.end), f.id));
    folds
}

/// Writes `folds` into `script` in exact `arch1t3cht/Aegisub` `_aegi_folddata` format while
/// preserving all non-fold `[Aegisub Extradata]` entries and other `{=id}` references verbatim.
pub fn write_folds(script: &mut ScriptFile, folds: &[FoldRange]) {
    let existing = parse_extradata(script);
    let mut old_fold_extra_ids: HashSet<u32> = HashSet::new();
    let mut kept_entries: Vec<ExtradataEntry> = Vec::new();
    let mut max_extra_id = 0u32;

    for e in existing {
        if e.key == FOLD_DATA_KEY {
            old_fold_extra_ids.insert(e.id);
        } else {
            max_extra_id = max_extra_id.max(e.id);
            kept_entries.push(e);
        }
    }

    let mut row_add_ids: BTreeMap<usize, Vec<u32>> = BTreeMap::new();
    let mut next_extra_id = max_extra_id;
    let mut next_fold_id = folds.iter().map(|f| f.id).max().unwrap_or(0);
    let event_count = script
        .events_section()
        .map_or(0, crate::model::EventsSection::event_count);

    for f in folds {
        if f.start >= event_count || f.end >= event_count || f.end <= f.start {
            continue;
        }
        let fold_id = if f.id == 0 {
            next_fold_id = next_fold_id.saturating_add(1);
            next_fold_id
        } else {
            f.id
        };
        let col_flag = u8::from(f.collapsed);

        next_extra_id = next_extra_id.saturating_add(1);
        let start_eid = next_extra_id;
        kept_entries.push(ExtradataEntry {
            id: start_eid,
            key: FOLD_DATA_KEY.to_owned(),
            kind: 'e',
            value: format!("0;{col_flag};{fold_id}"),
        });
        row_add_ids.entry(f.start).or_default().push(start_eid);

        next_extra_id = next_extra_id.saturating_add(1);
        let end_eid = next_extra_id;
        kept_entries.push(ExtradataEntry {
            id: end_eid,
            key: FOLD_DATA_KEY.to_owned(),
            kind: 'e',
            value: format!("1;{col_flag};{fold_id}"),
        });
        row_add_ids.entry(f.end).or_default().push(end_eid);
    }

    // Update event prefixes only on lines that had old fold IDs or receive new fold IDs.
    if let Some(sec) = script.events_section_mut() {
        for row_idx in 0..sec.event_count() {
            let needs_add = row_add_ids.contains_key(&row_idx);
            let has_prefix = sec
                .get_event(row_idx)
                .is_some_and(|ev| ev.text().starts_with("{="));
            if !needs_add && !has_prefix {
                continue;
            }
            if let Some(ev) = sec.get_event_mut(row_idx) {
                let (mut ids, body) = parse_event_extradata_prefix(ev.text());
                let old_len = ids.len();
                ids.retain(|id| !old_fold_extra_ids.contains(id));
                let removed = ids.len() != old_len;
                if let Some(added) = row_add_ids.get(&row_idx) {
                    ids.extend_from_slice(added);
                }
                if removed || needs_add {
                    let new_text = format_event_extradata_prefix(&ids, body);
                    ev.set_text(new_text);
                }
            }
        }
    }

    update_extradata_section(script, &kept_entries);
}

#[inline]
fn script_has_extradata_section(script: &ScriptFile) -> bool {
    script.sections.iter().any(|sec| {
        matches!(sec, Section::Unknown(r) if r.header.trim().eq_ignore_ascii_case(EXTRADATA_HEADER))
    })
}

fn inverse_permutation(order: &[usize]) -> Option<Vec<usize>> {
    let n = order.len();
    let mut new_pos = vec![usize::MAX; n];
    for (dst, &src) in order.iter().enumerate() {
        if src >= n || new_pos[src] != usize::MAX {
            return None;
        }
        new_pos[src] = dst;
    }
    Some(new_pos)
}

/// Remaps `folds` across a general sort permutation `order` (`after[dst] = before[order[dst]]`) in
/// `O(N + K log N)` time.
///
/// A fold `start..=end` is preserved at `min_new..=max_new` whenever all member rows stay in one
/// contiguous block (`max_new - min_new == end - start`); any fold split apart by the sort is
/// dropped cleanly so fold boundaries never wrap unrelated rows.
#[must_use]
pub fn remapped_folds_for_permutation(folds: &[FoldRange], order: &[usize]) -> Vec<FoldRange> {
    if folds.is_empty() || order.is_empty() {
        return Vec::new();
    }
    let Some(new_pos) = inverse_permutation(order) else {
        return Vec::new();
    };
    let n = new_pos.len();

    // Bottom-up iterative min/max segment tree over `new_pos` for O(log N) span queries.
    let mut seg_min = vec![usize::MAX; n * 2];
    let mut seg_max = vec![0usize; n * 2];
    for (i, &p) in new_pos.iter().enumerate() {
        seg_min[n + i] = p;
        seg_max[n + i] = p;
    }
    for i in (1..n).rev() {
        seg_min[i] = seg_min[i * 2].min(seg_min[i * 2 + 1]);
        seg_max[i] = seg_max[i * 2].max(seg_max[i * 2 + 1]);
    }

    let mut out = Vec::with_capacity(folds.len());
    for &f in folds {
        if f.start >= f.end || f.end >= n {
            continue;
        }
        let mut l = f.start + n;
        let mut r = f.end + 1 + n;
        let mut min_new = usize::MAX;
        let mut max_new = 0usize;
        while l < r {
            if l & 1 == 1 {
                min_new = min_new.min(seg_min[l]);
                max_new = max_new.max(seg_max[l]);
                l += 1;
            }
            if r & 1 == 1 {
                r -= 1;
                min_new = min_new.min(seg_min[r]);
                max_new = max_new.max(seg_max[r]);
            }
            l >>= 1;
            r >>= 1;
        }
        if min_new < max_new && (max_new - min_new) == (f.end - f.start) {
            out.push(FoldRange {
                id: f.id,
                start: min_new,
                end: max_new,
                collapsed: f.collapsed,
            });
        }
    }
    out.sort_by_key(|f| (f.start, std::cmp::Reverse(f.end), f.id));
    out
}

/// Strictly order-preserving fold remapping for Move/Swap permutations (`O(N + K)`).
///
/// Unlike general `Sort`, Move/Swap operations must keep every row in `start..=end` contiguous in
/// exact `+1` relative order (`new_pos[i] == new_pos[start] + (i - start)`). Cyclic permutations
/// (e.g. moving a collapsed fold header row without its hidden body), reversals, and partial splits
/// drop the broken fold instead of burying its header or inverting it.
#[must_use]
pub fn remapped_folds_preserving_order(folds: &[FoldRange], order: &[usize]) -> Vec<FoldRange> {
    if folds.is_empty() || order.is_empty() {
        return Vec::new();
    }
    let Some(new_pos) = inverse_permutation(order) else {
        return Vec::new();
    };
    let n = new_pos.len();

    let mut breaks = Vec::with_capacity(n);
    breaks.push(0usize);
    for i in 1..n {
        let br = usize::from(new_pos[i] != new_pos[i - 1].saturating_add(1));
        breaks.push(breaks[i - 1] + br);
    }

    let mut out = Vec::with_capacity(folds.len());
    for &f in folds {
        if f.start >= f.end || f.end >= n {
            continue;
        }
        if breaks[f.end] == breaks[f.start] {
            out.push(FoldRange {
                id: f.id,
                start: new_pos[f.start],
                end: new_pos[f.end],
                collapsed: f.collapsed,
            });
        }
    }
    out.sort_by_key(|f| (f.start, std::cmp::Reverse(f.end), f.id));
    out
}

fn contains_permute_events(cmd: &crate::history::EditCommand) -> bool {
    match cmd {
        crate::history::EditCommand::PermuteEvents(_) => true,
        crate::history::EditCommand::Batch(cmds) => cmds.iter().any(contains_permute_events),
        _ => false,
    }
}

fn contains_sync_folds(cmd: &crate::history::EditCommand) -> bool {
    match cmd {
        crate::history::EditCommand::SyncFolds { .. } => true,
        crate::history::EditCommand::Batch(cmds) => cmds.iter().any(contains_sync_folds),
        _ => false,
    }
}

fn remap_folds_across_command(
    mut folds: Vec<FoldRange>,
    cmd: &crate::history::EditCommand,
    strict_order: bool,
) -> Vec<FoldRange> {
    match cmd {
        crate::history::EditCommand::PermuteEvents(order) => {
            if strict_order {
                remapped_folds_preserving_order(&folds, order)
            } else {
                remapped_folds_for_permutation(&folds, order)
            }
        }
        crate::history::EditCommand::Batch(cmds) => {
            for sub in cmds {
                folds = remap_folds_across_command(folds, sub, strict_order);
                if folds.is_empty() {
                    break;
                }
            }
            folds
        }
        _ => folds,
    }
}

fn wrap_permute_command_with_mode(
    script: &ScriptFile,
    permute_cmd: crate::history::EditCommand,
    strict_order: bool,
) -> crate::history::EditCommand {
    use crate::history::EditCommand;
    if !script_has_extradata_section(script)
        || !contains_permute_events(&permute_cmd)
        || contains_sync_folds(&permute_cmd)
    {
        return permute_cmd;
    }
    let before = extract_folds(script);
    if before.is_empty() {
        return permute_cmd;
    }
    let after = remap_folds_across_command(before.clone(), &permute_cmd, strict_order);
    let mut cmds = Vec::with_capacity(if after.is_empty() { 2 } else { 3 });
    cmds.push(EditCommand::SyncFolds {
        before,
        after: Vec::new(),
    });
    cmds.push(permute_cmd);
    if !after.is_empty() {
        cmds.push(EditCommand::SyncFolds {
            before: Vec::new(),
            after,
        });
    }
    EditCommand::Batch(cmds)
}

/// Wraps a sort/reorder permutation command (`EditCommand::PermuteEvents` or `Batch` containing
/// one) with [`EditCommand::SyncFolds`] steps before and after the permutation so `{=<id>}` fold
/// markers stay attached cleanly after sorting while keeping Undo/Redo 100% lossless.
///
/// Zero-allocation fast path when `script` has no `[Aegisub Extradata]` section or no folds.
#[must_use]
pub fn wrap_permute_command_preserving_folds(
    script: &ScriptFile,
    permute_cmd: crate::history::EditCommand,
) -> crate::history::EditCommand {
    wrap_permute_command_with_mode(script, permute_cmd, false)
}

/// Like [`wrap_permute_command_preserving_folds`], but requires strict `+1` unit-stride ordering
/// inside every preserved fold (`remapped_folds_preserving_order`), appropriate for Move/Swap edits.
#[must_use]
pub fn wrap_move_command_preserving_folds(
    script: &ScriptFile,
    move_cmd: crate::history::EditCommand,
) -> crate::history::EditCommand {
    wrap_permute_command_with_mode(script, move_cmd, true)
}

fn update_extradata_section(script: &mut ScriptFile, kept_entries: &[ExtradataEntry]) {
    let existing_sec_idx = script.sections.iter().position(|sec| {
        matches!(
            sec,
            Section::Unknown(raw) if raw.header.trim().eq_ignore_ascii_case(EXTRADATA_HEADER)
        )
    });

    if kept_entries.is_empty() {
        if let Some(idx) = existing_sec_idx {
            let has_non_data = matches!(
                &script.sections[idx],
                Section::Unknown(raw) if raw.lines.iter().any(|l| !l.trim().is_empty() && !is_data_line(l))
            );
            if !has_non_data {
                script.sections.remove(idx);
                script.line_endings = None;
            } else if let Section::Unknown(ref mut raw) = script.sections[idx] {
                raw.lines.retain(|l| !is_data_line(l));
                script.line_endings = None;
            }
        }
        return;
    }

    let mut lines = Vec::with_capacity(kept_entries.len());
    for e in kept_entries {
        let enc_key = encode_inline_string(&e.key);
        let enc_val = if e.kind == 'e' {
            encode_inline_string(&e.value)
        } else {
            e.value.clone()
        };
        lines.push(format!("Data: {},{},{}{}", e.id, enc_key, e.kind, enc_val));
    }

    if let Some(idx) = existing_sec_idx
        && let Section::Unknown(ref mut raw) = script.sections[idx]
    {
        let mut preserved_non_data: Vec<String> = raw
            .lines
            .iter()
            .filter(|l| !is_data_line(l))
            .cloned()
            .collect();
        let new_lines = if preserved_non_data.is_empty() {
            lines
        } else {
            preserved_non_data.extend(lines);
            preserved_non_data
        };
        if raw.lines.len() != new_lines.len() {
            script.line_endings = None;
        }
        raw.lines = new_lines;
    } else {
        script.sections.push(Section::Unknown(RawSection {
            header: EXTRADATA_HEADER.to_owned(),
            lines,
        }));
        script.line_endings = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{UndoHistory, parse_ass, serialize_ass};

    #[test]
    fn roundtrips_aegisub_folddata_with_nested_folds_and_other_extradata() {
        let aegisub_sample = "\
[Script Info]
ScriptType: v4.00+
PlayResX: 1920
PlayResY: 1080

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,{=1=10}Outer start
Dialogue: 0,0:00:02.00,0:00:03.00,Default,,0,0,0,,{=3}Inner start
Dialogue: 0,0:00:03.00,0:00:04.00,Default,,0,0,0,,Inner middle
Dialogue: 0,0:00:04.00,0:00:05.00,Default,,0,0,0,,{=4}Inner end
Dialogue: 0,0:00:05.00,0:00:06.00,Default,,0,0,0,,{=2}Outer end
Dialogue: 0,0:00:06.00,0:00:07.00,Default,,0,0,0,,Unfolded line

[Aegisub Extradata]
Data: 1,_aegi_folddata,e0;1;1
Data: 2,_aegi_folddata,e1;1;1
Data: 3,_aegi_folddata,e0;0;2
Data: 4,_aegi_folddata,e1;0;2
Data: 10,custom_plugin,ehello#2Cworld
";
        let mut script = parse_ass(aegisub_sample).value;
        let folds = extract_folds(&script);
        assert_eq!(folds.len(), 2);
        assert_eq!(
            folds[0],
            FoldRange {
                id: 1,
                start: 0,
                end: 4,
                collapsed: true,
            }
        );
        assert_eq!(
            folds[1],
            FoldRange {
                id: 2,
                start: 1,
                end: 3,
                collapsed: false,
            }
        );

        // Toggle fold 1 to expanded and re-serialize; unrelated extradata id=10 must survive.
        let mut updated = folds;
        updated[0].collapsed = false;
        write_folds(&mut script, &updated);
        let serialized = serialize_ass(&script);
        assert!(serialized.contains("[Aegisub Extradata]"));
        assert!(serialized.contains("Data: 10,custom_plugin,ehello#2Cworld"));
        assert!(serialized.contains("_aegi_folddata,e0;0;1"));
        assert!(serialized.contains("_aegi_folddata,e1;0;1"));

        let reparsed = parse_ass(&serialized).value;
        let folds2 = extract_folds(&reparsed);
        assert_eq!(folds2, updated);
        let extras = parse_extradata(&reparsed);
        assert!(
            extras
                .iter()
                .any(|e| e.id == 10 && e.key == "custom_plugin" && e.value == "hello,world")
        );
    }

    #[test]
    fn write_folds_invalidates_stale_mixed_line_endings_and_preserves_primary_ending() {
        let mixed_crlf = "[Script Info]\r\nScriptType: v4.00+\n\r\n[Events]\r\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\r\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Line 1\r\nDialogue: 0,0:00:02.00,0:00:03.00,Default,,0,0,0,,Line 2\r\n";
        let mut script = parse_ass(mixed_crlf).value;
        assert!(script.line_endings.is_some());
        assert_eq!(script.line_ending, crate::model::LineEnding::CrLf);

        write_folds(
            &mut script,
            &[FoldRange {
                id: 1,
                start: 0,
                end: 1,
                collapsed: true,
            }],
        );
        assert!(script.line_endings.is_none());

        let out = serialize_ass(&script);
        assert!(out.contains("[Aegisub Extradata]\r\n"));
        // Every newline must now use the script's primary CRLF ending (no stray bare LF).
        assert!(
            !out.replace("\r\n", "").contains('\n'),
            "serialized output should not contain bare LF after fold write"
        );
    }

    #[test]
    fn fold_id_zero_avoids_collision_and_pipe_is_escaped() {
        assert_eq!(encode_inline_string("a|b"), "a#7Cb");
        assert_eq!(decode_inline_string("a#7Cb"), "a|b");
        assert_eq!(
            split_event_extradata_prefixes("{=1=23}{=4}{=literal}Hello"),
            ("{=1=23}{=4}", "{=literal}Hello")
        );
        assert_eq!(
            split_event_extradata_prefixes("{=1}{=4294967296}Hello"),
            ("{=1}", "{=4294967296}Hello")
        );
        assert_eq!(event_extradata_prefix_len("{=1=23}Hello"), 7);
        assert_eq!(event_extradata_prefix_len("{\\pos(1,2)}Hi"), 0);

        let mut script = ScriptFile::new_default();
        let sec = script.ensure_events_section_mut();
        for i in 0..4 {
            sec.push_event(crate::AssEvent::dialogue(
                crate::AssTime::from_cs(i * 100),
                crate::AssTime::from_cs(i * 100 + 50),
                format!("L{i}"),
            ));
        }
        write_folds(
            &mut script,
            &[
                FoldRange {
                    id: 0,
                    start: 0,
                    end: 3,
                    collapsed: false,
                },
                FoldRange {
                    id: 1,
                    start: 1,
                    end: 2,
                    collapsed: true,
                },
            ],
        );
        let extracted = extract_folds(&script);
        assert_eq!(extracted.len(), 2);
        assert_ne!(extracted[0].id, extracted[1].id);
    }

    #[test]
    fn remapped_folds_for_permutation_preserves_contiguous_and_drops_split_folds() {
        use crate::history::UndoHistory;

        let raw = "\
[Script Info]
ScriptType: v4.00+

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:05.00,0:00:06.00,Default,,0,0,0,,Keep B
Dialogue: 0,0:00:04.00,0:00:05.00,Default,,0,0,0,,Keep A
Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Split Start
Dialogue: 0,0:00:09.00,0:00:10.00,Default,,0,0,0,,Unrelated Middle
Dialogue: 0,0:00:02.00,0:00:03.00,Default,,0,0,0,,Split End
";
        let mut script = parse_ass(raw).value;
        // Fold 1 spans rows 0..=1 (contiguous after sort to 2..=3); Fold 2 spans rows 2..=4 (split after sort).
        write_folds(
            &mut script,
            &[
                FoldRange {
                    id: 1,
                    start: 0,
                    end: 1,
                    collapsed: true,
                },
                FoldRange {
                    id: 2,
                    start: 2,
                    end: 4,
                    collapsed: false,
                },
            ],
        );

        // Sort order by Start: [row 2 (1s), row 4 (2s), row 1 (4s), row 0 (5s), row 3 (9s)]
        let order = vec![2, 4, 1, 0, 3];
        let cmd = wrap_permute_command_preserving_folds(
            &script,
            crate::history::EditCommand::PermuteEvents(order),
        );
        let mut hist = UndoHistory::default();
        hist.execute(&mut script, cmd)
            .expect("apply sort with folds");

        let sorted_folds = extract_folds(&script);
        assert_eq!(
            sorted_folds,
            vec![FoldRange {
                id: 1,
                start: 2,
                end: 3,
                collapsed: true,
            }]
        );
        let texts: Vec<&str> = script.events().map(crate::AssEvent::text).collect();
        assert_eq!(texts[0], "Split Start");
        assert_eq!(texts[1], "Split End");
        assert_eq!(texts[2], "{=1}Keep A");
        assert_eq!(texts[3], "{=2}Keep B");
        assert_eq!(texts[4], "Unrelated Middle");

        // Undo restores exact original folds and row prefixes.
        assert!(hist.undo(&mut script).expect("undo sort with folds"));
        let undone_folds = extract_folds(&script);
        assert_eq!(undone_folds.len(), 2);
        assert_eq!(undone_folds[0].start, 0);
        assert_eq!(undone_folds[0].end, 1);
        assert_eq!(undone_folds[1].start, 2);
        assert_eq!(undone_folds[1].end, 4);
        let orig_texts: Vec<&str> = script.events().map(crate::AssEvent::text).collect();
        assert!(orig_texts[0].ends_with("Keep B"));
        assert!(orig_texts[1].ends_with("Keep A"));
        assert!(orig_texts[2].ends_with("Split Start"));
        assert_eq!(orig_texts[3], "Unrelated Middle");
        assert!(orig_texts[4].ends_with("Split End"));
    }

    #[test]
    fn batch_wrapped_permute_and_padded_extradata_header_preserve_folds() {
        let raw = "[Script Info]\nScriptType: v4.00+\n\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize\nStyle: Default,Arial,20\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:05.00,0:00:06.00,Default,,0,0,0,,{=1}Line B\nDialogue: 0,0:00:04.00,0:00:05.00,Default,,0,0,0,,{=2}Line A\n\n [Aegisub Extradata] \nData: 1,_aegi_folddata,e0;0;1\nData: 2,_aegi_folddata,e1;0;1\n";
        let mut script = parse_ass(raw).value;
        assert!(script_has_extradata_section(&script));

        let batch_cmd =
            crate::history::EditCommand::Batch(vec![crate::history::EditCommand::PermuteEvents(
                vec![1, 0],
            )]);
        let wrapped = wrap_permute_command_preserving_folds(&script, batch_cmd);
        let mut hist = UndoHistory::default();
        hist.execute(&mut script, wrapped)
            .expect("apply batch permute");

        let sorted_folds = extract_folds(&script);
        assert_eq!(sorted_folds.len(), 1);
        assert_eq!(sorted_folds[0].start, 0);
        assert_eq!(sorted_folds[0].end, 1);
        let texts: Vec<&str> = script.events().map(crate::AssEvent::text).collect();
        assert_eq!(texts, vec!["{=1}Line A", "{=2}Line B"]);

        assert!(hist.undo(&mut script).expect("undo batch permute"));
        let undone_folds = extract_folds(&script);
        assert_eq!(undone_folds.len(), 1);
        assert_eq!(undone_folds[0].start, 0);
        assert_eq!(undone_folds[0].end, 1);
    }

    #[test]
    fn opus_33_remapped_folds_preserving_order_rejects_cyclic_and_reversed_fold_permutations() {
        let fold = FoldRange {
            id: 1,
            start: 1,
            end: 3,
            collapsed: true,
        };
        // Cyclic permutation of 1..=3 into slots [4, 2, 3] (buries row 1 header at end) -> dropped.
        assert_eq!(
            remapped_folds_preserving_order(&[fold], &[0, 4, 2, 3, 1]),
            []
        );
        // Reversed fold rows -> dropped.
        assert_eq!(
            remapped_folds_preserving_order(&[fold], &[0, 3, 2, 1, 4]),
            []
        );
        // Contiguous unit-stride translation [0, 4, 1, 2, 3] -> remapped cleanly to 2..=4.
        assert_eq!(
            remapped_folds_preserving_order(&[fold], &[0, 4, 1, 2, 3]),
            vec![FoldRange {
                id: 1,
                start: 2,
                end: 4,
                collapsed: true,
            }]
        );
    }
}
