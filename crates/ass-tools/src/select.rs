//! Select Lines tool matching Aegisub 3.5.1 `Subtitle -> Select Lines` dialog semantics.
//!
//! Reference behaviour (Aegisub 3.5.1 manual â€” Select Lines):
//! - Match mode: `Contains`, `Exact`, or `Regex` (case-sensitive or insensitive).
//! - Field: `Text`, `Style`, `Actor` (`Name`), or `Effect`.
//! - Line kind filter: `match_dialogue` and/or `match_comments`.
//! - Condition: `invert = false` ("Match") or `invert = true` ("Doesn't match").
//! - Action on current selection: `Set`, `Add`, `Subtract`, or `Intersect`.

use crate::ToolsError;
use ass_core::{AssEvent, EventEntry, EventKind, ScriptFile};
use regex::RegexBuilder;
use std::collections::BTreeSet;

/// How the pattern is matched against the target field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchMode {
    Contains,
    Exact,
    Regex,
}

/// Event field evaluated by Select Lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectField {
    Text,
    Style,
    Actor,
    Effect,
}

/// How matching rows combine with the existing selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectionAction {
    Set,
    Add,
    Subtract,
    Intersect,
}

/// Configuration for [`select_lines`].
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, Copy)]
pub struct SelectLinesOptions<'a> {
    pub pattern: &'a str,
    pub mode: MatchMode,
    pub field: SelectField,
    pub case_sensitive: bool,
    pub match_dialogue: bool,
    pub match_comments: bool,
    pub invert: bool,
    pub action: SelectionAction,
}

enum SelectMatcher<'a> {
    Exact {
        pattern: &'a str,
        contains: bool,
    },
    AsciiIcase {
        lower: Vec<u8>,
        contains: bool,
        has_unicode_fold: bool,
        fallback_regex: Option<regex::Regex>,
        pattern: &'a str,
    },
    Regex(regex::Regex),
}

impl<'a> SelectMatcher<'a> {
    fn new(opts: SelectLinesOptions<'a>) -> Result<Self, ToolsError> {
        if opts.mode == MatchMode::Regex {
            let re = RegexBuilder::new(opts.pattern)
                .case_insensitive(!opts.case_sensitive)
                .build()?;
            return Ok(Self::Regex(re));
        }
        let contains = opts.mode == MatchMode::Contains;
        if opts.case_sensitive {
            return Ok(Self::Exact {
                pattern: opts.pattern,
                contains,
            });
        }
        if opts.pattern.is_ascii() {
            let lower: Vec<u8> = opts
                .pattern
                .bytes()
                .map(|b| b.to_ascii_lowercase())
                .collect();
            let has_unicode_fold = lower.iter().any(|&b| b == b'k' || b == b's');
            return Ok(Self::AsciiIcase {
                lower,
                contains,
                has_unicode_fold,
                fallback_regex: None,
                pattern: opts.pattern,
            });
        }
        let escaped = regex::escape(opts.pattern);
        let pat = if contains {
            escaped
        } else {
            format!(r"\A(?:{escaped})\z")
        };
        let re = RegexBuilder::new(&pat).case_insensitive(true).build()?;
        Ok(Self::Regex(re))
    }

    #[inline]
    fn is_match(&mut self, value: &str) -> Result<bool, ToolsError> {
        match self {
            Self::Exact { pattern, contains } => Ok(if *contains {
                value.contains(*pattern)
            } else {
                value == *pattern
            }),
            Self::AsciiIcase {
                lower,
                contains,
                has_unicode_fold,
                fallback_regex,
                pattern,
            } => {
                if !*has_unicode_fold || value.is_ascii() {
                    Ok(if *contains {
                        contains_ascii_ignore_case(value.as_bytes(), lower)
                    } else {
                        value.as_bytes().eq_ignore_ascii_case(lower)
                    })
                } else {
                    if *contains && contains_ascii_ignore_case(value.as_bytes(), lower) {
                        return Ok(true);
                    }
                    if !*contains && value.as_bytes().eq_ignore_ascii_case(lower) {
                        return Ok(true);
                    }
                    if fallback_regex.is_none() {
                        let escaped = regex::escape(pattern);
                        let pat = if *contains {
                            escaped
                        } else {
                            format!(r"\A(?:{escaped})\z")
                        };
                        *fallback_regex =
                            Some(RegexBuilder::new(&pat).case_insensitive(true).build()?);
                    }
                    Ok(fallback_regex.as_ref().is_some_and(|re| re.is_match(value)))
                }
            }
            Self::Regex(re) => Ok(re.is_match(value)),
        }
    }
}

/// Evaluates Select Lines against `script` and returns the resulting selection set.
///
/// # Errors
/// Returns [`ToolsError`] if the selection regex is invalid.
#[allow(clippy::too_many_lines)]
pub fn select_lines(
    script: &ScriptFile,
    current_selection: &BTreeSet<usize>,
    opts: SelectLinesOptions<'_>,
) -> Result<BTreeSet<usize>, ToolsError> {
    let Some(events_sec) = script.events_section() else {
        return Ok(match opts.action {
            SelectionAction::Set | SelectionAction::Intersect => BTreeSet::new(),
            SelectionAction::Add | SelectionAction::Subtract => current_selection.clone(),
        });
    };

    let mut matcher = SelectMatcher::new(opts)?;

    if !opts.match_dialogue && !opts.match_comments {
        return Ok(match opts.action {
            SelectionAction::Set | SelectionAction::Intersect => BTreeSet::new(),
            SelectionAction::Add | SelectionAction::Subtract => current_selection.clone(),
        });
    }

    match opts.action {
        SelectionAction::Intersect => {
            let mut result = BTreeSet::new();
            for &idx in current_selection {
                if let Some(ev) = events_sec.get_event(idx)
                    && event_matches(ev, opts, &mut matcher)?
                {
                    result.insert(idx);
                }
            }
            Ok(result)
        }
        SelectionAction::Subtract => {
            let mut result = current_selection.clone();
            for &idx in current_selection {
                if let Some(ev) = events_sec.get_event(idx)
                    && event_matches(ev, opts, &mut matcher)?
                {
                    result.remove(&idx);
                }
            }
            Ok(result)
        }
        SelectionAction::Set | SelectionAction::Add => {
            let mut selected = BTreeSet::new();
            let entries = events_sec.entries();
            if entries.len() == events_sec.event_count() {
                // Fast hoisted loop when all entries are EventEntry::Event.
                match &mut matcher {
                    SelectMatcher::AsciiIcase {
                        lower,
                        contains: true,
                        has_unicode_fold: false,
                        ..
                    } if opts.match_dialogue && opts.match_comments && !opts.invert => {
                        for (idx, entry) in entries.iter().enumerate() {
                            if let EventEntry::Event(ev) = entry {
                                let value: &[u8] = match opts.field {
                                    SelectField::Text => {
                                        event_text_without_extradata(ev).as_bytes()
                                    }
                                    SelectField::Style => ev.style_bytes(),
                                    SelectField::Actor => ev.name_bytes(),
                                    SelectField::Effect => ev.effect_bytes(),
                                };
                                if contains_ascii_ignore_case(value, lower) {
                                    selected.insert(idx);
                                }
                            }
                        }
                    }
                    SelectMatcher::Exact {
                        pattern,
                        contains: true,
                    } if opts.match_dialogue && opts.match_comments && !opts.invert => {
                        for (idx, entry) in entries.iter().enumerate() {
                            if let EventEntry::Event(ev) = entry {
                                let value = match opts.field {
                                    SelectField::Text => event_text_without_extradata(ev),
                                    SelectField::Style => ev.style(),
                                    SelectField::Actor => ev.name(),
                                    SelectField::Effect => ev.effect(),
                                };
                                if value.contains(*pattern) {
                                    selected.insert(idx);
                                }
                            }
                        }
                    }
                    _ => {
                        for (idx, entry) in entries.iter().enumerate() {
                            if let EventEntry::Event(ev) = entry
                                && event_matches(ev, opts, &mut matcher)?
                            {
                                selected.insert(idx);
                            }
                        }
                    }
                }
            } else {
                for (idx, ev) in events_sec.events().enumerate() {
                    if event_matches(ev, opts, &mut matcher)? {
                        selected.insert(idx);
                    }
                }
            }
            if opts.action == SelectionAction::Add {
                selected.extend(current_selection.iter().copied());
            }
            Ok(selected)
        }
    }
}

#[inline]
fn event_text_without_extradata(ev: &AssEvent) -> &str {
    let text = ev.text();
    if text.as_bytes().starts_with(b"{=") {
        let prefix = ass_core::extradata::event_extradata_prefix_len(text);
        &text[prefix..]
    } else {
        text
    }
}

#[inline]
fn event_matches(
    ev: &AssEvent,
    opts: SelectLinesOptions<'_>,
    matcher: &mut SelectMatcher<'_>,
) -> Result<bool, ToolsError> {
    let kind_ok = match ev.kind() {
        EventKind::Dialogue => opts.match_dialogue,
        EventKind::Comment => opts.match_comments,
    };
    if !kind_ok {
        return Ok(false);
    }
    let value = match opts.field {
        SelectField::Text => event_text_without_extradata(ev),
        SelectField::Style => ev.style(),
        SelectField::Actor => ev.name(),
        SelectField::Effect => ev.effect(),
    };
    let raw_match = matcher.is_match(value)?;
    Ok(raw_match ^ opts.invert)
}

#[inline]
fn contains_ascii_ignore_case(haystack: &[u8], needle_lower: &[u8]) -> bool {
    const LO: u64 = 0x0101_0101_0101_0101;
    const HI: u64 = 0x8080_8080_8080_8080;
    if needle_lower.is_empty() {
        return true;
    }
    let nlen = needle_lower.len();
    if nlen > haystack.len() {
        return false;
    }
    let first = needle_lower[0];
    let is_alpha = first.is_ascii_lowercase();
    let fold_mask = if is_alpha { 0x2020_2020_2020_2020 } else { 0 };
    let first_mask = u64::from_ne_bytes([first; 8]);
    let last_off = nlen - 1;
    let last = needle_lower[last_off];
    let last_fold = if last.is_ascii_lowercase() { 0x20 } else { 0 };
    let scan = &haystack[..=haystack.len() - nlen];
    let (chunks, rem) = scan.as_chunks::<8>();
    let mut i = 0usize;
    for &chunk in chunks {
        let w = u64::from_ne_bytes(chunk);
        let x = (w | fold_mask) ^ first_mask;
        let mut hit = (x.wrapping_sub(LO) & !x & HI).to_le();
        while hit != 0 {
            let j = (hit.trailing_zeros() >> 3) as usize;
            let pos = i + j;
            if nlen == 1
                || ((haystack[pos + last_off] | last_fold) == last
                    && (nlen == 2
                        || haystack[pos + 1..pos + last_off]
                            .eq_ignore_ascii_case(&needle_lower[1..last_off])))
            {
                return true;
            }
            hit &= hit - 1;
        }
        i += 8;
    }
    let first_fold = if is_alpha { 0x20 } else { 0 };
    for &b in rem {
        if (b | first_fold) == first
            && (nlen == 1
                || ((haystack[i + last_off] | last_fold) == last
                    && (nlen == 2
                        || haystack[i + 1..i + last_off]
                            .eq_ignore_ascii_case(&needle_lower[1..last_off]))))
        {
            return true;
        }
        i += 1;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use ass_core::{AssEvent, AssTime, EventEntry};

    #[test]
    fn supports_dialogue_comment_filtering_and_all_selection_actions() {
        let mut script = ScriptFile::new_default();
        let mut comment = AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(100), "Note: sign");
        comment.set_kind(EventKind::Comment);
        let mut sign = AssEvent::dialogue(AssTime::from_cs(100), AssTime::from_cs(200), "Sign");
        sign.set_style("Typeset");
        let dial = AssEvent::dialogue(AssTime::from_cs(200), AssTime::from_cs(300), "Hello");
        script.ensure_events_section_mut().set_entries(vec![
            EventEntry::Event(comment),
            EventEntry::Event(sign),
            EventEntry::Event(dial),
        ]);

        // Match only comments containing "note" (case-insensitive).
        let sel = select_lines(
            &script,
            &BTreeSet::new(),
            SelectLinesOptions {
                pattern: "note",
                mode: MatchMode::Contains,
                field: SelectField::Text,
                case_sensitive: false,
                match_dialogue: false,
                match_comments: true,
                invert: false,
                action: SelectionAction::Set,
            },
        )
        .expect("select");
        assert_eq!(sel, BTreeSet::from([0]));

        // Add lines with exact style "Typeset".
        let sel2 = select_lines(
            &script,
            &sel,
            SelectLinesOptions {
                pattern: "Typeset",
                mode: MatchMode::Exact,
                field: SelectField::Style,
                case_sensitive: true,
                match_dialogue: true,
                match_comments: false,
                invert: false,
                action: SelectionAction::Add,
            },
        )
        .expect("add");
        assert_eq!(sel2, BTreeSet::from([0, 1]));

        // Intersect with regex "^Sign$".
        let sel3 = select_lines(
            &script,
            &sel2,
            SelectLinesOptions {
                pattern: "^Sign$",
                mode: MatchMode::Regex,
                field: SelectField::Text,
                case_sensitive: true,
                match_dialogue: true,
                match_comments: true,
                invert: false,
                action: SelectionAction::Intersect,
            },
        )
        .expect("intersect");
        assert_eq!(sel3, BTreeSet::from([1]));

        // Subtract index 1 -> empty.
        let sel4 = select_lines(
            &script,
            &sel3,
            SelectLinesOptions {
                pattern: "Sign",
                mode: MatchMode::Contains,
                field: SelectField::Text,
                case_sensitive: true,
                match_dialogue: true,
                match_comments: true,
                invert: false,
                action: SelectionAction::Subtract,
            },
        )
        .expect("subtract");
        assert!(sel4.is_empty());
    }

    #[test]
    fn unicode_case_folding_is_consistent_across_contains_exact_and_regex() {
        let mut script = ScriptFile::new_default();
        script.ensure_events_section_mut().set_entries(vec![
            EventEntry::Event(AssEvent::dialogue(
                AssTime::ZERO,
                AssTime::from_cs(100),
                "300\u{212A}",
            )),
            EventEntry::Event(AssEvent::dialogue(
                AssTime::from_cs(100),
                AssTime::from_cs(200),
                "Tiáº¿ng Viá»‡t",
            )),
        ]);

        let sel_k = select_lines(
            &script,
            &BTreeSet::new(),
            SelectLinesOptions {
                pattern: "300k",
                mode: MatchMode::Exact,
                field: SelectField::Text,
                case_sensitive: false,
                match_dialogue: true,
                match_comments: true,
                invert: false,
                action: SelectionAction::Set,
            },
        )
        .expect("kelvin");
        assert_eq!(sel_k, BTreeSet::from([0]));

        let sel_vi = select_lines(
            &script,
            &BTreeSet::new(),
            SelectLinesOptions {
                pattern: "tiáº¿ng viá»‡t",
                mode: MatchMode::Exact,
                field: SelectField::Text,
                case_sensitive: false,
                match_dialogue: true,
                match_comments: true,
                invert: false,
                action: SelectionAction::Set,
            },
        )
        .expect("vi");
        assert_eq!(sel_vi, BTreeSet::from([1]));
    }

    #[test]
    fn contains_ascii_ignore_case_lengths_and_tail_bytes() {
        let hay = b"01234567AbCdEfGhXy";
        for needle in [
            "", "x", "y", "0", "xy", "ab", "gh", "abcde", "fghxy", "z", "xz",
        ] {
            let expected = std::str::from_utf8(hay)
                .expect("ascii")
                .to_ascii_lowercase()
                .contains(needle);
            assert_eq!(
                contains_ascii_ignore_case(hay, needle.as_bytes()),
                expected,
                "needle={needle:?}"
            );
        }
    }

    #[test]
    fn select_text_ignores_leading_extradata_prefix() {
        let mut script = ScriptFile::new_default();
        script.ensure_events_section_mut().set_entries(vec![
            EventEntry::Event(AssEvent::dialogue(
                AssTime::ZERO,
                AssTime::from_cs(100),
                "{=42}Hello world",
            )),
            EventEntry::Event(AssEvent::dialogue(
                AssTime::from_cs(100),
                AssTime::from_cs(200),
                "{=42}",
            )),
        ]);

        // Matching "{=42}" as exact or substring must not match hidden extradata prefix.
        let sel_exact = select_lines(
            &script,
            &BTreeSet::new(),
            SelectLinesOptions {
                pattern: "Hello world",
                mode: MatchMode::Exact,
                field: SelectField::Text,
                case_sensitive: true,
                match_dialogue: true,
                match_comments: true,
                invert: false,
                action: SelectionAction::Set,
            },
        )
        .expect("exact body");
        assert_eq!(sel_exact, BTreeSet::from([0]));

        let sel_prefix = select_lines(
            &script,
            &BTreeSet::new(),
            SelectLinesOptions {
                pattern: "=42",
                mode: MatchMode::Contains,
                field: SelectField::Text,
                case_sensitive: false,
                match_dialogue: true,
                match_comments: true,
                invert: false,
                action: SelectionAction::Set,
            },
        )
        .expect("extradata skipped");
        assert!(sel_prefix.is_empty());

        let sel_empty = select_lines(
            &script,
            &BTreeSet::new(),
            SelectLinesOptions {
                pattern: "",
                mode: MatchMode::Exact,
                field: SelectField::Text,
                case_sensitive: true,
                match_dialogue: true,
                match_comments: true,
                invert: false,
                action: SelectionAction::Set,
            },
        )
        .expect("empty body");
        assert_eq!(sel_empty, BTreeSet::from([1]));
    }
}
