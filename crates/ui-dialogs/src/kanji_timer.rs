//! Aegisub-inspired Kanji Timer engine and dialog UI.
//!
//! Pairs karaoke-timed source lines (typically romaji or kana) with untimed
//! destination lines (typically kanji/mixed lyrics), letting the user link
//! source syllables to destination character spans interactively with keyboard
//! shortcuts or automatic kanji/kana interpolation and commit all updated lines
//! as one atomic undo batch.

use ass_core::{KaraokeKind, OverrideItem, TagArgs, TextBlock, parse_text_blocks};
use egui::{Color32, Key, RichText, Stroke, Ui, Vec2};
use i18n_catalog::Catalog;
use std::collections::BTreeMap;
use theme::Palette;
use ui_theme::rgba;

/// Single subtitle line imported into the Kanji Timer dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KanjiTimerInputLine {
    /// Index inside `ScriptFile::events` (`events.len()` coordinate space).
    pub event_index: usize,
    /// Style name of the event.
    pub style: String,
    /// Start time in centiseconds.
    pub start_cs: u32,
    /// End time in centiseconds.
    pub end_cs: u32,
    /// Raw ASS `Text` field.
    pub text: String,
    /// Whether this event is a Comment line.
    pub is_comment: bool,
}

/// A parsed karaoke syllable from a source line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KaraokeSyllable {
    /// Karaoke override tag kind (`\k`, `\kf`, `\K`, `\ko`).
    pub kind: KaraokeKind,
    /// Duration in centiseconds.
    pub duration_cs: u32,
    /// Syllable text following the tag.
    pub text: String,
}

/// One linked pair `(source syllable range -> destination character range)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PairedGroup {
    pub src_start: usize,
    pub src_end: usize,
    pub dst_start: usize,
    pub dst_end: usize,
}

/// Single destination line text modification produced by Kanji Timer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KanjiTimerLineEdit {
    pub event_index: usize,
    pub new_text: String,
}

/// Pending actions emitted from the Kanji Timer dialog UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KanjiTimerUiResult {
    None,
    ApplyAndClose,
    Cancel,
}

/// Stateful controller for the Kanji Timer dialog.
#[derive(Debug, Clone)]
pub struct KanjiTimerState {
    pub all_lines: Vec<KanjiTimerInputLine>,
    pub styles: Vec<String>,
    pub source_style_idx: usize,
    pub dest_style_idx: usize,
    pub interpolate_kanji: bool,
    pub current_pair: usize,
    pub source_line_idx: usize,
    pub dest_line_idx: usize,
    pair_history: Vec<(usize, usize)>,
    pub groups: Vec<PairedGroup>,
    pub src_len: usize,
    pub dst_len: usize,
    /// Staged output ASS `Text` strings keyed by `event_index`.
    pub staged_updates: BTreeMap<usize, String>,
    pub status_message: String,
    /// Cached parsed source syllables for the active pair.
    cached_pair_key: Option<(usize, usize)>,
    cached_src_syllables: Vec<KaraokeSyllable>,
    cached_dst_prefix: String,
    cached_dst_plain: String,
    cached_dst_chars: Vec<char>,
    cached_dst_tokens: Vec<String>,
    cached_dst_inline_tags: Vec<(usize, String)>,
}

impl Default for KanjiTimerState {
    fn default() -> Self {
        Self {
            all_lines: Vec::new(),
            styles: Vec::new(),
            source_style_idx: 0,
            dest_style_idx: 0,
            interpolate_kanji: true,
            current_pair: 0,
            source_line_idx: 0,
            dest_line_idx: 0,
            pair_history: Vec::new(),
            groups: Vec::new(),
            src_len: 1,
            dst_len: 1,
            staged_updates: BTreeMap::new(),
            status_message: String::new(),
            cached_pair_key: None,
            cached_src_syllables: Vec::new(),
            cached_dst_prefix: String::new(),
            cached_dst_plain: String::new(),
            cached_dst_chars: Vec::new(),
            cached_dst_tokens: Vec::new(),
            cached_dst_inline_tags: Vec::new(),
        }
    }
}

fn plain_text_has_cjk_or_kana(text: &str) -> bool {
    let (_, plain) = split_leading_override_and_plain(text);
    let mut in_tag = false;
    for ch in plain.chars() {
        if ch == '{' {
            in_tag = true;
            continue;
        }
        if ch == '}' {
            in_tag = false;
            continue;
        }
        if !in_tag
            && matches!(
                ch,
                '\u{3040}'..='\u{30FF}'
                    | '\u{3400}'..='\u{4DBF}'
                    | '\u{4E00}'..='\u{9FFF}'
                    | '\u{FF66}'..='\u{FF9F}'
            )
        {
            return true;
        }
    }
    false
}

#[allow(clippy::cast_possible_wrap)]
fn score_dest_style(
    style_name: &str,
    src_lines: &[&KanjiTimerInputLine],
    dst_lines: &[&KanjiTimerInputLine],
) -> isize {
    if dst_lines.is_empty() {
        return isize::MIN / 2;
    }
    let mut score: isize = 0;
    if dst_lines
        .iter()
        .any(|l| plain_text_has_cjk_or_kana(&l.text))
    {
        score += 1_000;
    }
    let lower = style_name.to_ascii_lowercase();
    if [
        "kanji", "jp", "nihon", "orig", "lyric", "vocal", "ruby", "furigana",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
    {
        score += 400;
    } else if ["default", "sign", "note", "trans", "eng"]
        .iter()
        .any(|kw| lower.contains(kw))
    {
        score -= 100;
    }
    if dst_lines.len() == src_lines.len() {
        score += 300;
    } else {
        let diff = (dst_lines.len() as isize - src_lines.len() as isize).abs();
        score += (200 - diff * 15).max(0);
    }
    let time_matches = dst_lines
        .iter()
        .zip(src_lines.iter())
        .filter(|(d, s)| d.start_cs < s.end_cs && s.start_cs < d.end_cs)
        .count()
        .min(6);
    score += (time_matches as isize) * 50;
    if dst_lines
        .iter()
        .all(|l| parse_karaoke_syllables(&l.text).is_empty())
    {
        score += 50;
    }
    score
}

impl KanjiTimerState {
    /// Loads script events into the Kanji Timer dialog and selects sensible default styles.
    pub fn load_lines(&mut self, lines: Vec<KanjiTimerInputLine>) {
        self.all_lines = lines;
        self.styles.clear();
        for line in &self.all_lines {
            if !line.is_comment && !self.styles.iter().any(|s| s == &line.style) {
                self.styles.push(line.style.clone());
            }
        }
        if self.styles.is_empty() {
            for line in &self.all_lines {
                if !self.styles.iter().any(|s| s == &line.style) {
                    self.styles.push(line.style.clone());
                }
            }
        }

        // Prefer the style with the most karaoke-timed dialogue lines as source, and pick the
        // best matching destination style (preferring CJK/kanji text, karaoke-dest naming,
        // matching line count, and overlapping timestamps over unrelated styles like Default).
        self.source_style_idx = self
            .styles
            .iter()
            .enumerate()
            .filter_map(|(idx, st)| {
                let kara_count = self
                    .all_lines
                    .iter()
                    .filter(|l| {
                        !l.is_comment
                            && l.style == *st
                            && !parse_karaoke_syllables(&l.text).is_empty()
                    })
                    .count();
                (kara_count > 0).then_some((idx, kara_count))
            })
            .max_by(|(idx_a, cnt_a), (idx_b, cnt_b)| {
                cnt_a.cmp(cnt_b).then_with(|| idx_b.cmp(idx_a))
            })
            .map_or(0, |(idx, _)| idx);

        self.dest_style_idx = if self.styles.len() > 1 {
            let src_style = &self.styles[self.source_style_idx];
            let src_lines: Vec<&KanjiTimerInputLine> = self
                .all_lines
                .iter()
                .filter(|l| !l.is_comment && &l.style == src_style)
                .collect();
            (0..self.styles.len())
                .filter(|&idx| idx != self.source_style_idx)
                .map(|idx| {
                    let st = &self.styles[idx];
                    let dst_lines: Vec<&KanjiTimerInputLine> = self
                        .all_lines
                        .iter()
                        .filter(|l| !l.is_comment && &l.style == st)
                        .collect();
                    (idx, score_dest_style(st, &src_lines, &dst_lines))
                })
                .max_by(|(idx_a, sc_a), (idx_b, sc_b)| {
                    sc_a.cmp(sc_b).then_with(|| idx_b.cmp(idx_a))
                })
                .map_or(0, |(idx, _)| idx)
        } else {
            0
        };

        self.current_pair = 0;
        self.source_line_idx = 0;
        self.dest_line_idx = 0;
        self.pair_history.clear();
        self.groups.clear();
        self.staged_updates.clear();
        self.status_message.clear();
        self.cached_pair_key = None;
        self.refresh_active_pair();
    }

    /// Returns `true` when distinct valid source and destination styles are selected.
    #[must_use]
    pub fn has_distinct_styles(&self) -> bool {
        self.styles.len() > 1
            && self.source_style_idx < self.styles.len()
            && self.dest_style_idx < self.styles.len()
            && self.source_style_idx != self.dest_style_idx
    }

    /// Returns `true` when Kanji Timer has distinct styles and at least one source and destination line.
    #[must_use]
    pub fn can_start(&self) -> bool {
        self.has_distinct_styles()
            && !self.source_indices().is_empty()
            && !self.dest_indices().is_empty()
    }

    /// Clears staged/navigation state after changing source or destination style selection.
    pub fn reset_on_style_change(&mut self) {
        self.current_pair = 0;
        self.source_line_idx = 0;
        self.dest_line_idx = 0;
        self.pair_history.clear();
        self.staged_updates.clear();
        self.force_reload_pair();
    }

    fn unstage_current_dest(&mut self) {
        let dst_list = self.dest_indices();
        if let Some(&dst_line_idx) = dst_list.get(self.dest_line_idx)
            && let Some(line) = self.all_lines.get(dst_line_idx)
        {
            self.staged_updates.remove(&line.event_index);
        }
    }

    fn prune_staged_from_dest_idx(&mut self, from_dst_idx: usize) {
        let dst_list = self.dest_indices();
        for &dst_line_idx in dst_list.get(from_dst_idx..).unwrap_or(&[]) {
            if let Some(line) = self.all_lines.get(dst_line_idx) {
                self.staged_updates.remove(&line.event_index);
            }
        }
    }

    /// Returns indices into `all_lines` matching the currently selected source style.
    #[must_use]
    pub fn source_indices(&self) -> Vec<usize> {
        let Some(style) = self.styles.get(self.source_style_idx) else {
            return Vec::new();
        };
        self.all_lines
            .iter()
            .enumerate()
            .filter_map(|(idx, line)| (!line.is_comment && &line.style == style).then_some(idx))
            .collect()
    }

    /// Returns indices into `all_lines` matching the currently selected destination style.
    #[must_use]
    pub fn dest_indices(&self) -> Vec<usize> {
        let Some(style) = self.styles.get(self.dest_style_idx) else {
            return Vec::new();
        };
        self.all_lines
            .iter()
            .enumerate()
            .filter_map(|(idx, line)| (!line.is_comment && &line.style == style).then_some(idx))
            .collect()
    }

    /// Returns total number of navigable pairs (`history_steps + min(src_remaining, dst_remaining)`).
    #[must_use]
    pub fn pair_count(&self) -> usize {
        if !self.has_distinct_styles() {
            return 0;
        }
        let src_rem = self
            .source_indices()
            .len()
            .saturating_sub(self.source_line_idx);
        let dst_rem = self.dest_indices().len().saturating_sub(self.dest_line_idx);
        self.pair_history.len() + src_rem.min(dst_rem)
    }

    /// Ensures active-pair syllable & character caches reflect `(source_line_idx, dest_line_idx)` and chosen styles.
    pub fn refresh_active_pair(&mut self) {
        if !self.has_distinct_styles() {
            self.current_pair = 0;
            self.source_line_idx = 0;
            self.dest_line_idx = 0;
            self.pair_history.clear();
            self.cached_pair_key = None;
            self.cached_src_syllables.clear();
            self.cached_dst_prefix.clear();
            self.cached_dst_plain.clear();
            self.cached_dst_chars.clear();
            self.cached_dst_tokens.clear();
            self.cached_dst_inline_tags.clear();
            self.groups.clear();
            self.src_len = 0;
            self.dst_len = 0;
            return;
        }
        let src_list = self.source_indices();
        let dst_list = self.dest_indices();
        if src_list.is_empty() || dst_list.is_empty() {
            self.current_pair = 0;
            self.source_line_idx = 0;
            self.dest_line_idx = 0;
            self.pair_history.clear();
            self.cached_pair_key = None;
            self.cached_src_syllables.clear();
            self.cached_dst_prefix.clear();
            self.cached_dst_plain.clear();
            self.cached_dst_chars.clear();
            self.cached_dst_tokens.clear();
            self.cached_dst_inline_tags.clear();
            self.groups.clear();
            self.src_len = 0;
            self.dst_len = 0;
            return;
        }
        if self.source_line_idx >= src_list.len() {
            self.source_line_idx = src_list.len() - 1;
        }
        if self.dest_line_idx >= dst_list.len() {
            self.dest_line_idx = dst_list.len() - 1;
        }
        self.current_pair = self.pair_history.len();
        let src_line_idx = src_list[self.source_line_idx];
        let dst_line_idx = dst_list[self.dest_line_idx];
        let key = (src_line_idx, dst_line_idx);
        if self.cached_pair_key == Some(key) {
            return;
        }
        self.cached_pair_key = Some(key);
        self.cached_src_syllables = parse_karaoke_syllables(&self.all_lines[src_line_idx].text);
        let parsed = parse_dest_segments(&self.all_lines[dst_line_idx].text);
        self.cached_dst_prefix = parsed.leading_prefix;
        self.cached_dst_plain = parsed.plain;
        self.cached_dst_chars = parsed.chars;
        self.cached_dst_tokens = parsed.tokens;
        self.cached_dst_inline_tags = parsed.inline_tags;
        self.groups.clear();
        self.reset_default_selection();
    }

    fn force_reload_pair(&mut self) {
        self.cached_pair_key = None;
        self.refresh_active_pair();
    }

    /// Current cursor inside `cached_src_syllables`.
    #[must_use]
    pub fn src_cursor(&self) -> usize {
        self.groups.last().map_or(0, |g| g.src_end)
    }

    /// Current cursor inside `cached_dst_chars`.
    #[must_use]
    pub fn dst_cursor(&self) -> usize {
        self.groups.last().map_or(0, |g| g.dst_end)
    }

    /// Remaining ungrouped source syllables.
    #[must_use]
    pub fn src_remaining(&self) -> usize {
        self.cached_src_syllables
            .len()
            .saturating_sub(self.src_cursor())
    }

    /// Remaining ungrouped destination characters.
    #[must_use]
    pub fn dst_remaining(&self) -> usize {
        self.cached_dst_chars
            .len()
            .saturating_sub(self.dst_cursor())
    }

    /// Resets `src_len` and `dst_len` for the next ungrouped segment.
    fn reset_default_selection(&mut self) {
        let src_rem = self.src_remaining();
        let dst_rem = self.dst_remaining();
        self.src_len = usize::from(src_rem > 0);
        if dst_rem == 0 {
            self.dst_len = 0;
        } else if self.interpolate_kanji && src_rem > 0 {
            let src_idx = self.src_cursor();
            let dst_idx = self.dst_cursor();
            self.dst_len = suggest_dst_len(
                &self.cached_src_syllables[src_idx..],
                &self.cached_dst_chars[dst_idx..],
            );
        } else {
            self.dst_len = 1;
        }
    }

    /// Adjusts `src_len` by `delta` clamped to `[min(1, remaining), remaining]`.
    pub fn adjust_src_len(&mut self, delta: isize) {
        let rem = self.src_remaining();
        if rem == 0 {
            self.src_len = 0;
            return;
        }
        let min_len = 0usize;
        let next = self
            .src_len
            .saturating_add_signed(delta)
            .clamp(min_len, rem);
        if next == 0 && self.dst_len == 0 && rem > 0 {
            self.src_len = 1;
        } else {
            self.src_len = next;
        }
    }

    /// Adjusts `dst_len` by `delta` clamped to `[0, remaining]`.
    pub fn adjust_dst_len(&mut self, delta: isize) {
        let rem = self.dst_remaining();
        if rem == 0 {
            self.dst_len = 0;
            return;
        }
        let next = self.dst_len.saturating_add_signed(delta).clamp(0, rem);
        if next == 0 && self.src_len == 0 && rem > 0 {
            self.dst_len = 1;
        } else {
            self.dst_len = next;
        }
    }

    /// Accepts the currently highlighted group link `(src_len -> dst_len)`.
    ///
    /// Returns `true` if a group was added or the completed pair was committed/advanced.
    pub fn accept_current_link(&mut self) -> bool {
        self.refresh_active_pair();
        if !self.has_distinct_styles() {
            return false;
        }
        let src_start = self.src_cursor();
        let dst_start = self.dst_cursor();
        let src_rem = self.src_remaining();
        let dst_rem = self.dst_remaining();

        if src_rem == 0 && dst_rem == 0 {
            return self.commit_current_pair_and_advance();
        }

        let take_src = self.src_len.min(src_rem);
        let take_dst = self.dst_len.min(dst_rem);
        if take_src == 0 && take_dst == 0 {
            return false;
        }

        self.groups.push(PairedGroup {
            src_start,
            src_end: src_start + take_src,
            dst_start,
            dst_end: dst_start + take_dst,
        });
        self.reset_default_selection();

        // If everything on this pair is now linked, stage the line result right away;
        // otherwise clear any previously staged stale result for this destination line.
        if self.src_remaining() == 0 && self.dst_remaining() == 0 {
            let _ = self.stage_current_pair();
        } else {
            self.unstage_current_dest();
        }
        true
    }

    /// Unlinks the most recently added group on the current line (`Backspace`).
    pub fn unlink_last_group(&mut self) -> bool {
        self.refresh_active_pair();
        let Some(last) = self.groups.pop() else {
            return false;
        };
        self.src_len = last.src_end - last.src_start;
        self.dst_len = last.dst_end - last.dst_start;
        self.unstage_current_dest();
        true
    }

    /// Auto-interpolates the entire remaining portion of the active line pair and stages it.
    pub fn auto_match_current_line(&mut self) -> bool {
        self.refresh_active_pair();
        if !self.can_start() {
            return false;
        }
        while self.src_remaining() > 0 || self.dst_remaining() > 0 {
            let src_start = self.src_cursor();
            let dst_start = self.dst_cursor();
            let src_rem = self.src_remaining();
            let dst_rem = self.dst_remaining();
            if src_rem == 0 {
                // Attach trailing destination text as a final zero-duration segment.
                self.groups.push(PairedGroup {
                    src_start,
                    src_end: src_start,
                    dst_start,
                    dst_end: dst_start + dst_rem,
                });
                break;
            }
            if dst_rem == 0 {
                // Fold remaining trailing source syllables into one trailing empty group or previous.
                self.groups.push(PairedGroup {
                    src_start,
                    src_end: src_start + src_rem,
                    dst_start,
                    dst_end: dst_start,
                });
                break;
            }
            let take_src = 1usize;
            let take_dst = if src_rem == 1 {
                dst_rem
            } else if self.interpolate_kanji {
                suggest_dst_len(
                    &self.cached_src_syllables[src_start..],
                    &self.cached_dst_chars[dst_start..],
                )
                .clamp(1, dst_rem)
            } else {
                1
            };
            self.groups.push(PairedGroup {
                src_start,
                src_end: src_start + take_src,
                dst_start,
                dst_end: dst_start + take_dst,
            });
        }
        self.reset_default_selection();
        self.stage_current_pair()
    }

    /// Builds the ASS text string from current groups for the active pair.
    #[must_use]
    pub fn preview_output_text(&self) -> String {
        let mut inline_idx = 0usize;
        let inline_tags = &self.cached_dst_inline_tags;
        let emit_tags_up_to = |pos: usize, idx: &mut usize, out: &mut String| {
            while *idx < inline_tags.len() && inline_tags[*idx].0 <= pos {
                out.push_str(&inline_tags[*idx].1);
                *idx += 1;
            }
        };
        if self.groups.is_empty() && self.cached_src_syllables.is_empty() {
            let mut out = self.cached_dst_prefix.clone();
            for (i, tok) in self.cached_dst_tokens.iter().enumerate() {
                emit_tags_up_to(i, &mut inline_idx, &mut out);
                out.push_str(tok);
            }
            emit_tags_up_to(usize::MAX, &mut inline_idx, &mut out);
            return out;
        }
        let mut out = self.cached_dst_prefix.clone();
        for g in &self.groups {
            let sum_dur: u32 = self.cached_src_syllables[g.src_start..g.src_end]
                .iter()
                .map(|s| s.duration_cs)
                .fold(0u32, u32::saturating_add);
            let kind = self
                .cached_src_syllables
                .get(g.src_start)
                .map_or(KaraokeKind::K, |s| s.kind);
            let tag = karaoke_tag_name(kind);
            out.push('{');
            out.push('\\');
            out.push_str(tag);
            out.push_str(&sum_dur.to_string());
            out.push('}');
            for i in g.dst_start..g.dst_end {
                emit_tags_up_to(i, &mut inline_idx, &mut out);
                if let Some(tok) = self.cached_dst_tokens.get(i) {
                    out.push_str(tok);
                } else if let Some(&ch) = self.cached_dst_chars.get(i) {
                    out.push(ch);
                }
            }
        }
        if self.dst_cursor() < self.cached_dst_tokens.len() {
            for (i, tok) in self
                .cached_dst_tokens
                .iter()
                .enumerate()
                .skip(self.dst_cursor())
            {
                emit_tags_up_to(i, &mut inline_idx, &mut out);
                out.push_str(tok);
            }
        }
        emit_tags_up_to(usize::MAX, &mut inline_idx, &mut out);
        out
    }

    /// Stages the active pair's output into `staged_updates` if any groups exist.
    pub fn stage_current_pair(&mut self) -> bool {
        if !self.has_distinct_styles() {
            return false;
        }
        let dst_list = self.dest_indices();
        let Some(&dst_event_idx) = dst_list.get(self.dest_line_idx) else {
            return false;
        };
        let event_index = self.all_lines[dst_event_idx].event_index;
        if self.groups.is_empty() {
            self.staged_updates.remove(&event_index);
            return false;
        }
        let rendered = self.preview_output_text();
        self.staged_updates.insert(event_index, rendered);
        true
    }

    /// Whether there is a previous pair/skip step in history to go back to.
    #[must_use]
    pub fn can_go_prev(&self) -> bool {
        !self.pair_history.is_empty()
    }

    /// Whether both source and destination have another line after the current pair.
    #[must_use]
    pub fn can_go_next(&self) -> bool {
        if !self.has_distinct_styles() {
            return false;
        }
        let src_len = self.source_indices().len();
        let dst_len = self.dest_indices().len();
        self.source_line_idx + 1 < src_len && self.dest_line_idx + 1 < dst_len
    }

    /// Whether advancing source alone (`Skip Source Line`) still leaves a valid source line.
    #[must_use]
    pub fn can_skip_source(&self) -> bool {
        if !self.has_distinct_styles() {
            return false;
        }
        let src_len = self.source_indices().len();
        let dst_len = self.dest_indices().len();
        self.source_line_idx + 1 < src_len && self.dest_line_idx < dst_len
    }

    /// Whether advancing destination alone (`Skip Dest Line`) still leaves a valid destination line.
    #[must_use]
    pub fn can_skip_dest(&self) -> bool {
        if !self.has_distinct_styles() {
            return false;
        }
        let src_len = self.source_indices().len();
        let dst_len = self.dest_indices().len();
        self.dest_line_idx + 1 < dst_len && self.source_line_idx < src_len
    }

    /// Stages the current pair (if any groups were linked) and moves to the next pair.
    pub fn commit_current_pair_and_advance(&mut self) -> bool {
        let staged = self.stage_current_pair();
        if self.can_go_next() {
            self.pair_history
                .push((self.source_line_idx, self.dest_line_idx));
            self.source_line_idx += 1;
            self.dest_line_idx += 1;
            self.current_pair = self.pair_history.len();
            self.force_reload_pair();
            true
        } else {
            staged
        }
    }

    /// Skips the current source line (`source_line_idx += 1`), keeping `dest_line_idx` unchanged
    /// and preserving already-staged earlier lines so mismatched line counts re-align cleanly.
    pub fn skip_source_line(&mut self) -> bool {
        if !self.can_skip_source() {
            return false;
        }
        self.unstage_current_dest();
        self.pair_history
            .push((self.source_line_idx, self.dest_line_idx));
        self.source_line_idx += 1;
        self.current_pair = self.pair_history.len();
        self.force_reload_pair();
        true
    }

    /// Skips the current destination line (`dest_line_idx += 1`), keeping `source_line_idx`
    /// unchanged and preserving already-staged earlier lines so mismatched line counts re-align cleanly.
    pub fn skip_dest_line(&mut self) -> bool {
        if !self.can_skip_dest() {
            return false;
        }
        self.unstage_current_dest();
        self.pair_history
            .push((self.source_line_idx, self.dest_line_idx));
        self.dest_line_idx += 1;
        self.current_pair = self.pair_history.len();
        self.force_reload_pair();
        true
    }

    /// Navigates to the previous pair (including across Skip Source / Skip Dest), dropping
    /// invalidated staged lines from the rewound destination index onward.
    pub fn prev_pair(&mut self) {
        if let Some((prev_src, prev_dst)) = self.pair_history.pop() {
            self.prune_staged_from_dest_idx(prev_dst);
            self.source_line_idx = prev_src;
            self.dest_line_idx = prev_dst;
            self.current_pair = self.pair_history.len();
            self.force_reload_pair();
        }
    }

    /// Navigates to the next pair, preserving complete already-staged lines and dropping any
    /// incomplete/unlinked entry for the current destination line.
    pub fn next_pair(&mut self) {
        if self.can_go_next() {
            if self.groups.is_empty() || self.src_remaining() > 0 || self.dst_remaining() > 0 {
                self.unstage_current_dest();
            }
            self.pair_history
                .push((self.source_line_idx, self.dest_line_idx));
            self.source_line_idx += 1;
            self.dest_line_idx += 1;
            self.current_pair = self.pair_history.len();
            self.force_reload_pair();
        }
    }

    /// Collects staged edits and clears the internal staging map for atomic batch commit.
    pub fn take_staged_edits(&mut self) -> Vec<KanjiTimerLineEdit> {
        let mut edits = Vec::with_capacity(self.staged_updates.len());
        let taken = std::mem::take(&mut self.staged_updates);
        for (event_index, new_text) in taken {
            edits.push(KanjiTimerLineEdit {
                event_index,
                new_text,
            });
        }
        edits
    }
}

/// Returns the canonical ASS tag prefix string for a [`KaraokeKind`].
#[must_use]
pub const fn karaoke_tag_name(kind: KaraokeKind) -> &'static str {
    match kind {
        KaraokeKind::K => "k",
        KaraokeKind::Kf => "kf",
        KaraokeKind::CapitalK => "K",
        KaraokeKind::Ko => "ko",
        KaraokeKind::Kt => "kt",
    }
}

/// Parses karaoke syllables (`\k`, `\kf`, `\K`, `\ko`) from an ASS dialogue `Text` field.
#[must_use]
pub fn parse_karaoke_syllables(text: &str) -> Vec<KaraokeSyllable> {
    let blocks = parse_text_blocks(text);
    let mut syllables: Vec<KaraokeSyllable> = Vec::new();
    let mut current: Option<KaraokeSyllable> = None;

    for block in blocks {
        match block {
            TextBlock::Override { items, .. } => {
                for item in items {
                    if let OverrideItem::Tag(tag) = item
                        && let TagArgs::Karaoke { kind, duration_cs } = tag.args
                        && kind != KaraokeKind::Kt
                    {
                        if let Some(prev) = current.take() {
                            syllables.push(prev);
                        }
                        let dur = u32::try_from(duration_cs.max(0)).unwrap_or(u32::MAX);
                        current = Some(KaraokeSyllable {
                            kind,
                            duration_cs: dur,
                            text: String::new(),
                        });
                    }
                }
            }
            TextBlock::Plain(s) => {
                if let Some(cur) = current.as_mut() {
                    cur.text.push_str(&s);
                }
            }
            TextBlock::Escape(esc) => {
                if let Some(cur) = current.as_mut() {
                    cur.text.push_str(esc.as_str());
                }
            }
            TextBlock::Drawing { .. } => {}
        }
    }
    if let Some(last) = current.take() {
        syllables.push(last);
    }
    syllables
}

struct ParsedDestSegments {
    leading_prefix: String,
    plain: String,
    chars: Vec<char>,
    tokens: Vec<String>,
    inline_tags: Vec<(usize, String)>,
}

fn format_non_karaoke_override(items: &[OverrideItem], closed: bool) -> Option<String> {
    let mut kept = String::new();
    for item in items {
        match item {
            OverrideItem::Tag(tag) => {
                if !matches!(tag.args, TagArgs::Karaoke { .. }) {
                    kept.push('\\');
                    kept.push_str(&tag.name);
                    kept.push_str(&tag.raw_args);
                }
            }
            OverrideItem::Comment(c) => kept.push_str(c),
        }
    }
    if kept.is_empty() {
        return None;
    }
    let mut block = String::with_capacity(kept.len() + 2);
    block.push('{');
    block.push_str(&kept);
    if closed {
        block.push('}');
    }
    Some(block)
}

fn parse_dest_segments(text: &str) -> ParsedDestSegments {
    let blocks = parse_text_blocks(text);
    let mut leading_prefix = String::new();
    let mut plain = String::new();
    let mut chars = Vec::new();
    let mut tokens = Vec::new();
    let mut inline_tags = Vec::new();

    for block in blocks {
        match block {
            TextBlock::Override { items, closed } => {
                if let Some(tag_block) = format_non_karaoke_override(&items, closed) {
                    if tokens.is_empty() {
                        leading_prefix.push_str(&tag_block);
                    } else {
                        inline_tags.push((tokens.len(), tag_block));
                    }
                }
            }
            TextBlock::Plain(s) => {
                plain.push_str(&s);
                for ch in s.chars() {
                    chars.push(ch);
                    tokens.push(ch.to_string());
                }
            }
            TextBlock::Escape(esc) => {
                let raw = esc.as_str();
                plain.push_str(raw);
                let marker = match esc {
                    ass_core::EscapeKind::HardNewline | ass_core::EscapeKind::SoftNewline => '\n',
                    ass_core::EscapeKind::HardSpace => ' ',
                };
                chars.push(marker);
                tokens.push(raw.to_owned());
            }
            TextBlock::Drawing { .. } => {}
        }
    }

    ParsedDestSegments {
        leading_prefix,
        plain,
        chars,
        tokens,
        inline_tags,
    }
}

/// Splits an untimed destination line into any leading non-karaoke override tags plus plain text.
#[must_use]
pub fn split_leading_override_and_plain(text: &str) -> (String, String) {
    let parsed = parse_dest_segments(text);
    (parsed.leading_prefix, parsed.plain)
}

/// Estimates destination character span length for the next source syllable using kanji/kana
/// heuristics and proportional remaining counts.
#[must_use]
pub fn suggest_dst_len(remaining_src: &[KaraokeSyllable], remaining_dst: &[char]) -> usize {
    if remaining_dst.is_empty() {
        return 0;
    }
    if remaining_src.len() <= 1 {
        return remaining_dst.len();
    }
    let first_ch = remaining_dst[0];
    // Leading whitespace attaches to the next token or consumes 1 space+char if matched.
    if first_ch.is_whitespace() && remaining_dst.len() > 1 {
        let mut count = 1usize;
        while count < remaining_dst.len() && remaining_dst[count].is_whitespace() {
            count += 1;
        }
        if count < remaining_dst.len() {
            count += 1;
        }
        return count.min(remaining_dst.len());
    }
    // Check if the syllable starts with kana (e.g., hiragana/katakana + small yoon/sokuon).
    if is_kana(first_ch) {
        let mut count = 1usize;
        while count < remaining_dst.len() && is_small_kana(remaining_dst[count]) {
            count += 1;
        }
        return count.min(remaining_dst.len());
    }
    // If source syllable matches a longer romaji cluster than 1 char on CJK kanji, default 1
    // unless remaining destination is much larger than remaining source (multi-kana / multi-kanji).
    let src_len = remaining_src.len();
    let dst_len = remaining_dst.len();
    if is_cjk_ideograph(first_ch) {
        // Kanji typically absorb 1..2 kana syllables unless ratio is inverted; start with 1 char.
        let ratio = dst_len / src_len;
        return ratio.clamp(1, 2).min(dst_len);
    }
    let avg = dst_len / src_len;
    avg.max(1).min(dst_len)
}

const fn is_kana(c: char) -> bool {
    matches!(c as u32, 0x3040..=0x30FF)
}

const fn is_small_kana(c: char) -> bool {
    matches!(
        c,
        'ぁ' | 'ぃ'
            | 'ぅ'
            | 'ぇ'
            | 'ぉ'
            | 'っ'
            | 'ゃ'
            | 'ゅ'
            | 'ょ'
            | 'ゎ'
            | 'ァ'
            | 'ィ'
            | 'ゥ'
            | 'ェ'
            | 'ォ'
            | 'ッ'
            | 'ャ'
            | 'ュ'
            | 'ョ'
            | 'ヮ'
            | 'ー'
    )
}

const fn is_cjk_ideograph(c: char) -> bool {
    matches!(c as u32, 0x4E00..=0x9FFF | 0x3400..=0x4DBF)
}

fn tr(catalog: &Catalog, key: &str, fallback: &str) -> String {
    catalog.get(key).unwrap_or(fallback).to_owned()
}

fn handle_kanji_timer_keys(ui: &Ui, state: &mut KanjiTimerState) {
    if !state.has_distinct_styles()
        || egui::Popup::is_any_open(ui.ctx())
        || ui.ctx().egui_wants_keyboard_input()
    {
        return;
    }
    let (left, right, up, down, enter, back) = ui.ctx().input_mut(|inp| {
        (
            inp.consume_key(egui::Modifiers::NONE, Key::ArrowLeft),
            inp.consume_key(egui::Modifiers::NONE, Key::ArrowRight),
            inp.consume_key(egui::Modifiers::NONE, Key::ArrowUp),
            inp.consume_key(egui::Modifiers::NONE, Key::ArrowDown),
            inp.consume_key(egui::Modifiers::NONE, Key::Enter),
            inp.consume_key(egui::Modifiers::NONE, Key::Backspace),
        )
    });
    if left {
        state.adjust_src_len(-1);
    }
    if right {
        state.adjust_src_len(1);
    }
    if up {
        state.adjust_dst_len(-1);
    }
    if down {
        state.adjust_dst_len(1);
    }
    if enter {
        let _ = state.accept_current_link();
    }
    if back {
        let _ = state.unlink_last_group();
    }
}

fn show_kanji_style_row(
    ui: &mut Ui,
    state: &mut KanjiTimerState,
    palette: &Palette,
    catalog: &Catalog,
) {
    egui::Frame::group(ui.style())
        .inner_margin(egui::Margin::same(8))
        .show(ui, |ui| {
            ui.columns(2, |cols| {
                for (col_idx, (salt, lbl_key, lbl_fb, is_source)) in [
                    (
                        "kanji_src_style",
                        "dlg-kanji-source-style",
                        "Source style:",
                        true,
                    ),
                    (
                        "kanji_dst_style",
                        "dlg-kanji-dest-style",
                        "Destination style:",
                        false,
                    ),
                ]
                .into_iter()
                .enumerate()
                {
                    let idx_ref = if is_source {
                        &mut state.source_style_idx
                    } else {
                        &mut state.dest_style_idx
                    };
                    let cur = state.styles.get(*idx_ref).cloned().unwrap_or_default();
                    let mut changed = false;
                    cols[col_idx].horizontal(|ui| {
                        ui.label(tr(catalog, lbl_key, lbl_fb));
                        let cb = egui::ComboBox::from_id_salt(salt)
                            .selected_text(&cur)
                            .width(170.0)
                            .show_ui(ui, |ui| {
                                for (idx, st) in state.styles.iter().enumerate() {
                                    if ui.selectable_value(idx_ref, idx, st).changed() {
                                        changed = true;
                                    }
                                }
                            });
                        if changed {
                            cb.response.surrender_focus();
                        }
                    });
                    if changed {
                        state.reset_on_style_change();
                    }
                }
            });
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                let interp_resp = ui.checkbox(
                    &mut state.interpolate_kanji,
                    tr(
                        catalog,
                        "dlg-kanji-interpolate",
                        "Attempt to interpolate kanji/kana",
                    ),
                );
                if interp_resp.changed() {
                    interp_resp.surrender_focus();
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let total = state.pair_count();
                    let label = if total == 0 {
                        tr(catalog, "dlg-kanji-no-pairs", "No matching pairs")
                    } else {
                        format!(
                            "{} {}/{}",
                            tr(catalog, "dlg-kanji-line-pair", "Line"),
                            state.current_pair + 1,
                            total
                        )
                    };
                    ui.label(RichText::new(label).strong());
                });
            });
            if !state.has_distinct_styles() {
                ui.add_space(2.0);
                ui.colored_label(
                    rgba(palette.warning),
                    tr(
                        catalog,
                        "dlg-kanji-same-style-warn",
                        "Source and destination styles must be different.",
                    ),
                );
            }
        });
}

fn show_kanji_pairing_workspace(
    ui: &mut Ui,
    state: &KanjiTimerState,
    palette: &Palette,
    catalog: &Catalog,
) {
    egui::Frame::group(ui.style())
        .inner_margin(egui::Margin::same(10))
        .show(ui, |ui| {
            let src_cursor = state.src_cursor();
            let dst_cursor = state.dst_cursor();

            ui.label(
                RichText::new(tr(
                    catalog,
                    "dlg-kanji-source-syllables",
                    "Source timed syllables (Left/Right):",
                ))
                .strong(),
            );
            ui.horizontal_wrapped(|ui| {
                if state.cached_src_syllables.is_empty() {
                    ui.label(RichText::new("—").weak());
                } else {
                    for (idx, syl) in state.cached_src_syllables.iter().enumerate() {
                        let is_done = idx < src_cursor;
                        let is_sel = idx >= src_cursor && idx < src_cursor + state.src_len;
                        let (fill, border, fg) = chip_colors(palette, is_done, is_sel);
                        let chip_text = if syl.text.is_empty() {
                            format!("[{}]", syl.duration_cs)
                        } else {
                            format!("{} ({})", syl.text, syl.duration_cs)
                        };
                        egui::Frame::new()
                            .fill(fill)
                            .stroke(Stroke::new(1.0, border))
                            .corner_radius(4.0)
                            .inner_margin(egui::Margin::symmetric(6, 3))
                            .show(ui, |ui| {
                                ui.label(RichText::new(chip_text).color(fg));
                            });
                    }
                }
            });

            ui.add_space(8.0);
            ui.label(
                RichText::new(tr(
                    catalog,
                    "dlg-kanji-dest-chars",
                    "Destination characters (Up/Down):",
                ))
                .strong(),
            );
            ui.horizontal_wrapped(|ui| {
                if state.cached_dst_tokens.is_empty() {
                    ui.label(RichText::new("—").weak());
                } else {
                    for (idx, tok) in state.cached_dst_tokens.iter().enumerate() {
                        let is_done = idx < dst_cursor;
                        let is_sel = idx >= dst_cursor && idx < dst_cursor + state.dst_len;
                        let (fill, border, fg) = chip_colors(palette, is_done, is_sel);
                        let disp = if tok.chars().all(char::is_whitespace) {
                            "␣".to_string()
                        } else {
                            tok.clone()
                        };
                        egui::Frame::new()
                            .fill(fill)
                            .stroke(Stroke::new(1.0, border))
                            .corner_radius(4.0)
                            .inner_margin(egui::Margin::symmetric(5, 3))
                            .show(ui, |ui| {
                                ui.label(RichText::new(disp).color(fg).strong());
                            });
                    }
                }
            });

            ui.add_space(8.0);
            ui.label(RichText::new(tr(catalog, "dlg-kanji-preview-label", "Preview:")).strong());
            let preview = state.preview_output_text();
            egui::Frame::new()
                .fill(rgba(palette.grid_bg))
                .stroke(Stroke::new(1.0, rgba(palette.border)))
                .corner_radius(4.0)
                .inner_margin(egui::Margin::same(6))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.label(
                        RichText::new(preview)
                            .monospace()
                            .color(rgba(palette.text_primary)),
                    );
                });
        });
}

fn show_kanji_toolbar(ui: &mut Ui, state: &mut KanjiTimerState, catalog: &Catalog) {
    let can_pair = state.can_start();
    ui.horizontal_wrapped(|ui| {
        let accept_r = ui.add_enabled(
            can_pair,
            egui::Button::new(tr(catalog, "dlg-kanji-accept", "Accept (Enter)")),
        );
        if accept_r.clicked() {
            accept_r.surrender_focus();
            let _ = state.accept_current_link();
        }
        let unlink_r = ui.add_enabled(
            can_pair && !state.groups.is_empty(),
            egui::Button::new(tr(catalog, "dlg-kanji-unlink", "Unlink (Backspace)")),
        );
        if unlink_r.clicked() {
            unlink_r.surrender_focus();
            let _ = state.unlink_last_group();
        }
        let auto_r = ui.add_enabled(
            can_pair,
            egui::Button::new(tr(catalog, "dlg-kanji-auto-line", "Auto-Match Line")),
        );
        if auto_r.clicked() {
            auto_r.surrender_focus();
            let _ = state.auto_match_current_line();
        }
    });
    ui.add_space(4.0);
    ui.horizontal_wrapped(|ui| {
        let prev_r = ui.add_enabled(
            state.can_go_prev(),
            egui::Button::new(tr(catalog, "dlg-kanji-prev", "Prev Line")),
        );
        if prev_r.clicked() {
            prev_r.surrender_focus();
            state.prev_pair();
        }
        let skip_src_resp = ui.add_enabled(
            state.can_skip_source(),
            egui::Button::new(tr(catalog, "dlg-kanji-skip-source", "Skip Source Line")),
        );
        if skip_src_resp.clicked() {
            skip_src_resp.surrender_focus();
            let _ = state.skip_source_line();
        }
        let skip_dst_resp = ui.add_enabled(
            state.can_skip_dest(),
            egui::Button::new(tr(catalog, "dlg-kanji-skip-dest", "Skip Dest Line")),
        );
        if skip_dst_resp.clicked() {
            skip_dst_resp.surrender_focus();
            let _ = state.skip_dest_line();
        }
        let next_r = ui.add_enabled(
            state.can_go_next(),
            egui::Button::new(tr(catalog, "dlg-kanji-next", "Accept & Next")),
        );
        if next_r.clicked() {
            next_r.surrender_focus();
            let _ = state.commit_current_pair_and_advance();
        }
    });
}

fn show_kanji_footer(
    ui: &mut Ui,
    state: &mut KanjiTimerState,
    palette: &Palette,
    catalog: &Catalog,
) -> KanjiTimerUiResult {
    let mut result = KanjiTimerUiResult::None;
    ui.label(
        RichText::new(tr(
            catalog,
            "dlg-kanji-shortcut-hint",
            "Shortcuts: Left/Right = source syllables | Up/Down = dest chars | Enter = accept | Backspace = unlink",
        ))
        .small()
        .color(rgba(palette.text_secondary)),
    );

    ui.add_space(8.0);
    ui.separator();
    ui.add_space(4.0);

    let staged_count = state.staged_updates.len();
    ui.horizontal(|ui| {
        ui.label(format!(
            "{}: {}",
            tr(catalog, "dlg-kanji-staged-count", "Staged lines"),
            staged_count
        ));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui
                .add_sized(
                    Vec2::new(88.0, 26.0),
                    egui::Button::new(tr(catalog, "dlg-common-cancel", "Cancel")),
                )
                .clicked()
            {
                result = KanjiTimerUiResult::Cancel;
            }
            let can_apply =
                state.has_distinct_styles() && (staged_count > 0 || !state.groups.is_empty());
            if ui
                .add_enabled_ui(can_apply, |ui| {
                    ui.add_sized(
                        Vec2::new(108.0, 26.0),
                        egui::Button::new(tr(catalog, "dlg-kanji-apply", "Apply & Close")),
                    )
                })
                .inner
                .clicked()
            {
                let _ = state.stage_current_pair();
                result = KanjiTimerUiResult::ApplyAndClose;
            }
        });
    });
    result
}

/// Renders the Kanji Timer dialog body inside the modal window.
pub fn show_kanji_timer_dialog(
    ui: &mut Ui,
    state: &mut KanjiTimerState,
    palette: &Palette,
    catalog: &Catalog,
) -> KanjiTimerUiResult {
    state.refresh_active_pair();
    handle_kanji_timer_keys(ui, state);

    let mut result = KanjiTimerUiResult::None;
    ui.vertical(|ui| {
        ui.set_min_width(620.0);
        show_kanji_style_row(ui, state, palette, catalog);
        ui.add_space(6.0);
        show_kanji_pairing_workspace(ui, state, palette, catalog);
        ui.add_space(6.0);
        show_kanji_toolbar(ui, state, catalog);
        ui.add_space(4.0);
        result = show_kanji_footer(ui, state, palette, catalog);
    });

    result
}

fn chip_colors(palette: &Palette, done: bool, selected: bool) -> (Color32, Color32, Color32) {
    if selected {
        (
            rgba(palette.selection_bg).linear_multiply(0.35),
            rgba(palette.focus_ring),
            rgba(palette.text_primary),
        )
    } else if done {
        (
            rgba(palette.panel_bg),
            rgba(palette.border),
            rgba(palette.text_secondary),
        )
    } else {
        (
            rgba(palette.toolbar_bg),
            rgba(palette.border),
            rgba(palette.text_primary),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(idx: usize, style: &str, text: &str) -> KanjiTimerInputLine {
        KanjiTimerInputLine {
            event_index: idx,
            style: style.to_string(),
            start_cs: 0,
            end_cs: 200,
            text: text.to_string(),
            is_comment: false,
        }
    }

    #[test]
    fn parses_all_karaoke_tag_variants() {
        let syllables = parse_karaoke_syllables(r"{\pos(10,20)\k15}a{\kf25}ri{\ko10}ga{\K30}tou");
        assert_eq!(syllables.len(), 4);
        assert_eq!(syllables[0].kind, KaraokeKind::K);
        assert_eq!(syllables[0].duration_cs, 15);
        assert_eq!(syllables[0].text, "a");
        assert_eq!(syllables[1].kind, KaraokeKind::Kf);
        assert_eq!(syllables[1].duration_cs, 25);
        assert_eq!(syllables[1].text, "ri");
        assert_eq!(syllables[2].kind, KaraokeKind::Ko);
        assert_eq!(syllables[2].duration_cs, 10);
        assert_eq!(syllables[2].text, "ga");
        assert_eq!(syllables[3].kind, KaraokeKind::CapitalK);
        assert_eq!(syllables[3].duration_cs, 30);
        assert_eq!(syllables[3].text, "tou");
    }

    #[test]
    fn link_unlink_and_stage_produces_exact_ass_karaoke_tags() {
        let mut st = KanjiTimerState {
            interpolate_kanji: false,
            ..Default::default()
        };
        st.load_lines(vec![
            line(0, "Romaji", r"{\k20}a{\k30}ka{\k40}ri"),
            line(1, "Kanji", r"{\an8}明かり"),
        ]);

        assert_eq!(st.pair_count(), 1);
        assert_eq!(st.cached_src_syllables.len(), 3);
        assert_eq!(st.cached_dst_chars, vec!['明', 'か', 'り']);

        // Link 2 source syllables ("a"+"ka" = 50cs) to 1 kanji ("明"), then unlink and redo 1:1.
        st.adjust_src_len(1);
        assert_eq!(st.src_len, 2);
        assert!(st.accept_current_link());
        assert_eq!(st.groups.len(), 1);
        assert!(st.unlink_last_group());
        assert_eq!(st.groups.len(), 0);

        st.src_len = 1;
        st.dst_len = 1;
        assert!(st.accept_current_link()); // {\k20}明
        st.src_len = 1;
        st.dst_len = 1;
        assert!(st.accept_current_link()); // {\k30}か
        st.src_len = 1;
        st.dst_len = 1;
        assert!(st.accept_current_link()); // {\k40}り

        let edits = st.take_staged_edits();
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].event_index, 1);
        assert_eq!(edits[0].new_text, r"{\an8}{\k20}明{\k30}か{\k40}り");
    }

    #[test]
    fn auto_match_current_line_links_entire_line_and_handles_uneven_counts() {
        let mut st = KanjiTimerState::default();
        st.load_lines(vec![
            line(2, "Romaji", r"{\kf15}ko{\kf25}re"),
            line(5, "Kanji", "これ!"),
        ]);
        assert!(st.auto_match_current_line());
        let edits = st.take_staged_edits();
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].event_index, 5);
        assert_eq!(edits[0].new_text, r"{\kf15}こ{\kf25}れ!");
    }

    #[test]
    fn smart_default_style_pairs_romaji_with_kanji_over_earlier_default_style() {
        let mut st = KanjiTimerState::default();
        st.load_lines(vec![
            line(0, "Default", "English title line"),
            line(1, "Default", "English second line"),
            line(2, "Romaji", r"{\k20}sa{\k20}ku{\k20}ra"),
            line(3, "Romaji", r"{\k25}ka{\k25}ze"),
            line(4, "Kanji", "桜"),
            line(5, "Kanji", "風"),
            line(6, "Default", "More notes"),
        ]);
        assert_eq!(
            st.styles.get(st.source_style_idx).map(String::as_str),
            Some("Romaji")
        );
        assert_eq!(
            st.styles.get(st.dest_style_idx).map(String::as_str),
            Some("Kanji")
        );
    }

    #[test]
    fn skip_source_and_skip_dest_realign_pairs_preserve_staged_and_support_prev_line() {
        let mut st = KanjiTimerState {
            interpolate_kanji: false,
            ..Default::default()
        };
        st.load_lines(vec![
            line(0, "Romaji", r"{\k10}a"),
            line(1, "Romaji", r"{\k20}extra"),
            line(2, "Romaji", r"{\k30}b"),
            line(10, "Kanji", "あ"),
            line(11, "Kanji", "い"),
            line(12, "Kanji", "う"),
        ]);
        // Pair 0: (src=0, dst=0) -> stage and advance to (1, 1).
        assert!(st.accept_current_link());
        assert!(st.commit_current_pair_and_advance());
        assert_eq!(st.source_line_idx, 1);
        assert_eq!(st.dest_line_idx, 1);
        assert_eq!(st.staged_updates.len(), 1);

        // Skip extra source line (src=1) -> realigns (src=2, dst=1) without losing staged line 0.
        assert!(st.skip_source_line());
        assert_eq!(st.source_line_idx, 2);
        assert_eq!(st.dest_line_idx, 1);
        assert_eq!(st.staged_updates.len(), 1);
        assert_eq!(st.cached_src_syllables[0].text, "b");
        assert_eq!(st.cached_dst_chars, vec!['い']);

        // Prev Line steps back cleanly to (1, 1), and forward Skip Dest skips "い" to (1, 2) -> "う".
        st.prev_pair();
        assert_eq!(st.source_line_idx, 1);
        assert_eq!(st.dest_line_idx, 1);
        assert!(st.skip_dest_line());
        assert_eq!(st.source_line_idx, 1);
        assert_eq!(st.dest_line_idx, 2);
        assert_eq!(st.cached_dst_chars, vec!['う']);

        assert!(st.auto_match_current_line());
        let edits = st.take_staged_edits();
        assert_eq!(edits.len(), 2);
        assert_eq!(edits[0].event_index, 10);
        assert_eq!(edits[1].event_index, 12);
    }

    #[test]
    fn kanji_timer_dialog_exposes_skip_buttons_in_en_and_vi() {
        use egui_kittest::Harness;
        use egui_kittest::kittest::Queryable as _;
        let pal = theme::palette(theme::ThemeSpec::Dark);
        for (locale, skip_src_lbl, skip_dst_lbl) in [
            (
                i18n_catalog::Locale::En,
                "Skip Source Line",
                "Skip Dest Line",
            ),
            (
                i18n_catalog::Locale::Vi,
                "Bỏ qua dòng nguồn",
                "Bỏ qua dòng đích",
            ),
        ] {
            let cat = Catalog::for_locale(locale);
            let mut st = KanjiTimerState::default();
            st.load_lines(vec![
                line(0, "Romaji", r"{\k10}a"),
                line(1, "Romaji", r"{\k20}b"),
                line(2, "Kanji", "あ"),
                line(3, "Kanji", "い"),
            ]);
            let st_cell = std::rc::Rc::new(std::cell::RefCell::new(st));
            let st_ui = std::rc::Rc::clone(&st_cell);
            let pal_c = pal.clone();
            let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
            let mut inited = false;
            let mut h = Harness::builder()
                .with_size(Vec2::new(660.0, 500.0))
                .with_accessibility_check(false)
                .build_ui(move |ui| {
                    if !inited {
                        ui.ctx().set_fonts(fonts.clone());
                        ui.ctx()
                            .set_missing_glyph_policy(egui::MissingGlyphPolicy::Tofu);
                        inited = true;
                    }
                    let mut st_ref = st_ui.borrow_mut();
                    let _ = show_kanji_timer_dialog(ui, &mut st_ref, &pal_c, &cat);
                });
            h.run();
            assert!(h.query_by_label(skip_src_lbl).is_some());
            assert!(h.query_by_label(skip_dst_lbl).is_some());
            h.get_by_label(skip_src_lbl).click();
            h.run();
            assert_eq!(st_cell.borrow().source_line_idx, 1);
            assert_eq!(st_cell.borrow().dest_line_idx, 0);
        }
    }

    #[test]
    fn kanji_timer_unlink_prev_and_skip_prune_stale_staged_updates() {
        let mut st = KanjiTimerState {
            interpolate_kanji: false,
            ..Default::default()
        };
        st.load_lines(vec![
            line(0, "Romaji", r"{\k10}a"),
            line(1, "Romaji", r"{\k20}b"),
            line(10, "Kanji", "あ"),
            line(11, "Kanji", "い"),
        ]);
        // Stage pair 0 (dest event 10).
        assert!(st.accept_current_link());
        assert!(st.commit_current_pair_and_advance());
        assert_eq!(st.staged_updates.len(), 1);

        // Stage pair 1 (dest event 11) via stage_current_pair, then unlink -> removes event 11.
        assert!(st.accept_current_link());
        assert!(st.stage_current_pair());
        assert_eq!(st.staged_updates.len(), 2);
        assert!(st.unlink_last_group());
        assert_eq!(st.staged_updates.len(), 1);
        assert!(st.staged_updates.contains_key(&10));

        // Re-stage pair 1, then prev_pair() -> prunes pair >= active dest index (event 11, then event 10 if prev goes back to 0).
        assert!(st.accept_current_link());
        assert!(st.stage_current_pair());
        assert_eq!(st.staged_updates.len(), 2);
        st.prev_pair();
        assert!(st.staged_updates.is_empty());

        // Stage pair 0 again, then skip_dest_line() -> removes stale staged entry for skipped dest.
        assert!(st.accept_current_link());
        assert!(st.stage_current_pair());
        assert_eq!(st.staged_updates.len(), 1);
        assert!(st.skip_dest_line());
        assert!(st.staged_updates.is_empty());
    }

    #[test]
    fn kanji_timer_style_switch_clears_staged_and_disallows_same_source_dest() {
        use egui_kittest::Harness;
        use egui_kittest::kittest::{NodeT as _, Queryable as _};

        let mut st = KanjiTimerState {
            interpolate_kanji: false,
            ..Default::default()
        };
        st.load_lines(vec![line(0, "Romaji", r"{\k10}a"), line(1, "Kanji", "あ")]);
        assert!(st.has_distinct_styles());
        assert!(st.can_start());
        assert!(st.accept_current_link());
        assert!(st.stage_current_pair());
        assert_eq!(st.staged_updates.len(), 1);

        // Switching to identical source and dest styles clears staged_updates & disables actions.
        st.dest_style_idx = st.source_style_idx;
        st.reset_on_style_change();
        assert!(st.staged_updates.is_empty());
        assert!(!st.has_distinct_styles());
        assert!(!st.can_start());
        assert!(!st.accept_current_link());
        assert_eq!(st.pair_count(), 0);

        let pal = theme::palette(theme::ThemeSpec::Dark);
        let cat = Catalog::for_locale(i18n_catalog::Locale::En);
        let st_cell = std::rc::Rc::new(std::cell::RefCell::new(st));
        let st_ui = std::rc::Rc::clone(&st_cell);
        let mut harness = Harness::builder()
            .with_size(Vec2::new(660.0, 500.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let mut s = st_ui.borrow_mut();
                let _ = show_kanji_timer_dialog(ui, &mut s, &pal, &cat);
            });
        harness.run();
        assert!(
            harness
                .query_by_label("Source and destination styles must be different.")
                .is_some()
        );
        let apply_btn = harness.get_by_label("Apply & Close");
        assert!(apply_btn.accesskit_node().is_disabled());
    }

    #[test]
    fn kanji_timer_shortcuts_blocked_while_popup_open_or_widget_focused() {
        use egui_kittest::Harness;
        use egui_kittest::kittest::Queryable as _;
        use std::cell::RefCell;
        use std::rc::Rc;

        let pal = theme::palette(theme::ThemeSpec::Dark);
        let cat = Catalog::for_locale(i18n_catalog::Locale::En);
        let mut st = KanjiTimerState::default();
        st.load_lines(vec![
            line(0, "Romaji", r"{\k10}a{\k10}b"),
            line(1, "Kanji", "あいう"),
        ]);
        let st_cell = Rc::new(RefCell::new(st));
        let st_ui = Rc::clone(&st_cell);
        let focused_buf = Rc::new(RefCell::new(String::from("note")));
        let buf_ui = Rc::clone(&focused_buf);
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
        let mut inited = false;
        let mut harness = Harness::builder()
            .with_size(Vec2::new(660.0, 560.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                if !inited {
                    ui.ctx().set_fonts(fonts.clone());
                    ui.ctx()
                        .set_missing_glyph_policy(egui::MissingGlyphPolicy::Tofu);
                    inited = true;
                }
                let mut b = buf_ui.borrow_mut();
                ui.add(egui::TextEdit::singleline(&mut *b).id_salt("external_focus_guard"));
                let mut s = st_ui.borrow_mut();
                let _ = show_kanji_timer_dialog(ui, &mut s, &pal, &cat);
            });
        harness.run();

        // Focus external TextEdit -> Enter / Space / ArrowRight must not mutate Kanji Timer links.
        harness
            .query_all_by_value("note")
            .next()
            .expect("note input")
            .click();
        harness.run();
        let before_src = st_cell.borrow().src_len;
        let before_staged = st_cell.borrow().staged_updates.len();
        harness.key_press(egui::Key::ArrowRight);
        harness.key_press(egui::Key::Enter);
        harness.run();
        assert_eq!(st_cell.borrow().src_len, before_src);
        assert_eq!(st_cell.borrow().staged_updates.len(), before_staged);

        // Open source ComboBox popup -> shortcuts must stay blocked while popup is open.
        harness
            .query_all_by_value("Romaji")
            .next()
            .expect("source combo")
            .click();
        harness.run();
        harness.key_press(egui::Key::Enter);
        harness.run();
        assert_eq!(st_cell.borrow().staged_updates.len(), before_staged);
    }

    #[test]
    fn kanji_timer_keeps_shortcuts_after_button_click_and_preserves_breaks_and_midline_tags() {
        use egui_kittest::Harness;
        use egui_kittest::kittest::Queryable as _;
        use std::cell::RefCell;
        use std::rc::Rc;

        // 1. Escapes (\N) stay atomic and mid-line override tags stay attached without dropping.
        let mut st = KanjiTimerState {
            interpolate_kanji: false,
            ..Default::default()
        };
        st.load_lines(vec![
            line(0, "Romaji", r"{\k10}a{\k15}b{\k20}c"),
            line(1, "Kanji", r"{\an8}x\N{\i1}y"),
        ]);
        assert_eq!(st.cached_dst_tokens, vec!["x", r"\N", "y"]);
        assert!(st.auto_match_current_line());
        let edits = st.take_staged_edits();
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].new_text, r"{\an8}{\k10}x{\k15}\N{\k20}{\i1}y");

        // 2. Clicking toolbar buttons (e.g. Skip Source Line) keeps Arrow/Enter shortcuts active.
        let pal = theme::palette(theme::ThemeSpec::Dark);
        let cat = Catalog::for_locale(i18n_catalog::Locale::En);
        let mut ui_st = KanjiTimerState {
            interpolate_kanji: false,
            ..Default::default()
        };
        ui_st.load_lines(vec![
            line(0, "Romaji", r"{\k10}skip"),
            line(1, "Romaji", r"{\k20}a{\k30}b"),
            line(2, "Kanji", "あい"),
        ]);
        let st_cell = Rc::new(RefCell::new(ui_st));
        let st_ui = Rc::clone(&st_cell);
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
        let mut inited = false;
        let mut h = Harness::builder()
            .with_size(Vec2::new(660.0, 560.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                if !inited {
                    ui.ctx().set_fonts(fonts.clone());
                    ui.ctx()
                        .set_missing_glyph_policy(egui::MissingGlyphPolicy::Tofu);
                    inited = true;
                }
                let mut s = st_ui.borrow_mut();
                let _ = show_kanji_timer_dialog(ui, &mut s, &pal, &cat);
            });
        h.run();
        h.get_by_label("Skip Source Line").click();
        h.run();
        h.key_press(egui::Key::ArrowRight);
        h.key_press(egui::Key::Enter);
        h.run();
        assert_eq!(st_cell.borrow().groups.len(), 1);
        assert_eq!(st_cell.borrow().groups[0].src_end, 2);
    }
}
