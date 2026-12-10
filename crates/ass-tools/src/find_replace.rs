//! Find & Replace tool matching Aegisub 3.5.1 `Edit -> Find and Replace` semantics.
//!
//! Reference behaviour (Aegisub 3.5.1 manual — Find and Replace):
//! - Searches `Text`, `Style`, `Actor` (`Name`), or `Effect`.
//! - Supports plain text or regular expressions, case-sensitive or case-insensitive.
//! - `skip_tags`: when searching `Text`, ignores `{...}` override blocks, `\N`/`\n`/`\h`,
//!   and `\p>0` drawing commands, replacing only inside plain dialogue spans.
//! - Returns a single `EditCommand::Batch` so Replace All is undoable in one step.

use crate::{ToolsError, skip_override_block_tracking_drawing};
use ass_core::{AssEvent, EditCommand, EventEntry, EventKind, ScriptFile};
use regex::RegexBuilder;
use std::borrow::Cow;
use std::collections::BTreeSet;
use std::ops::Bound;

/// Event field targeted by Find & Replace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchField {
    Text,
    Style,
    Actor,
    Effect,
}

/// Scope of lines scanned by Find & Replace.
#[derive(Debug, Clone, Copy)]
pub enum SearchScope<'a> {
    All,
    Selected(&'a BTreeSet<usize>),
}

/// Configuration for [`find_and_replace`].
#[derive(Debug, Clone, Copy)]
pub struct FindReplaceOptions<'a> {
    pub query: &'a str,
    pub replacement: &'a str,
    pub field: SearchField,
    pub case_sensitive: bool,
    pub use_regex: bool,
    pub skip_tags: bool,
    pub scope: SearchScope<'a>,
}

/// Active matcher for a single [`find_and_replace`] invocation.
enum SearchMatcher<'a> {
    /// Plain case-sensitive substring match.
    Exact(&'a str),
    /// Plain ASCII case-insensitive match with optional lazy Unicode regex fallback
    /// when a non-ASCII line could match ASCII `k`/`s` via Unicode case folding (`\u{212A}`/`\u{017F}`).
    AsciiIcase {
        lower: Vec<u8>,
        has_unicode_fold: bool,
        fallback_regex: Option<regex::Regex>,
        query: &'a str,
    },
    /// Compiled regex (used for `use_regex == true` or non-ASCII case-insensitive plain queries).
    Regex {
        re: regex::Regex,
        expand_captures: bool,
    },
}

impl<'a> SearchMatcher<'a> {
    fn new(opts: FindReplaceOptions<'a>) -> Result<Self, ToolsError> {
        if opts.use_regex {
            let re = RegexBuilder::new(opts.query)
                .case_insensitive(!opts.case_sensitive)
                .build()?;
            return Ok(Self::Regex {
                re,
                expand_captures: true,
            });
        }
        if opts.case_sensitive {
            return Ok(Self::Exact(opts.query));
        }
        if opts.query.is_ascii() {
            let lower: Vec<u8> = opts.query.bytes().map(|b| b.to_ascii_lowercase()).collect();
            let has_unicode_fold = lower.iter().any(|&b| b == b'k' || b == b's');
            return Ok(Self::AsciiIcase {
                lower,
                has_unicode_fold,
                fallback_regex: None,
                query: opts.query,
            });
        }
        let pattern = regex::escape(opts.query);
        let re = RegexBuilder::new(&pattern).case_insensitive(true).build()?;
        Ok(Self::Regex {
            re,
            expand_captures: false,
        })
    }

    /// Cheap whole-line pre-filter before scanning override blocks.
    #[inline]
    fn may_match_line(&mut self, text: &str) -> Result<bool, ToolsError> {
        match self {
            Self::Exact(q) => Ok(find_exact_bytes(text.as_bytes(), q.as_bytes()).is_some()),
            Self::AsciiIcase {
                lower,
                has_unicode_fold,
                fallback_regex,
                query,
            } => {
                if !*has_unicode_fold || text.is_ascii() {
                    Ok(find_ascii_icase(text.as_bytes(), lower).is_some())
                } else {
                    if find_ascii_icase(text.as_bytes(), lower).is_some() {
                        return Ok(true);
                    }
                    let re = ensure_fallback_regex(fallback_regex, query)?;
                    Ok(re.is_match(text))
                }
            }
            Self::Regex { re, .. } => Ok(re.is_match(text)),
        }
    }
}

fn ensure_fallback_regex<'r>(
    slot: &'r mut Option<regex::Regex>,
    query: &str,
) -> Result<&'r regex::Regex, ToolsError> {
    if slot.is_none() {
        let pattern = regex::escape(query);
        let re = RegexBuilder::new(&pattern).case_insensitive(true).build()?;
        *slot = Some(re);
    }
    Ok(slot.as_ref().unwrap_or_else(|| unreachable!()))
}

#[inline]
fn find_exact_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    let nlen = needle.len();
    if nlen == 0 || nlen > haystack.len() {
        return None;
    }
    let first = needle[0];
    let last = needle[nlen - 1];
    let end = haystack.len() - nlen;
    let scan = &haystack[..=end];
    let (chunks, _) = scan.as_chunks::<8>();
    let mut i = 0usize;
    for &chunk in chunks {
        let w = u64::from_ne_bytes(chunk);
        if crate::swar_has_byte(w, first) {
            for j in 0..8 {
                let pos = i + j;
                if haystack[pos] == first
                    && haystack[pos + nlen - 1] == last
                    && (nlen <= 2 || haystack[pos + 1..pos + nlen - 1] == needle[1..nlen - 1])
                {
                    return Some(pos);
                }
            }
        }
        i += 8;
    }
    while i <= end {
        if haystack[i] == first
            && haystack[i + nlen - 1] == last
            && (nlen <= 2 || haystack[i + 1..i + nlen - 1] == needle[1..nlen - 1])
        {
            return Some(i);
        }
        i += 1;
    }
    None
}

#[inline]
fn find_ascii_icase(haystack: &[u8], needle_lower: &[u8]) -> Option<usize> {
    let nlen = needle_lower.len();
    if nlen == 0 || nlen > haystack.len() {
        return None;
    }
    let first = needle_lower[0];
    let is_alpha = first.is_ascii_lowercase();
    let end = haystack.len() - nlen;
    let scan = &haystack[..=end];
    let (chunks, _) = scan.as_chunks::<8>();
    let mut i = 0usize;
    for &chunk in chunks {
        let w = u64::from_ne_bytes(chunk);
        let folded = if is_alpha {
            w | 0x2020_2020_2020_2020
        } else {
            w
        };
        if crate::swar_has_byte(folded, first) {
            for j in 0..8 {
                let pos = i + j;
                let b = haystack[pos];
                let b_match = if is_alpha {
                    (b | 0x20) == first
                } else {
                    b == first
                };
                if b_match && haystack[pos + 1..pos + nlen].eq_ignore_ascii_case(&needle_lower[1..])
                {
                    return Some(pos);
                }
            }
        }
        i += 8;
    }
    while i <= end {
        let b = haystack[i];
        let b_match = if is_alpha {
            (b | 0x20) == first
        } else {
            b == first
        };
        if b_match && haystack[i + 1..i + nlen].eq_ignore_ascii_case(&needle_lower[1..]) {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// Translates Perl-style `\1`..`\9` backreferences (and `\\1`..`\\9` literal escapes) into
/// `regex::Captures::expand` syntax (`${1}`..`${9}`). Zero-alloc when `replacement` contains no `\`.
fn normalize_perl_replacement(replacement: &str) -> Cow<'_, str> {
    let bytes = replacement.as_bytes();
    if !bytes.contains(&b'\\') {
        return Cow::Borrowed(replacement);
    }
    let mut needs_edit = false;
    let mut scan = 0usize;
    while scan < bytes.len() {
        if bytes[scan] == b'\\'
            && scan + 1 < bytes.len()
            && (matches!(bytes[scan + 1], b'1'..=b'9') || bytes[scan + 1] == b'\\')
        {
            needs_edit = true;
            break;
        }
        scan += 1;
    }
    if !needs_edit {
        return Cow::Borrowed(replacement);
    }

    let mut out = String::with_capacity(replacement.len() + 16);
    let mut chunk_start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            let next = bytes[i + 1];
            if matches!(next, b'1'..=b'9') {
                out.push_str(&replacement[chunk_start..i]);
                out.push_str("${");
                out.push(char::from(next));
                out.push('}');
                i += 2;
                chunk_start = i;
                continue;
            } else if next == b'\\' {
                out.push_str(&replacement[chunk_start..i]);
                out.push('\\');
                i += 2;
                chunk_start = i;
                continue;
            }
        }
        i += 1;
    }
    out.push_str(&replacement[chunk_start..]);
    Cow::Owned(out)
}

/// Runs Find & Replace across `script` and returns `(EditCommand::Batch, replacement_count)`.
///
/// # Errors
/// Returns [`ToolsError`] if the search regex is invalid.
pub fn find_and_replace(
    script: &ScriptFile,
    opts: FindReplaceOptions<'_>,
) -> Result<(EditCommand, usize), ToolsError> {
    find_and_replace_filtering(script, opts, false)
}

/// Runs Find & Replace across `script`, optionally skipping `Comment` lines, and returns
/// `(EditCommand::Batch, replacement_count)`.
///
/// # Errors
/// Returns [`ToolsError`] if the search regex is invalid.
pub fn find_and_replace_filtering(
    script: &ScriptFile,
    opts: FindReplaceOptions<'_>,
    skip_comments: bool,
) -> Result<(EditCommand, usize), ToolsError> {
    if opts.query.is_empty() {
        return Ok((EditCommand::Batch(Vec::new()), 0));
    }

    let Some(events_sec) = script.events_section() else {
        return Ok((EditCommand::Batch(Vec::new()), 0));
    };

    let mut matcher = SearchMatcher::new(opts)?;
    let expanded_repl = if opts.use_regex {
        normalize_perl_replacement(opts.replacement)
    } else {
        Cow::Borrowed(opts.replacement)
    };
    let effective_opts = FindReplaceOptions {
        replacement: expanded_repl.as_ref(),
        ..opts
    };
    let mut cmds = Vec::with_capacity(match opts.scope {
        SearchScope::Selected(sel) => sel.len().min(256),
        SearchScope::All => events_sec.event_count(),
    });
    let mut total_replacements = 0usize;

    match effective_opts.scope {
        SearchScope::Selected(sel) => {
            for &idx in sel {
                let Some(ev) = events_sec.get_event(idx) else {
                    continue;
                };
                if skip_comments && ev.kind() == EventKind::Comment {
                    continue;
                }
                process_event(
                    idx,
                    ev,
                    effective_opts,
                    &mut matcher,
                    &mut cmds,
                    &mut total_replacements,
                )?;
            }
        }
        SearchScope::All => {
            let entries = events_sec.entries();
            if entries.len() == events_sec.event_count() {
                for (idx, entry) in entries.iter().enumerate() {
                    if let EventEntry::Event(ev) = entry {
                        if skip_comments && ev.kind() == EventKind::Comment {
                            continue;
                        }
                        process_event(
                            idx,
                            ev,
                            effective_opts,
                            &mut matcher,
                            &mut cmds,
                            &mut total_replacements,
                        )?;
                    }
                }
            } else {
                for (idx, ev) in events_sec.events().enumerate() {
                    if skip_comments && ev.kind() == EventKind::Comment {
                        continue;
                    }
                    process_event(
                        idx,
                        ev,
                        effective_opts,
                        &mut matcher,
                        &mut cmds,
                        &mut total_replacements,
                    )?;
                }
            }
        }
    }

    Ok((EditCommand::Batch(cmds), total_replacements))
}

#[inline]
fn process_event(
    idx: usize,
    ev: &AssEvent,
    opts: FindReplaceOptions<'_>,
    matcher: &mut SearchMatcher<'_>,
    cmds: &mut Vec<EditCommand>,
    total_replacements: &mut usize,
) -> Result<(), ToolsError> {
    let current_val = match opts.field {
        SearchField::Text => ev.text(),
        SearchField::Style => ev.style(),
        SearchField::Actor => ev.name(),
        SearchField::Effect => ev.effect(),
    };

    let prefix_len = if opts.field == SearchField::Text && current_val.as_bytes().starts_with(b"{=")
    {
        ass_core::extradata::event_extradata_prefix_len(current_val)
    } else {
        0
    };
    let target_slice = &current_val[prefix_len..];

    let Some((replaced_body, count)) = (if opts.field == SearchField::Text && opts.skip_tags {
        replace_skipping_tags(target_slice, opts.replacement, matcher)?
    } else {
        replace_segment(target_slice, opts.replacement, matcher)?
    }) else {
        return Ok(());
    };

    if count == 0 || (opts.query == opts.replacement && replaced_body == target_slice) {
        return Ok(());
    }
    *total_replacements += count;

    let replaced = if prefix_len > 0 {
        let mut full = String::with_capacity(prefix_len + replaced_body.len());
        full.push_str(&current_val[..prefix_len]);
        full.push_str(&replaced_body);
        full
    } else {
        replaced_body
    };

    if opts.field == SearchField::Text {
        cmds.push(EditCommand::ModifyEventText {
            index: idx,
            before: current_val.to_owned(),
            after: replaced,
        });
    } else {
        let mut after = ev.clone();
        match opts.field {
            SearchField::Style => after.set_style(replaced),
            SearchField::Actor => after.set_name(replaced),
            SearchField::Effect => after.set_effect(replaced),
            SearchField::Text => unreachable!(),
        }
        cmds.push(EditCommand::ModifyEvent {
            index: idx,
            before: Box::new(ev.clone()),
            after: Box::new(after),
        });
    }
    Ok(())
}

/// Finds the next event index matching `opts` starting after `after_index` (wrapping around to
/// `0..=after_index`) without cloning events or allocating replacement strings/commands.
///
/// # Errors
/// Returns [`ToolsError`] if the search regex is invalid.
pub fn find_next_matching_event(
    script: &ScriptFile,
    opts: FindReplaceOptions<'_>,
    after_index: Option<usize>,
    skip_comments: bool,
) -> Result<Option<usize>, ToolsError> {
    if opts.query.is_empty() {
        return Ok(None);
    }
    let Some(events_sec) = script.events_section() else {
        return Ok(None);
    };
    let mut matcher = SearchMatcher::new(opts)?;

    match opts.scope {
        SearchScope::Selected(sel) => {
            if let Some(cur) = after_index {
                for &idx in sel.range((Bound::Excluded(cur), Bound::Unbounded)) {
                    if let Some(ev) = events_sec.get_event(idx)
                        && (!skip_comments || ev.kind() != EventKind::Comment)
                        && event_has_match(ev, opts.field, opts.skip_tags, &mut matcher)?
                    {
                        return Ok(Some(idx));
                    }
                }
                for &idx in sel.range(..=cur) {
                    if let Some(ev) = events_sec.get_event(idx)
                        && (!skip_comments || ev.kind() != EventKind::Comment)
                        && event_has_match(ev, opts.field, opts.skip_tags, &mut matcher)?
                    {
                        return Ok(Some(idx));
                    }
                }
            } else {
                for &idx in sel {
                    if let Some(ev) = events_sec.get_event(idx)
                        && (!skip_comments || ev.kind() != EventKind::Comment)
                        && event_has_match(ev, opts.field, opts.skip_tags, &mut matcher)?
                    {
                        return Ok(Some(idx));
                    }
                }
            }
        }
        SearchScope::All => {
            let count = events_sec.event_count();
            if count == 0 {
                return Ok(None);
            }
            let entries = events_sec.entries();
            let dense = entries.len() == count;
            let start = after_index.map_or(0, |cur| if cur + 1 < count { cur + 1 } else { 0 });

            let check_idx =
                |idx: usize, matcher: &mut SearchMatcher<'_>| -> Result<bool, ToolsError> {
                    let ev = if dense {
                        let Some(EventEntry::Event(ev)) = entries.get(idx) else {
                            return Ok(false);
                        };
                        ev
                    } else {
                        let Some(ev) = events_sec.get_event(idx) else {
                            return Ok(false);
                        };
                        ev
                    };
                    if skip_comments && ev.kind() == EventKind::Comment {
                        return Ok(false);
                    }
                    event_has_match(ev, opts.field, opts.skip_tags, matcher)
                };

            for idx in start..count {
                if check_idx(idx, &mut matcher)? {
                    return Ok(Some(idx));
                }
            }
            for idx in 0..start {
                if check_idx(idx, &mut matcher)? {
                    return Ok(Some(idx));
                }
            }
        }
    }

    Ok(None)
}

#[inline]
fn event_has_match(
    ev: &AssEvent,
    field: SearchField,
    skip_tags: bool,
    matcher: &mut SearchMatcher<'_>,
) -> Result<bool, ToolsError> {
    let val = match field {
        SearchField::Text => ev.text(),
        SearchField::Style => ev.style(),
        SearchField::Actor => ev.name(),
        SearchField::Effect => ev.effect(),
    };
    let slice = if field == SearchField::Text && val.as_bytes().starts_with(b"{=") {
        let plen = ass_core::extradata::event_extradata_prefix_len(val);
        &val[plen..]
    } else {
        val
    };
    if field == SearchField::Text && skip_tags {
        line_has_match_skipping_tags(slice, matcher)
    } else {
        matcher.may_match_line(slice)
    }
}

fn line_has_match_skipping_tags(
    text: &str,
    matcher: &mut SearchMatcher<'_>,
) -> Result<bool, ToolsError> {
    if !matches!(matcher, SearchMatcher::Regex { .. }) && !matcher.may_match_line(text)? {
        return Ok(false);
    }
    let bytes = text.as_bytes();
    if !crate::contains_either_byte_swar(bytes, b'{', b'\\') {
        return matcher.may_match_line(text);
    }
    let len = bytes.len();
    let mut drawing_level = 0u32;
    let mut i = 0usize;
    while i < len {
        if bytes[i] == b'{' {
            i = skip_override_block_tracking_drawing(text, bytes, i, &mut drawing_level);
        } else {
            let next_brace = text[i..].find('{').map_or(len, |rel| i + rel);
            if drawing_level == 0 {
                let span = &text[i..next_brace];
                if span.as_bytes().contains(&b'\\') {
                    let mut seg_start = i;
                    let mut j = i;
                    while j < next_brace {
                        if bytes[j] == b'\\'
                            && j + 1 < next_brace
                            && matches!(bytes[j + 1], b'N' | b'n' | b'h')
                        {
                            if j > seg_start && matcher.may_match_line(&text[seg_start..j])? {
                                return Ok(true);
                            }
                            j += 2;
                            seg_start = j;
                        } else {
                            j += 1;
                        }
                    }
                    if next_brace > seg_start
                        && matcher.may_match_line(&text[seg_start..next_brace])?
                    {
                        return Ok(true);
                    }
                } else if matcher.may_match_line(span)? {
                    return Ok(true);
                }
            }
            i = next_brace;
        }
    }
    Ok(false)
}

#[allow(clippy::too_many_lines)]
fn replace_skipping_tags(
    text: &str,
    replacement: &str,
    matcher: &mut SearchMatcher<'_>,
) -> Result<Option<(String, usize)>, ToolsError> {
    // Fast single-pass path for literal queries: find first match once, and if the line has no
    // `{` or `\`, replace directly without scanning override blocks or re-searching.
    match matcher {
        SearchMatcher::Exact(query) => {
            let qbytes = query.as_bytes();
            let bytes = text.as_bytes();
            let Some(first_pos) = find_exact_bytes(bytes, qbytes) else {
                return Ok(None);
            };
            if !crate::contains_either_byte_swar(bytes, b'{', b'\\') {
                let mut out = String::with_capacity(text.len() + 16);
                out.push_str(&text[..first_pos]);
                out.push_str(replacement);
                let mut last = first_pos + qbytes.len();
                let mut count = 1usize;
                while bytes.len() - last >= qbytes.len() {
                    let Some(rel) = find_exact_bytes(&bytes[last..], qbytes) else {
                        break;
                    };
                    let pos = last + rel;
                    out.push_str(&text[last..pos]);
                    out.push_str(replacement);
                    last = pos + qbytes.len();
                    count += 1;
                }
                out.push_str(&text[last..]);
                return Ok(Some((out, count)));
            }
        }
        SearchMatcher::AsciiIcase {
            lower,
            has_unicode_fold,
            ..
        } if !*has_unicode_fold || text.is_ascii() => {
            let bytes = text.as_bytes();
            let Some(first_pos) = find_ascii_icase(bytes, lower) else {
                return Ok(None);
            };
            if !crate::contains_either_byte_swar(bytes, b'{', b'\\') {
                let mut out = String::with_capacity(text.len() + 16);
                out.push_str(&text[..first_pos]);
                out.push_str(replacement);
                let mut last = first_pos + lower.len();
                let mut count = 1usize;
                while let Some(rel) = find_ascii_icase(&bytes[last..], lower) {
                    let pos = last + rel;
                    out.push_str(&text[last..pos]);
                    out.push_str(replacement);
                    last = pos + lower.len();
                    count += 1;
                }
                out.push_str(&text[last..]);
                return Ok(Some((out, count)));
            }
        }
        SearchMatcher::Regex {
            expand_captures: true,
            ..
        } => {}
        _ => {
            if !matcher.may_match_line(text)? {
                return Ok(None);
            }
        }
    }

    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut out = String::new();
    let mut total = 0usize;
    let mut drawing_level = 0u32;
    let mut copied_until = 0usize;
    let mut i = 0usize;

    while i < len {
        if bytes[i] == b'{' {
            i = skip_override_block_tracking_drawing(text, bytes, i, &mut drawing_level);
        } else {
            let next_brace = text[i..].find('{').map_or(len, |rel| i + rel);
            if drawing_level == 0 {
                // Split plain text around `\N`, `\n`, `\h` escapes so they are skipped like tags.
                let span_bytes = &bytes[i..next_brace];
                if span_bytes.contains(&b'\\') {
                    let mut seg_start = i;
                    let mut j = i;
                    while j < next_brace {
                        if bytes[j] == b'\\'
                            && j + 1 < next_brace
                            && matches!(bytes[j + 1], b'N' | b'n' | b'h')
                        {
                            if j > seg_start {
                                apply_plain_replace(
                                    text,
                                    seg_start,
                                    &text[seg_start..j],
                                    replacement,
                                    matcher,
                                    &mut out,
                                    &mut copied_until,
                                    &mut total,
                                )?;
                            }
                            j += 2;
                            seg_start = j;
                        } else {
                            j += 1;
                        }
                    }
                    if next_brace > seg_start {
                        apply_plain_replace(
                            text,
                            seg_start,
                            &text[seg_start..next_brace],
                            replacement,
                            matcher,
                            &mut out,
                            &mut copied_until,
                            &mut total,
                        )?;
                    }
                } else {
                    apply_plain_replace(
                        text,
                        i,
                        &text[i..next_brace],
                        replacement,
                        matcher,
                        &mut out,
                        &mut copied_until,
                        &mut total,
                    )?;
                }
            }
            i = next_brace;
        }
    }

    if total == 0 {
        Ok(None)
    } else {
        out.push_str(&text[copied_until..]);
        Ok(Some((out, total)))
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_plain_replace(
    full_text: &str,
    plain_start: usize,
    plain: &str,
    replacement: &str,
    matcher: &mut SearchMatcher<'_>,
    out: &mut String,
    copied_until: &mut usize,
    total: &mut usize,
) -> Result<(), ToolsError> {
    match matcher {
        SearchMatcher::Exact(query) => {
            let qbytes = query.as_bytes();
            let bytes = plain.as_bytes();
            let Some(first) = find_exact_bytes(bytes, qbytes) else {
                return Ok(());
            };
            if out.capacity() == 0 {
                out.reserve(full_text.len() + 16);
            }
            out.push_str(&full_text[*copied_until..plain_start]);
            let qlen = qbytes.len();
            out.push_str(&plain[..first]);
            out.push_str(replacement);
            *total += 1;
            let mut last = first + qlen;
            while bytes.len() - last >= qlen {
                let Some(rel) = find_exact_bytes(&bytes[last..], qbytes) else {
                    break;
                };
                let start = last + rel;
                out.push_str(&plain[last..start]);
                out.push_str(replacement);
                last = start + qlen;
                *total += 1;
            }
            out.push_str(&plain[last..]);
            *copied_until = plain_start + plain.len();
        }
        SearchMatcher::AsciiIcase {
            lower,
            has_unicode_fold,
            fallback_regex,
            query,
        } => {
            if !*has_unicode_fold || plain.is_ascii() {
                let bytes = plain.as_bytes();
                let Some(first_rel) = find_ascii_icase(bytes, lower) else {
                    return Ok(());
                };
                if out.capacity() == 0 {
                    out.reserve(full_text.len() + 16);
                }
                out.push_str(&full_text[*copied_until..plain_start]);
                let mut last = 0usize;
                let mut pos = first_rel;
                loop {
                    out.push_str(&plain[last..pos]);
                    out.push_str(replacement);
                    last = pos + lower.len();
                    *total += 1;
                    match find_ascii_icase(&bytes[last..], lower) {
                        Some(rel) => pos = last + rel,
                        None => break,
                    }
                }
                out.push_str(&plain[last..]);
                *copied_until = plain_start + plain.len();
            } else {
                let re = ensure_fallback_regex(fallback_regex, query)?;
                apply_regex_replace(
                    full_text,
                    plain_start,
                    plain,
                    replacement,
                    re,
                    false,
                    out,
                    copied_until,
                    total,
                );
            }
        }
        SearchMatcher::Regex {
            re,
            expand_captures,
        } => {
            apply_regex_replace(
                full_text,
                plain_start,
                plain,
                replacement,
                re,
                *expand_captures,
                out,
                copied_until,
                total,
            );
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn apply_regex_replace(
    full_text: &str,
    plain_start: usize,
    plain: &str,
    replacement: &str,
    re: &regex::Regex,
    expand_captures: bool,
    out: &mut String,
    copied_until: &mut usize,
    total: &mut usize,
) {
    let mut iter = re.captures_iter(plain).peekable();
    if iter.peek().is_none() {
        return;
    }
    if out.capacity() == 0 {
        out.reserve(full_text.len() + 16);
    }
    out.push_str(&full_text[*copied_until..plain_start]);
    let mut last = 0usize;
    for caps in iter {
        let Some(m) = caps.get(0) else { continue };
        out.push_str(&plain[last..m.start()]);
        if expand_captures {
            caps.expand(replacement, out);
        } else {
            out.push_str(replacement);
        }
        last = m.end();
        *total += 1;
    }
    out.push_str(&plain[last..]);
    *copied_until = plain_start + plain.len();
}

fn replace_segment(
    input: &str,
    replacement: &str,
    matcher: &mut SearchMatcher<'_>,
) -> Result<Option<(String, usize)>, ToolsError> {
    match matcher {
        SearchMatcher::Exact(query) => {
            let qbytes = query.as_bytes();
            let bytes = input.as_bytes();
            let Some(first) = find_exact_bytes(bytes, qbytes) else {
                return Ok(None);
            };
            let qlen = qbytes.len();
            let rest_start = first + qlen;
            if let Some(rel) = find_exact_bytes(&bytes[rest_start..], qbytes) {
                let second = rest_start + rel;
                let extra = replacement.len().saturating_sub(qlen).saturating_mul(2);
                let mut out = String::with_capacity(input.len() + extra);
                out.push_str(&input[..first]);
                out.push_str(replacement);
                out.push_str(&input[rest_start..second]);
                out.push_str(replacement);
                let mut count = 2usize;
                let mut last = second + qlen;
                while bytes.len() - last >= qlen {
                    let Some(rel2) = find_exact_bytes(&bytes[last..], qbytes) else {
                        break;
                    };
                    let start = last + rel2;
                    out.push_str(&input[last..start]);
                    out.push_str(replacement);
                    last = start + qlen;
                    count += 1;
                }
                out.push_str(&input[last..]);
                Ok(Some((out, count)))
            } else {
                let out_len = input.len() - qlen + replacement.len();
                let mut out = String::with_capacity(out_len);
                out.push_str(&input[..first]);
                out.push_str(replacement);
                out.push_str(&input[rest_start..]);
                Ok(Some((out, 1)))
            }
        }
        SearchMatcher::AsciiIcase {
            lower,
            has_unicode_fold,
            fallback_regex,
            query,
        } => {
            if !*has_unicode_fold || input.is_ascii() {
                let bytes = input.as_bytes();
                let Some(first_rel) = find_ascii_icase(bytes, lower) else {
                    return Ok(None);
                };
                let mut out = String::with_capacity(input.len() + 16);
                let mut last = 0usize;
                let mut pos = first_rel;
                let mut count = 0usize;
                loop {
                    out.push_str(&input[last..pos]);
                    out.push_str(replacement);
                    last = pos + lower.len();
                    count += 1;
                    match find_ascii_icase(&bytes[last..], lower) {
                        Some(rel) => pos = last + rel,
                        None => break,
                    }
                }
                out.push_str(&input[last..]);
                Ok(Some((out, count)))
            } else {
                let re = ensure_fallback_regex(fallback_regex, query)?;
                Ok(replace_segment_regex(input, replacement, re, false))
            }
        }
        SearchMatcher::Regex {
            re,
            expand_captures,
        } => Ok(replace_segment_regex(
            input,
            replacement,
            re,
            *expand_captures,
        )),
    }
}

fn replace_segment_regex(
    input: &str,
    replacement: &str,
    re: &regex::Regex,
    expand_captures: bool,
) -> Option<(String, usize)> {
    let mut iter = re.captures_iter(input).peekable();
    iter.peek()?;
    let mut out = String::with_capacity(input.len() + 16);
    let mut last = 0usize;
    let mut count = 0usize;
    for caps in iter {
        let Some(m) = caps.get(0) else { continue };
        out.push_str(&input[last..m.start()]);
        if expand_captures {
            caps.expand(replacement, &mut out);
        } else {
            out.push_str(replacement);
        }
        last = m.end();
        count += 1;
    }
    out.push_str(&input[last..]);
    Some((out, count))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ass_core::{AssEvent, AssTime, EventEntry, UndoHistory};

    #[test]
    fn skip_tags_preserves_override_blocks_and_is_undoable_in_one_step() {
        let mut script = ScriptFile::new_default();
        script.ensure_events_section_mut().set_entries(vec![
            EventEntry::Event(AssEvent::dialogue(
                AssTime::ZERO,
                AssTime::from_cs(200),
                r"{\fnArial\c&H00FF00&}Arial text and arial",
            )),
            EventEntry::Event(AssEvent::dialogue(
                AssTime::from_cs(200),
                AssTime::from_cs(400),
                r"{\p1}m 0 0 l 10 10{\p0}Arial",
            )),
        ]);

        let (cmd, count) = find_and_replace(
            &script,
            FindReplaceOptions {
                query: "arial",
                replacement: "Segoe",
                field: SearchField::Text,
                case_sensitive: false,
                use_regex: false,
                skip_tags: true,
                scope: SearchScope::All,
            },
        )
        .expect("replace");
        assert_eq!(count, 3);

        let mut history = UndoHistory::default();
        history.execute(&mut script, cmd).expect("exec");
        let evs: Vec<&AssEvent> = script.events().collect();
        assert_eq!(evs[0].text(), r"{\fnArial\c&H00FF00&}Segoe text and Segoe");
        assert_eq!(evs[1].text(), r"{\p1}m 0 0 l 10 10{\p0}Segoe");

        // Single undo reverts both lines.
        history.undo(&mut script).expect("undo");
        assert_eq!(
            script.events().next().unwrap().text(),
            r"{\fnArial\c&H00FF00&}Arial text and arial"
        );
    }

    #[test]
    fn regex_capture_replacement_works_on_selection() {
        let mut script = ScriptFile::new_default();
        script.ensure_events_section_mut().set_entries(vec![
            EventEntry::Event(AssEvent::dialogue(
                AssTime::ZERO,
                AssTime::from_cs(100),
                "Ep 01",
            )),
            EventEntry::Event(AssEvent::dialogue(
                AssTime::from_cs(100),
                AssTime::from_cs(200),
                "Ep 02",
            )),
        ]);
        let sel = BTreeSet::from([1usize]);
        let (cmd, count) = find_and_replace(
            &script,
            FindReplaceOptions {
                query: r"Ep (\d+)",
                replacement: "Episode #$1",
                field: SearchField::Text,
                case_sensitive: true,
                use_regex: true,
                skip_tags: false,
                scope: SearchScope::Selected(&sel),
            },
        )
        .expect("regex replace");
        assert_eq!(count, 1);
        cmd.apply(&mut script).expect("apply");
        let evs: Vec<&AssEvent> = script.events().collect();
        assert_eq!(evs[0].text(), "Ep 01");
        assert_eq!(evs[1].text(), "Episode #02");
    }

    #[test]
    fn ascii_icase_fast_path_and_unicode_case_folding_match_with_and_without_skip_tags() {
        let mut script = ScriptFile::new_default();
        script.ensure_events_section_mut().set_entries(vec![
            EventEntry::Event(AssEvent::dialogue(
                AssTime::ZERO,
                AssTime::from_cs(100),
                r"{\fnHello}HELLO\Nhello\hHeLLo",
            )),
            EventEntry::Event(AssEvent::dialogue(
                AssTime::from_cs(100),
                AssTime::from_cs(200),
                r"{\i1}TIẾNG Việt và tiếng việt",
            )),
            EventEntry::Event(AssEvent::dialogue(
                AssTime::from_cs(200),
                AssTime::from_cs(300),
                "Temp 300\u{212A} and 300k",
            )),
        ]);

        // 1. ASCII case-insensitive fast path with skip_tags preserves `\fnHello` and `\N`/`\h`.
        let (cmd1, count1) = find_and_replace(
            &script,
            FindReplaceOptions {
                query: "hello",
                replacement: "hi",
                field: SearchField::Text,
                case_sensitive: false,
                use_regex: false,
                skip_tags: true,
                scope: SearchScope::All,
            },
        )
        .expect("ascii icase");
        assert_eq!(count1, 3);
        cmd1.apply(&mut script).expect("apply1");
        assert_eq!(
            script.events().next().unwrap().text(),
            r"{\fnHello}hi\Nhi\hhi"
        );

        // 2. Non-ASCII Unicode case-insensitive search (Vietnamese diacritics) still matches.
        let (cmd2, count2) = find_and_replace(
            &script,
            FindReplaceOptions {
                query: "Tiếng",
                replacement: "Ngôn ngữ",
                field: SearchField::Text,
                case_sensitive: false,
                use_regex: false,
                skip_tags: true,
                scope: SearchScope::All,
            },
        )
        .expect("unicode icase");
        assert_eq!(count2, 2);
        cmd2.apply(&mut script).expect("apply2");
        assert_eq!(
            script.events().nth(1).unwrap().text(),
            r"{\i1}Ngôn ngữ Việt và Ngôn ngữ việt"
        );

        // 3. ASCII 'k' on non-ASCII line falls back to Unicode regex so Kelvin U+212A matches too.
        let (cmd3, count3) = find_and_replace(
            &script,
            FindReplaceOptions {
                query: "300k",
                replacement: "27C",
                field: SearchField::Text,
                case_sensitive: false,
                use_regex: false,
                skip_tags: false,
                scope: SearchScope::All,
            },
        )
        .expect("kelvin icase");
        assert_eq!(count3, 2);
        cmd3.apply(&mut script).expect("apply3");
        assert_eq!(script.events().nth(2).unwrap().text(), "Temp 27C and 27C");
    }

    #[test]
    fn anchored_regex_matches_plain_span_when_skip_tags_is_enabled() {
        let mut script = ass_core::parse_ass(
            "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,{\\i1}Hello{\\i0}\n",
        )
        .value;
        let (cmd, count) = find_and_replace(
            &script,
            FindReplaceOptions {
                query: "^Hello$",
                replacement: "World",
                field: SearchField::Text,
                case_sensitive: true,
                use_regex: true,
                skip_tags: true,
                scope: SearchScope::All,
            },
        )
        .expect("anchored regex");
        assert_eq!(count, 1);
        cmd.apply(&mut script).expect("apply");
        assert_eq!(script.events().next().unwrap().text(), r"{\i1}World{\i0}");
    }

    #[test]
    fn bare_p_resets_drawing_mode_and_pos_pbo_do_not_trigger_drawing_skip() {
        let mut script = ScriptFile::new_default();
        script.ensure_events_section_mut().set_entries(vec![
            EventEntry::Event(AssEvent::dialogue(
                AssTime::ZERO,
                AssTime::from_cs(100),
                r"{\p1}m 0 0 l 10 10{\p}foo",
            )),
            EventEntry::Event(AssEvent::dialogue(
                AssTime::from_cs(100),
                AssTime::from_cs(200),
                r"{\pos(10,20)\pbo5}foo",
            )),
        ]);

        let (cmd, count) = find_and_replace(
            &script,
            FindReplaceOptions {
                query: "foo",
                replacement: "bar",
                field: SearchField::Text,
                case_sensitive: true,
                use_regex: false,
                skip_tags: true,
                scope: SearchScope::All,
            },
        )
        .expect("replace");
        assert_eq!(count, 2);
        cmd.apply(&mut script).expect("apply");
        let evs: Vec<&AssEvent> = script.events().collect();
        assert_eq!(evs[0].text(), r"{\p1}m 0 0 l 10 10{\p}bar");
        assert_eq!(evs[1].text(), r"{\pos(10,20)\pbo5}bar");
    }

    #[test]
    fn perl_backslash_capture_groups_and_skip_comments_work_with_skip_tags() {
        let mut script = ScriptFile::new_default();
        let mut comment =
            AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(100), r"{\i1}word 42 end");
        comment.set_kind(EventKind::Comment);
        let dialogue = AssEvent::dialogue(
            AssTime::from_cs(100),
            AssTime::from_cs(200),
            r"{\c&H00FF00&}word 42 word 7",
        );
        script.ensure_events_section_mut().set_entries(vec![
            EventEntry::Event(comment),
            EventEntry::Event(dialogue),
        ]);

        // Perl \1 and \2 plus \10 (= group 1 + literal '0') and \\1 (literal \1), while skipping comments and override tags.
        let (cmd, count) = find_and_replace_filtering(
            &script,
            FindReplaceOptions {
                query: r"(word) (\d+)",
                replacement: r"\2:\10\\1",
                field: SearchField::Text,
                case_sensitive: true,
                use_regex: true,
                skip_tags: true,
                scope: SearchScope::All,
            },
            true,
        )
        .expect("perl regex replace");
        assert_eq!(count, 2);
        cmd.apply(&mut script).expect("apply");
        let evs: Vec<&AssEvent> = script.events().collect();
        // Comment unchanged because skip_comments == true.
        assert_eq!(evs[0].text(), r"{\i1}word 42 end");
        // Dialogue replaced with backrefs expanded and tags intact.
        assert_eq!(evs[1].text(), r"{\c&H00FF00&}42:word0\1 7:word0\1");
    }

    #[test]
    fn h17_perl_replacement_handles_escaped_backslash_before_group_and_pairs() {
        let mut script = ScriptFile::new_default();
        script
            .ensure_events_section_mut()
            .set_entries(vec![EventEntry::Event(AssEvent::dialogue(
                AssTime::ZERO,
                AssTime::from_cs(100),
                "a",
            ))]);
        let (cmd1, count1) = find_and_replace(
            &script,
            FindReplaceOptions {
                query: "(a)",
                replacement: r"\\\1",
                field: SearchField::Text,
                case_sensitive: true,
                use_regex: true,
                skip_tags: false,
                scope: SearchScope::All,
            },
        )
        .expect("replace1");
        assert_eq!(count1, 1);
        cmd1.apply(&mut script).expect("apply1");
        assert_eq!(script.events().next().unwrap().text(), r"\a");

        // Four backslashes in replacement (`\\\\`) represent two escaped backslashes -> `\\`,
        // and two backslashes (`\\`) represent one literal `\`.
        let mut script2 = ScriptFile::new_default();
        script2
            .ensure_events_section_mut()
            .set_entries(vec![EventEntry::Event(AssEvent::dialogue(
                AssTime::ZERO,
                AssTime::from_cs(100),
                "a",
            ))]);
        let (cmd2, _) = find_and_replace(
            &script2,
            FindReplaceOptions {
                query: "(a)",
                replacement: r"\\",
                field: SearchField::Text,
                case_sensitive: true,
                use_regex: true,
                skip_tags: false,
                scope: SearchScope::All,
            },
        )
        .expect("replace2");
        cmd2.apply(&mut script2).expect("apply2");
        assert_eq!(script2.events().next().unwrap().text(), r"\");
    }

    #[test]
    fn extradata_prefix_and_drawing_r_reset_and_find_next_200k_work_cleanly() {
        let mut script = ScriptFile::new_default();
        script.ensure_events_section_mut().set_entries(vec![
            EventEntry::Event(AssEvent::dialogue(
                AssTime::ZERO,
                AssTime::from_cs(100),
                "{=1}12",
            )),
            EventEntry::Event(AssEvent::dialogue(
                AssTime::from_cs(100),
                AssTime::from_cs(200),
                r"{\p1}m 10 20{\r}Score 100",
            )),
        ]);

        // Even with `skip_tags = false`, `{=1}` extradata prefix must not be mutated.
        let (cmd, count) = find_and_replace(
            &script,
            FindReplaceOptions {
                query: "1",
                replacement: "9",
                field: SearchField::Text,
                case_sensitive: true,
                use_regex: false,
                skip_tags: false,
                scope: SearchScope::All,
            },
        )
        .expect("replace with prefix");
        assert_eq!(count, 4); // line 0 has "1" in "12" (1); line 1 has "\p1", "10", "100" (3).
        let mut s_rep = script.clone();
        cmd.apply(&mut s_rep).expect("apply");
        assert_eq!(s_rep.events().next().unwrap().text(), "{=1}92");

        // With `skip_tags = true`, drawing after `\p1` is skipped, but `Score 100` after `{\r}` is matched!
        let (cmd_draw, count_draw) = find_and_replace(
            &script,
            FindReplaceOptions {
                query: "10",
                replacement: "55",
                field: SearchField::Text,
                case_sensitive: true,
                use_regex: false,
                skip_tags: true,
                scope: SearchScope::All,
            },
        )
        .expect("replace skip tags");
        assert_eq!(count_draw, 1);
        cmd_draw.apply(&mut script).expect("apply draw");
        assert_eq!(
            script.events().nth(1).unwrap().text(),
            r"{\p1}m 10 20{\r}Score 550"
        );

        // `find_next_matching_event` on 200k lines stops on first hit and wraps cleanly.
        let mut big = ScriptFile::new_default();
        let sec = big.ensure_events_section_mut();
        sec.reserve_entries(200_000);
        for i in 0..200_000u32 {
            let txt = if i == 150_000 {
                "Target Needle Here"
            } else {
                "Ordinary dialogue line"
            };
            sec.push_event(AssEvent::dialogue(
                AssTime::from_cs(i),
                AssTime::from_cs(i + 1),
                txt,
            ));
        }
        let find_opts = FindReplaceOptions {
            query: "Needle",
            replacement: "",
            field: SearchField::Text,
            case_sensitive: true,
            use_regex: false,
            skip_tags: true,
            scope: SearchScope::All,
        };
        let _ = find_next_matching_event(&big, find_opts, Some(149_999), false);
        let min_ms = (0..3)
            .map(|_| {
                let t0 = std::time::Instant::now();
                assert_eq!(
                    find_next_matching_event(&big, find_opts, Some(149_999), false).expect("next"),
                    Some(150_000)
                );
                // Wrap around from 160_000 -> finds 150_000 cleanly.
                assert_eq!(
                    find_next_matching_event(&big, find_opts, Some(160_000), false).expect("wrap"),
                    Some(150_000)
                );
                t0.elapsed().as_secs_f64() * 1000.0
            })
            .fold(f64::INFINITY, f64::min);
        let budget_ms = if cfg!(debug_assertions) { 300.0 } else { 40.0 };
        assert!(
            min_ms < budget_ms,
            "200k find_next min-of-3 took {min_ms:.2} ms (budget < {budget_ms:.0} ms)"
        );
    }

    #[test]
    fn skip_tags_plain_line_still_checks_regex_and_unicode_icase() {
        let mut script = ScriptFile::new_default();
        script.ensure_events_section_mut().set_entries(vec![
            EventEntry::Event(AssEvent::dialogue(
                AssTime::ZERO,
                AssTime::from_cs(100),
                "Xin chào thế giới",
            )),
            EventEntry::Event(AssEvent::dialogue(
                AssTime::from_cs(100),
                AssTime::from_cs(200),
                "Tiếng Việt Nam",
            )),
        ]);

        // Plain lines with no `{` or `\` must not falsely match when `skip_tags = true`.
        let non_matching = find_next_matching_event(
            &script,
            FindReplaceOptions {
                query: "không khớp",
                replacement: "",
                field: SearchField::Text,
                case_sensitive: false,
                use_regex: false,
                skip_tags: true,
                scope: SearchScope::All,
            },
            None,
            false,
        )
        .expect("unicode icase");
        assert_eq!(non_matching, None);

        let regex_non_matching = find_next_matching_event(
            &script,
            FindReplaceOptions {
                query: r"^không\s+khớp$",
                replacement: "",
                field: SearchField::Text,
                case_sensitive: false,
                use_regex: true,
                skip_tags: true,
                scope: SearchScope::All,
            },
            None,
            false,
        )
        .expect("regex");
        assert_eq!(regex_non_matching, None);

        // Wait: line 1 ("Tiếng Việt Nam") must still match case-insensitively with `skip_tags = true`.
        let matching = find_next_matching_event(
            &script,
            FindReplaceOptions {
                query: "tiếng việt",
                replacement: "",
                field: SearchField::Text,
                case_sensitive: false,
                use_regex: false,
                skip_tags: true,
                scope: SearchScope::All,
            },
            None,
            false,
        )
        .expect("unicode icase hit");
        assert_eq!(matching, Some(1));
    }
}
