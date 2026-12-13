//! Per-frame glue between the off-thread [`spellcheck::AsyncSpellChecker`], the edit box and
//! the subtitle grid.
//!
//! An unchanged frame costs one `try_recv` and a handful of integer compares: grid rows are only
//! re-requested when they scroll into view, their text changes, or the dictionary / language /
//! tone-style revision changes, and rapid typing on the active line is debounced so background
//! spell-check work never contends with keystroke frames.

use crate::EditorApp;
use spellcheck::{MisspelledSpan, SpanKind, SpellLanguage, ToneStyle, to_nfc};
use std::time::{Duration, Instant};
use syntax_highlight::TagDisplayMode;
use ui_editbox::{SpellContextAction, SpellErrorInfo};
use ui_grid::SpellSpan;

/// Grid rows are checked under `GRID_KEY_BASE + row` so they never collide with the active line.
pub(crate) const GRID_KEY_BASE: usize = 1_000_000_000;
/// Active Second-Sub lines are checked under `SECOND_KEY_BASE + row` so they never collide with Main.
const SECOND_KEY_BASE: usize = 2_000_000_000;

/// Debounce window before queueing a background spell-check while actively typing on the same line.
const ACTIVE_TYPING_DEBOUNCE: Duration = Duration::from_millis(150);
const ACTIVE_TYPING_DEBOUNCE_NS: u64 = 150_000_000;

/// Debounce window before queueing a newly scrolled viewport so rapid scrolling does not flood
/// the background spell-check worker.
const GRID_SCROLL_DEBOUNCE: Duration = Duration::from_millis(80);
const GRID_SCROLL_DEBOUNCE_NS: u64 = 80_000_000;

#[derive(Debug, Clone, Copy)]
enum SpellStamp {
    NextFrame,
    ClockNs(u64),
    Wall(Instant),
}

impl SpellStamp {
    fn now(clock_ns: u64) -> Self {
        if clock_ns > 0 {
            Self::ClockNs(clock_ns)
        } else {
            Self::Wall(Instant::now())
        }
    }

    fn elapsed_at_least(self, clock_ns: u64, ns: u64, dur: Duration) -> bool {
        match self {
            Self::NextFrame => true,
            Self::ClockNs(start) => clock_ns.saturating_sub(start) >= ns,
            Self::Wall(start) => start.elapsed() >= dur,
        }
    }

    fn remaining_wait(self, clock_ns: u64, ns: u64, dur: Duration) -> Duration {
        match self {
            Self::NextFrame => Duration::ZERO,
            Self::ClockNs(start) => {
                Duration::from_nanos(ns.saturating_sub(clock_ns.saturating_sub(start)))
            }
            Self::Wall(start) => dur.saturating_sub(start.elapsed()),
        }
    }
}

/// Language + tone style resolved from settings / `[Script Info]`, cached without per-keystroke
/// allocations or `RwLock` acquisitions.
#[derive(Debug, Clone)]
struct ResolvedCfg {
    non_text_rev: u64,
    info_lang_src: Option<String>,
    info_tone_src: Option<String>,
    lang_src: String,
    tone_src: String,
    lang: SpellLanguage,
    tone: ToneStyle,
    cfg_hash: u64,
}

fn hash_lang_tone(lang: &SpellLanguage, tone: ToneStyle) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    lang.hash(&mut h);
    tone.hash(&mut h);
    h.finish()
}

/// Mutable bookkeeping owned by [`EditorApp`].
#[derive(Debug, Default)]
pub(crate) struct SpellSync {
    active_key: Option<(usize, u64, u64, u64)>,
    active_last_idx: Option<usize>,
    active_dirty_since: Option<SpellStamp>,
    active_grid_pending: bool,
    grid_key: Option<(u64, u64, u64)>,
    grid_pending_vis: Option<(u64, Vec<usize>, SpellStamp)>,
    grid_vis_scratch: Vec<usize>,
    cfg: Option<ResolvedCfg>,
    updated: Vec<usize>,
    dirty: Vec<usize>,
    span_buf: Vec<SpellSpan>,
    text_scratch: String,
    pub(crate) wakeup_registered: bool,
    pub(crate) any_underlines_displayed: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl SpellSync {
    /// Forces the next frame to refresh the cached script config, edit box, and visible grid.
    pub(crate) fn reset_keys(&mut self) {
        self.active_key = None;
        self.active_dirty_since = None;
        self.active_grid_pending = false;
        self.grid_key = None;
        self.grid_pending_vis = None;
        self.cfg = None;
    }

    /// Returns `true` when an immediate next-frame spellcheck check is pending (`SpellStamp::NextFrame`, `H03-03`).
    #[must_use]
    pub(crate) const fn needs_immediate_repaint(&self) -> bool {
        matches!(self.active_dirty_since, Some(SpellStamp::NextFrame))
            || matches!(&self.grid_pending_vis, Some((_, _, SpellStamp::NextFrame)))
    }

    /// Returns the shortest remaining debounce wait so the UI schedules a single wakeup repaint
    /// without busy-looping (`#74`).
    pub(crate) fn next_debounce_wait(&self, now_ns: u64) -> Option<Duration> {
        let a = self
            .active_dirty_since
            .map(|s| s.remaining_wait(now_ns, ACTIVE_TYPING_DEBOUNCE_NS, ACTIVE_TYPING_DEBOUNCE))
            .filter(|d| !d.is_zero());
        let g = self
            .grid_pending_vis
            .as_ref()
            .map(|(_, _, s)| {
                s.remaining_wait(now_ns, GRID_SCROLL_DEBOUNCE_NS, GRID_SCROLL_DEBOUNCE)
            })
            .filter(|d| !d.is_zero());
        match (a, g) {
            (Some(da), Some(dg)) => Some(da.min(dg)),
            (Some(d), None) | (None, Some(d)) => Some(d),
            (None, None) => None,
        }
    }
}

#[inline]
fn hash_visible_rows(rows: &[usize]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325_u64;
    h ^= rows.len() as u64;
    h = h.wrapping_mul(0x0100_0000_01b3);
    for &r in rows {
        h ^= r as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

pub(crate) fn to_info(s: &MisspelledSpan) -> SpellErrorInfo {
    SpellErrorInfo {
        start: s.start,
        end: s.end,
        word: s.word.clone(),
        suggestions: s.suggestions.clone(),
        soft: s.kind == SpanKind::ToneStyle,
    }
}

/// Returns `true` if `s` starts with ASCII `prefix` (case-insensitive) followed by end-of-string
/// or ASCII whitespace.
#[must_use]
#[inline]
fn starts_with_word_icase(s: &str, prefix: &[u8]) -> bool {
    let b = s.as_bytes();
    b.len() >= prefix.len()
        && b[..prefix.len()].eq_ignore_ascii_case(prefix)
        && (b.len() == prefix.len() || b[prefix.len()].is_ascii_whitespace())
}

/// Returns `true` for lines that must never be spell-checked:
/// - Karaoke lines (effect is `karaoke`, or override blocks contain `\k`, `\K`, `\kf`, `\ko`, `\kt`).
/// - Generated karaoke `fx` lines (Dialogue or Comment whose Effect starts with `fx`).
/// - Template / code / mixin lines (Comment lines whose Effect starts with `template`,
///   `code`, or `mixin`).
#[inline]
#[must_use]
pub(crate) fn should_skip_spellcheck_meta(is_comment: bool, effect: &str) -> bool {
    let eff = effect.trim();
    if eff.is_empty() {
        return false;
    }
    if eff.eq_ignore_ascii_case("karaoke") || starts_with_word_icase(eff, b"fx") {
        return true;
    }
    is_comment
        && (starts_with_word_icase(eff, b"template")
            || starts_with_word_icase(eff, b"code")
            || starts_with_word_icase(eff, b"mixin"))
}

fn has_karaoke_override_tag(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut in_brace = false;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'{' => in_brace = true,
            b'}' => in_brace = false,
            b'\\' if in_brace => {
                if let Some(&next) = bytes.get(i + 1)
                    && matches!(next, b'k' | b'K')
                {
                    let mut p = i + 2;
                    let has_sub = matches!(bytes.get(p).copied(), Some(b'f' | b'o' | b't'));
                    if has_sub {
                        p += 1;
                    }
                    while matches!(bytes.get(p).copied(), Some(b' ' | b'\t')) {
                        p += 1;
                    }
                    let after = bytes.get(p).copied();
                    if matches!(after, Some(b'0'..=b'9' | b'-' | b'+'))
                        || (has_sub && matches!(after, None | Some(b'\\' | b'}')))
                    {
                        return true;
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }
    false
}

impl EditorApp {
    /// Resolves the active spell-check language (Script Info `Spellcheck Language` overrides
    /// `settings.spellcheck.language`).
    #[must_use]
    pub fn active_spell_language(&self) -> SpellLanguage {
        if let Some(info) = self.shell.doc.script().script_info()
            && let Some(val) = info.get("Spellcheck Language")
            && !val.trim().is_empty()
        {
            return SpellLanguage::from_code(val);
        }
        SpellLanguage::from_code(&self.shell.settings.spellcheck.language)
    }

    /// Resolves the active tone-mark style (Script Info `Spellcheck Tone Style` overrides
    /// `settings.spellcheck.tone_style`).
    #[must_use]
    pub fn active_tone_style(&self) -> ToneStyle {
        self.shell.active_tone_style()
    }

    fn should_skip_row_spellcheck(&self, row: usize, raw: &str) -> bool {
        if raw.trim().is_empty() || has_karaoke_override_tag(raw) {
            return true;
        }
        if let Some((is_comment, effect)) = self.shell.grid.row_meta_for_spell(row) {
            return should_skip_spellcheck_meta(is_comment, effect);
        }
        self.shell
            .doc
            .script()
            .events_section()
            .and_then(|s| s.get_event(row))
            .is_some_and(|ev| {
                should_skip_spellcheck_meta(ev.kind() == ass_core::EventKind::Comment, ev.effect())
            })
    }

    /// Refreshes the cached language/tone pair only when `[Script Info]` overrides or settings
    /// actually changed (zero allocations, zero `[Script Info]` scans, and zero `RwLock` traffic
    /// during normal typing).
    fn refresh_cfg(&mut self) {
        let non_text_rev = self.shell.doc.non_text_revision();
        let sc = &self.shell.settings.spellcheck;
        if self.spell_sync.cfg.as_ref().is_some_and(|c| {
            c.non_text_rev == non_text_rev
                && c.lang_src == sc.language
                && c.tone_src == sc.tone_style
        }) {
            return;
        }
        let info = self.shell.doc.script().script_info();
        let info_lang = info.and_then(|i| i.get("Spellcheck Language"));
        let info_tone = info.and_then(|i| i.get("Spellcheck Tone Style"));
        let sc = &self.shell.settings.spellcheck;
        if let Some(c) = self.spell_sync.cfg.as_mut()
            && c.info_lang_src.as_deref() == info_lang
            && c.info_tone_src.as_deref() == info_tone
            && c.lang_src == sc.language
            && c.tone_src == sc.tone_style
        {
            c.non_text_rev = non_text_rev;
            return;
        }
        let prev_tone = self.spell_sync.cfg.as_ref().map(|c| c.tone);
        let lang = self.active_spell_language();
        let tone = self.active_tone_style();
        let cfg_hash = hash_lang_tone(&lang, tone);
        let cfg = ResolvedCfg {
            non_text_rev,
            info_lang_src: info_lang.map(str::to_owned),
            info_tone_src: info_tone.map(str::to_owned),
            lang_src: sc.language.clone(),
            tone_src: sc.tone_style.clone(),
            lang,
            tone,
            cfg_hash,
        };
        if prev_tone != Some(cfg.tone) {
            self.spellcheck.set_tone_style(cfg.tone);
        }
        self.spell_sync.cfg = Some(cfg);
    }

    fn handle_pending_spell_action(&mut self) {
        let Some(act) = self.shell.editbox.pending_spell_action.take() else {
            return;
        };
        let norm_key = match &act {
            SpellContextAction::AddToDictionary(word)
            | SpellContextAction::IgnoreInScript(word) => to_nfc(word.trim()).to_lowercase(),
        };
        if norm_key.is_empty() {
            return;
        }
        match act {
            SpellContextAction::AddToDictionary(_) => {
                let list = &mut self.shell.settings.spellcheck.user_dictionary;
                if !list
                    .iter()
                    .any(|w| to_nfc(w.trim()).to_lowercase() == norm_key)
                {
                    list.push(norm_key.clone());
                }
                self.spellcheck.add_user_word(&norm_key);
                self.ui_state_persist.mark_dirty_for_persist();
            }
            SpellContextAction::IgnoreInScript(_) => {
                self.spellcheck.ignore_in_script(&norm_key);
            }
        }
        self.shell
            .editbox
            .spell_errors
            .retain(|e| to_nfc(e.word.trim()).to_lowercase() != norm_key);
        self.spell_sync.reset_keys();
    }

    /// Maps raw-ASS misspelled word spans onto the grid's `display` string using byte offsets
    /// from [`MisspelledSpan`]:
    /// - In [`TagDisplayMode::Show`], `display` matches `raw` after stripping any leading
    ///   Aegisub `{=<id>}` extradata prefix (possibly truncated), so each span subtracts that
    ///   prefix length before matching `display` without scanning into override `{...}` blocks.
    /// - In [`TagDisplayMode::Simplify`] / [`TagDisplayMode::Hide`], walks `raw` skipping closed
    ///   `{...}` override blocks and recognizing `\N`/`\n`/`\h` escapes so each span aligns cleanly
    ///   even across repeated words inside tags or linebreaks.
    fn map_spans_to_display(
        raw: &str,
        display: &str,
        mode: TagDisplayMode,
        spans: &[MisspelledSpan],
        out: &mut Vec<SpellSpan>,
    ) {
        out.clear();
        if spans.is_empty() || display.is_empty() {
            return;
        }
        if mode == TagDisplayMode::Show {
            // Match the grid's numeric-prefix scan even if display starts with a literal
            // block or ends with the clipping ellipsis.
            let prefix_len = if raw.starts_with("{=") && raw != display {
                ass_core::extradata::split_event_extradata_prefixes(raw)
                    .0
                    .len()
            } else {
                0
            };
            for s in spans {
                if s.word.is_empty() || s.start >= s.end || s.start < prefix_len {
                    continue;
                }
                let disp_start = s.start - prefix_len;
                let disp_end = s.end - prefix_len;
                if disp_end <= display.len()
                    && display.is_char_boundary(disp_start)
                    && display.is_char_boundary(disp_end)
                    && display.get(disp_start..disp_end) == Some(s.word.as_str())
                {
                    out.push(SpellSpan {
                        range: disp_start..disp_end,
                        soft: s.kind == SpanKind::ToneStyle,
                    });
                }
            }
            return;
        }

        let bytes = raw.as_bytes();
        let len = bytes.len();
        let mut raw_pos = 0usize;
        let mut stripped_tags = 0usize;
        for s in spans {
            if s.word.is_empty() || s.start >= s.end || s.end > len {
                continue;
            }
            while raw_pos < s.start && raw_pos < len {
                if bytes[raw_pos] == b'{'
                    && let Some(rel_close) = bytes[raw_pos + 1..].iter().position(|&c| c == b'}')
                    && raw_pos + rel_close + 2 <= s.start
                {
                    let block_len = rel_close + 2;
                    stripped_tags += block_len;
                    raw_pos += block_len;
                    continue;
                }
                if bytes[raw_pos] == b'\\'
                    && raw_pos + 1 < s.start
                    && matches!(bytes[raw_pos + 1], b'N' | b'n' | b'h')
                {
                    raw_pos += 2;
                    continue;
                }
                raw_pos += 1;
            }
            let cand_start = s.start.saturating_sub(stripped_tags);
            let cand_end = cand_start + s.word.len();
            if cand_end <= display.len()
                && display.is_char_boundary(cand_start)
                && display.is_char_boundary(cand_end)
                && display.get(cand_start..cand_end) == Some(s.word.as_str())
            {
                out.push(SpellSpan {
                    range: cand_start..cand_end,
                    soft: s.kind == SpanKind::ToneStyle,
                });
            }
        }
    }

    /// Requests / applies the spans of one grid row (keeps the previous spans while pending).
    fn refresh_grid_row(&mut self, row: usize, lang: &SpellLanguage) {
        let Some(raw_ref) = self.shell.doc.effective_event_text(row) else {
            return;
        };
        if self.should_skip_row_spellcheck(row, raw_ref) {
            self.shell.grid.spell.set_row(row, &[]);
            return;
        }
        let mut raw = std::mem::take(&mut self.spell_sync.text_scratch);
        raw.clear();
        raw.push_str(raw_ref);
        if let Some(spans) = self
            .spellcheck
            .get_or_queue_ready(GRID_KEY_BASE + row, &raw, lang, 0)
            && let Some(disp) = self.shell.grid.row_display_text(row)
        {
            let mode = self.shell.grid.display_cfg.mode;
            let buf = &mut self.spell_sync.span_buf;
            Self::map_spans_to_display(&raw, disp, mode, spans, buf);
            self.shell.grid.spell.set_row(row, buf);
        }
        self.spell_sync.text_scratch = raw;
    }

    fn active_spell_target(&self, active_idx: usize) -> (bool, usize, usize, Option<&str>) {
        let edit_second = crate::second_sub_bridge::edit_target_is_second(self);
        if edit_second && let Some(ref sec) = self.second_sub {
            let s_idx = sec.doc.active_line().unwrap_or(0);
            let raw = sec.doc.effective_event_text(s_idx);
            (true, s_idx, SECOND_KEY_BASE + s_idx, raw)
        } else {
            let raw = self.shell.doc.effective_event_text(active_idx);
            (false, active_idx, active_idx, raw)
        }
    }

    fn should_skip_spell_for_target(&self, edit_second: bool, idx: usize, raw: &str) -> bool {
        if raw.trim().is_empty() {
            return true;
        }
        if !edit_second {
            return self.should_skip_row_spellcheck(idx, raw);
        }
        has_karaoke_override_tag(raw)
            || self.second_sub.as_ref().is_some_and(|sec| {
                sec.doc
                    .script()
                    .events_section()
                    .and_then(|s| s.get_event(idx))
                    .is_some_and(|ev| {
                        should_skip_spellcheck_meta(
                            ev.kind() == ass_core::EventKind::Comment,
                            ev.effect(),
                        )
                    })
            })
    }

    fn clear_active_spell_underlines(
        &mut self,
        edit_second: bool,
        target_idx: usize,
        key_hash: Option<u64>,
    ) {
        if !self.shell.editbox.spell_errors.is_empty() {
            self.shell.editbox.spell_errors.clear();
        }
        self.shell.editbox.spell_errors_key = key_hash.map(|h| (target_idx, h));
        if !edit_second && key_hash.is_some() {
            self.shell.grid.spell.set_row(target_idx, &[]);
        }
    }

    fn sync_active_line_spell(&mut self, active_idx: usize, active_arrived: bool, now_ns: u64) {
        let edit_second = crate::second_sub_bridge::edit_target_is_second(self);
        let (target_idx, target_commit_id, spell_key) =
            if edit_second && let Some(ref sec) = self.second_sub {
                let s_idx = sec.doc.active_line().unwrap_or(0);
                (s_idx, sec.doc.commit_id(), SECOND_KEY_BASE + s_idx)
            } else {
                (active_idx, self.shell.doc.commit_id(), active_idx)
            };
        let cfg_hash = self.spell_sync.cfg.as_ref().map_or(0, |c| c.cfg_hash);
        let key = (
            spell_key,
            target_commit_id,
            self.spellcheck.dict_rev(),
            cfg_hash,
        );
        let switched_line = self.spell_sync.active_last_idx != Some(spell_key);
        let key_changed = self.spell_sync.active_key != Some(key);

        if !active_arrived && !key_changed && self.spell_sync.active_dirty_since.is_none() {
            return;
        }

        // Defer spellcheck work on rapid typing AND on immediate line-switch frame 0 so
        // selection clicks/arrows pay 0 us for spellcheck (stale underlines are cleared at once
        // and the background check runs on the next frame). Empty / skipped lines settle
        // immediately without arming a repaint timer or waking the background worker.
        if !active_arrived && key_changed {
            let skipped = match self.active_spell_target(active_idx).3 {
                None => Some(None),
                Some(raw) if self.should_skip_spell_for_target(edit_second, target_idx, raw) => {
                    Some(Some(ui_editbox::spell_text_hash(raw)))
                }
                Some(_) => None,
            };
            self.spell_sync.active_key = Some(key);
            self.spell_sync.active_last_idx = Some(spell_key);
            if let Some(key_hash) = skipped {
                self.spell_sync.active_grid_pending = false;
                self.spell_sync.active_dirty_since = None;
                self.clear_active_spell_underlines(edit_second, target_idx, key_hash);
                return;
            }
            self.spell_sync.active_grid_pending = !edit_second;
            self.clear_active_spell_underlines(edit_second, target_idx, None);
            self.spell_sync.active_dirty_since = Some(if switched_line {
                SpellStamp::NextFrame
            } else {
                SpellStamp::now(now_ns)
            });
            return;
        }

        if let Some(since) = self.spell_sync.active_dirty_since
            && !active_arrived
            && !switched_line
        {
            if !since.elapsed_at_least(now_ns, ACTIVE_TYPING_DEBOUNCE_NS, ACTIVE_TYPING_DEBOUNCE) {
                return;
            }
            self.spell_sync.active_dirty_since = None;
        } else if switched_line {
            self.spell_sync.active_dirty_since = None;
        }

        let Some(cfg) = self.spell_sync.cfg.take() else {
            return;
        };
        let mut raw_text = std::mem::take(&mut self.spell_sync.text_scratch);
        raw_text.clear();
        if let Some(raw_ref) = self.active_spell_target(active_idx).3 {
            raw_text.push_str(raw_ref);
        } else {
            self.clear_active_spell_underlines(edit_second, target_idx, None);
            self.spell_sync.text_scratch = raw_text;
            self.spell_sync.cfg = Some(cfg);
            self.spell_sync.active_key = Some(key);
            self.spell_sync.active_last_idx = Some(spell_key);
            return;
        }
        let text_hash = ui_editbox::spell_text_hash(&raw_text);
        if self.should_skip_spell_for_target(edit_second, target_idx, &raw_text) {
            self.clear_active_spell_underlines(edit_second, target_idx, Some(text_hash));
        } else {
            let spans = self
                .spellcheck
                .get_or_queue(spell_key, &raw_text, &cfg.lang, 5);
            let out = &mut self.shell.editbox.spell_errors;
            out.clear();
            out.extend(spans.iter().map(to_info));
            self.shell.editbox.spell_errors_key = Some((target_idx, text_hash));
            // Mirror the exact same checked spans into the active grid row so edit box & grid never disagree.
            if !edit_second && let Some(disp) = self.shell.grid.row_display_text(target_idx) {
                let mode = self.shell.grid.display_cfg.mode;
                let buf = &mut self.spell_sync.span_buf;
                Self::map_spans_to_display(&raw_text, disp, mode, spans, buf);
                self.shell.grid.spell.set_row(target_idx, buf);
            }
        }
        self.spell_sync.text_scratch = raw_text;
        self.spell_sync.cfg = Some(cfg);
        self.spell_sync.active_key = Some(key);
        self.spell_sync.active_last_idx = Some(spell_key);
    }

    fn sync_grid_spell(&mut self, active_idx: usize, now_ns: u64) {
        let Some(cfg) = self.spell_sync.cfg.take() else {
            return;
        };
        self.sync_grid_spell_with(&cfg.lang, cfg.cfg_hash, active_idx, now_ns);
        self.spell_sync.cfg = Some(cfg);
    }

    fn collect_visible_rows_into(&self, out: &mut Vec<usize>) {
        out.clear();
        if !self.shell.grid.spell.visible_rows.is_empty() {
            out.extend_from_slice(&self.shell.grid.spell.visible_rows);
        } else if !self.shell.grid.spell.last_visible_range.is_empty() {
            out.extend(self.shell.grid.spell.last_visible_range.clone());
        }
    }

    fn sync_grid_spell_with(
        &mut self,
        lang: &SpellLanguage,
        cfg_hash: u64,
        active_idx: usize,
        now_ns: u64,
    ) {
        let mut vis = std::mem::take(&mut self.spell_sync.grid_vis_scratch);
        self.collect_visible_rows_into(&mut vis);
        let all_dirty = self.shell.grid.spell.take_all_dirty();
        let mut dirty = std::mem::take(&mut self.spell_sync.dirty);
        dirty.clear();
        self.shell.grid.spell.take_dirty_rows(&mut dirty);
        if vis.is_empty() {
            self.spell_sync.dirty = dirty;
            self.spell_sync.grid_vis_scratch = vis;
            return;
        }
        let defer_active = self.spell_sync.active_dirty_since.is_some();
        if !defer_active && self.spell_sync.active_grid_pending {
            self.spell_sync.active_grid_pending = false;
            if vis.contains(&active_idx) {
                self.refresh_grid_row(active_idx, lang);
            }
        }
        let vis_hash = hash_visible_rows(&vis);
        let grid_key = (vis_hash, self.spellcheck.dict_rev(), cfg_hash);
        let viewport_changed = self.spell_sync.grid_key != Some(grid_key);
        if all_dirty || (viewport_changed && self.spell_sync.grid_key.is_none()) {
            self.spell_sync.grid_pending_vis = None;
            for &row in &vis {
                if defer_active && row == active_idx {
                    continue;
                }
                self.refresh_grid_row(row, lang);
            }
            self.spell_sync.grid_key = Some(grid_key);
        } else if viewport_changed {
            // Debounce scroll viewport changes so rapid scrolling / jumps do not flood the worker.
            let ready = match &self.spell_sync.grid_pending_vis {
                Some((pending_hash, pending_rows, since))
                    if *pending_hash == vis_hash && *pending_rows == vis =>
                {
                    since.elapsed_at_least(now_ns, GRID_SCROLL_DEBOUNCE_NS, GRID_SCROLL_DEBOUNCE)
                }
                _ => {
                    self.spell_sync.grid_pending_vis =
                        Some((vis_hash, vis.clone(), SpellStamp::now(now_ns)));
                    false
                }
            };
            if ready {
                self.spell_sync.grid_pending_vis = None;
                for &row in &vis {
                    if defer_active && row == active_idx {
                        continue;
                    }
                    self.refresh_grid_row(row, lang);
                }
                self.spell_sync.grid_key = Some(grid_key);
            }
        } else {
            for &row in &dirty {
                if vis.contains(&row) && !(defer_active && row == active_idx) {
                    self.refresh_grid_row(row, lang);
                }
            }
            let updated = std::mem::take(&mut self.spell_sync.updated);
            for &line in &updated {
                if let Some(row) = line.checked_sub(GRID_KEY_BASE)
                    && vis.contains(&row)
                {
                    self.refresh_grid_row(row, lang);
                }
            }
            self.spell_sync.updated = updated;
        }
        self.spell_sync.dirty = dirty;
        self.spell_sync.grid_vis_scratch = vis;
    }

    /// Per-frame spell-check synchronisation (toggle, context-menu actions, results, requests).
    pub(crate) fn sync_spellcheck(&mut self, active_idx: usize, now_ns: u64) {
        let spell_on = self.shell.settings.spellcheck.enabled;
        self.shell.editbox.spellcheck_enabled = spell_on;
        self.shell.grid.spell.enabled = spell_on;
        self.handle_pending_spell_action();
        if !spell_on {
            if !self.shell.editbox.spell_errors.is_empty() {
                self.shell.editbox.spell_errors.clear();
            }
            self.shell.editbox.spell_errors_key = None;
            if self.shell.grid.spell.flagged_rows() > 0 {
                self.shell.grid.spell.clear();
            }
            self.spell_sync.reset_keys();
            self.spell_sync
                .any_underlines_displayed
                .store(false, std::sync::atomic::Ordering::Release);
            return;
        }
        self.refresh_cfg();
        let mut updated = std::mem::take(&mut self.spell_sync.updated);
        updated.clear();
        let arrived = self.spellcheck.poll_results_collect(&mut updated);
        let (_, _, active_spell_key, _) = self.active_spell_target(active_idx);
        let active_arrived = arrived && updated.contains(&active_spell_key);
        self.spell_sync.updated = updated;
        self.sync_active_line_spell(active_idx, active_arrived, now_ns);
        self.sync_grid_spell(active_idx, now_ns);
        self.spell_sync.any_underlines_displayed.store(
            !self.shell.editbox.spell_errors.is_empty() || self.shell.grid.spell.flagged_rows() > 0,
            std::sync::atomic::Ordering::Release,
        );
    }

    /// Synchronously populates spell-check underlines for the active line and currently visible
    /// grid rows (used by deterministic headless snapshots and tests).
    pub fn flush_spellcheck_visible(&mut self) {
        if !self.shell.settings.spellcheck.enabled {
            self.shell.editbox.spell_errors.clear();
            self.shell.editbox.spell_errors_key = None;
            self.shell.grid.spell.clear();
            self.spell_sync.reset_keys();
            return;
        }
        self.refresh_cfg();
        let Some((lang, cfg_hash)) = self
            .spell_sync
            .cfg
            .as_ref()
            .map(|c| (c.lang.clone(), c.cfg_hash))
        else {
            return;
        };
        let active_idx = self.shell.doc.active_line().unwrap_or(0);
        let (edit_second, target_idx, spell_key, raw_opt) = self.active_spell_target(active_idx);
        let raw_owned = raw_opt.map(str::to_owned);
        let target_commit_id = if edit_second && let Some(ref sec) = self.second_sub {
            sec.doc.commit_id()
        } else {
            self.shell.doc.commit_id()
        };
        if let Some(raw_text) = raw_owned {
            let text_hash = ui_editbox::spell_text_hash(&raw_text);
            if self.should_skip_spell_for_target(edit_second, target_idx, &raw_text) {
                self.shell.editbox.spell_errors.clear();
                self.shell.editbox.spell_errors_key = Some((target_idx, text_hash));
                if !edit_second {
                    self.shell.grid.spell.set_row(target_idx, &[]);
                }
            } else {
                let spans = self
                    .spellcheck
                    .check_sync_cached(spell_key, &raw_text, &lang, 5);
                self.shell.editbox.spell_errors = spans.iter().map(to_info).collect();
                self.shell.editbox.spell_errors_key = Some((target_idx, text_hash));
            }
        } else {
            self.shell.editbox.spell_errors.clear();
            self.shell.editbox.spell_errors_key = None;
        }

        let mut vis = std::mem::take(&mut self.spell_sync.grid_vis_scratch);
        self.collect_visible_rows_into(&mut vis);
        if vis.is_empty() {
            vis.extend(0..self.shell.grid.model.row_count().min(32));
        }
        let vis_hash = hash_visible_rows(&vis);
        let mode = self.shell.grid.display_cfg.mode;
        for &row in &vis {
            let Some(raw) = self.shell.doc.effective_event_text(row).map(str::to_owned) else {
                continue;
            };
            if self.should_skip_row_spellcheck(row, &raw) {
                self.shell.grid.spell.set_row(row, &[]);
                continue;
            }
            let Some(disp) = self.shell.grid.row_display_text(row).map(str::to_owned) else {
                continue;
            };
            let row_spans = self
                .spellcheck
                .check_sync_cached(GRID_KEY_BASE + row, &raw, &lang, 0);
            let buf = &mut self.spell_sync.span_buf;
            Self::map_spans_to_display(&raw, &disp, mode, row_spans, buf);
            self.shell.grid.spell.set_row(row, buf);
        }
        self.spell_sync.grid_vis_scratch = vis;
        self.spell_sync.active_key = Some((
            spell_key,
            target_commit_id,
            self.spellcheck.dict_rev(),
            cfg_hash,
        ));
        self.spell_sync.active_last_idx = Some(spell_key);
        self.spell_sync.active_dirty_since = None;
        self.spell_sync.active_grid_pending = false;
        self.spell_sync.grid_pending_vis = None;
        self.spell_sync.grid_key = Some((vis_hash, self.spellcheck.dict_rev(), cfg_hash));
    }
}

#[cfg(test)]
mod w14_6b_spell_tests {
    use super::*;
    use ass_core::{ScriptFile, parse_ass};
    use std::path::PathBuf;

    #[test]
    fn w21_spelling_apply_drops_missing_override_and_retries_the_saved_path() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        let profile = dir.path().join("settings.json");
        let install = |path: &std::path::Path, word: &str| {
            std::fs::create_dir(path).unwrap();
            std::fs::write(path.join("en_US.aff"), "").unwrap();
            std::fs::write(path.join("en_US.dic"), format!("1\n{word}\n")).unwrap();
        };

        let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
        app.settings_path = Some(profile.clone());
        app.shell.settings.spellcheck.enabled = true;
        app.shell.settings.spellcheck.user_dictionary = vec!["personalword".into()];
        let (tx, rx) = std::sync::mpsc::channel();
        app.spellcheck
            .set_on_results_ready(Some(std::sync::Arc::new(move || {
                let _ = tx.send(());
            })));
        let mut apply = |path: &std::path::Path| {
            app.shell.settings.spellcheck.dict_dir = Some(path.to_string_lossy().into_owned());
            app.notice = None;
            app.execute_command("app/prefs/applied").unwrap();
            app.flush_ui_state_save();
            assert_eq!(app.notice.is_some(), !path.is_dir());
            let saved =
                settings::AppSettings::load_json(&std::fs::read_to_string(&profile).unwrap())
                    .unwrap();
            assert_eq!(
                saved.spellcheck.dict_dir,
                app.shell.settings.spellcheck.dict_dir
            );

            // Wait for a checked line, not just the worker's directory-change notification.
            let text = "hello customalpha custombeta personalword";
            loop {
                app.spellcheck.poll_results();
                if let Some(spans) =
                    app.spellcheck
                        .get_or_queue_ready(0, text, &SpellLanguage::En, 0)
                {
                    break spans
                        .iter()
                        .map(|s| s.word.as_str())
                        .collect::<Vec<_>>()
                        .join(" ");
                }
                rx.recv_timeout(Duration::from_secs(5))
                    .expect("spellcheck result");
            }
        };
        install(&a, "customalpha");
        let first = apply(&a);
        let missing = apply(&b);
        install(&b, "custombeta");
        let retry = apply(&b);
        std::fs::rename(&b, dir.path().join("removed")).unwrap();
        let removed = apply(&b);
        install(&b, "customalpha");
        let recreated = apply(&b);
        assert_eq!(
            [first, missing, retry, removed, recreated],
            [
                "hello custombeta",
                "customalpha custombeta",
                "hello customalpha",
                "customalpha custombeta",
                "hello custombeta",
            ]
        );
    }

    #[test]
    fn w14_mode_b_spell_sync_tracks_second_sub_active_line_key_and_debounce_wait() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sec_path = dir.path().join("sec.ass");
        let main_raw = "[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Main zero\n";
        let sec_raw = "[Script Info]\nScriptType: v4.00+\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Sec zero\nDialogue: 0,0:00:02.00,0:00:03.00,Default,,0,0,0,,Sec one\nDialogue: 0,0:00:03.00,0:00:04.00,Default,,0,0,0,,Sec two wrdd\n";
        std::fs::write(&sec_path, sec_raw).expect("write sec");
        let mut app = EditorApp::new_without_demo_media(parse_ass(main_raw).value);
        app.open_second_subtitle(&sec_path).expect("open sec");
        app.shell.second_sub_ui.editable = true;
        if let Some(ref mut sec) = app.second_sub {
            sec.set_mode(second_sub::SecondSubMode::Editable);
            sec.set_edit_target(second_sub::EditTarget::Second);
            sec.doc.set_selection(Some(2), &[2]);
        }

        let (edit_second, target_idx, spell_key, raw) = app.active_spell_target(0);
        assert!(edit_second);
        assert_eq!(target_idx, 2);
        assert_eq!(spell_key, SECOND_KEY_BASE + 2);
        assert_eq!(raw, Some("Sec two wrdd"));

        // #74: next_debounce_wait returns Some(dur) while pending and None once elapsed.
        app.spell_sync.active_dirty_since = Some(SpellStamp::now(1_000_000));
        let wait = app.spell_sync.next_debounce_wait(1_000_000 + 10_000_000);
        assert!(wait.is_some());
        assert!(
            app.spell_sync
                .next_debounce_wait(1_000_000 + ACTIVE_TYPING_DEBOUNCE_NS + 1)
                .is_none()
        );
    }

    #[test]
    fn w14_map_spans_to_display_show_vs_simplify_and_hide_plus_visible_rows() {
        let raw = "{\\pos(10,20)}word wrap wrdd\\Nnext";
        let pos = raw.find("wrdd").expect("wrdd offset");
        let spans = vec![MisspelledSpan {
            start: pos,
            end: pos + 4,
            word: "wrdd".to_owned(),
            suggestions: Vec::new(),
            kind: spellcheck::SpanKind::Spelling,
        }];
        let mut out = Vec::new();
        EditorApp::map_spans_to_display(raw, raw, TagDisplayMode::Show, &spans, &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(&raw[out[0].range.start..out[0].range.end], "wrdd");

        let mut disp_simplify = String::new();
        let mut simplify_markers = Vec::new();
        ui_grid::format_grid_row_text(
            raw,
            &syntax_highlight::GridDisplayConfig {
                mode: TagDisplayMode::Simplify,
                ..syntax_highlight::GridDisplayConfig::default()
            },
            ui_grid::HiddenTagMarker::AegisubCircle,
            false,
            &mut disp_simplify,
            &mut simplify_markers,
        );
        assert_eq!(simplify_markers, vec![0]);
        let mut disp_hide = String::new();
        let mut hide_markers = Vec::new();
        ui_grid::format_grid_row_text(
            raw,
            &syntax_highlight::GridDisplayConfig {
                mode: TagDisplayMode::Hide,
                ..syntax_highlight::GridDisplayConfig::default()
            },
            ui_grid::HiddenTagMarker::None,
            false,
            &mut disp_hide,
            &mut hide_markers,
        );
        EditorApp::map_spans_to_display(
            raw,
            &disp_simplify,
            TagDisplayMode::Simplify,
            &spans,
            &mut out,
        );
        assert_eq!(out.len(), 1);
        assert_eq!(&disp_simplify[out[0].range.start..out[0].range.end], "wrdd");
        EditorApp::map_spans_to_display(raw, &disp_hide, TagDisplayMode::Hide, &spans, &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(&disp_hide[out[0].range.start..out[0].range.end], "wrdd");

        // #129: collect_visible_rows_into reads last_visible_range directly.
        let mut app = EditorApp::new_without_demo_media(ScriptFile::new_default());
        app.shell.grid.spell.visible_rows.clear();
        app.shell.grid.spell.last_visible_range = 10..15;
        let mut vis = Vec::new();
        app.collect_visible_rows_into(&mut vis);
        assert_eq!(vis, vec![10, 11, 12, 13, 14]);
        let _ = PathBuf::new();
    }

    #[test]
    fn w14_empty_and_whitespace_lines_skip_spell_queue_and_debounce() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        // 0-event script (ScriptFile::new_default) also skips without arming debounce.
        let mut empty_app = EditorApp::new_without_demo_media(ScriptFile::new_default());
        empty_app.sync_spellcheck(0, 0);
        assert!(empty_app.spell_sync.active_dirty_since.is_none());
        assert!(empty_app.spell_sync.next_debounce_wait(0).is_none());

        let mut app = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
        let woke = Arc::new(AtomicBool::new(false));
        let woke_cb = Arc::clone(&woke);
        app.spellcheck = spellcheck::AsyncSpellChecker::new_with_wakeup(
            spellcheck::SpellChecker::empty(),
            Arc::new(move || {
                woke_cb.store(true, Ordering::Release);
            }),
        );

        // Blank default line with ZeroClock (now_ns == 0) must not arm a repaint timer or queue work.
        app.shell.grid.spell.visible_rows = vec![0];
        app.sync_spellcheck(0, 0);
        assert!(app.spell_sync.active_dirty_since.is_none());
        assert!(app.spell_sync.next_debounce_wait(0).is_none());
        std::thread::sleep(Duration::from_millis(20));
        assert!(!app.spellcheck.poll_results());
        assert!(!woke.load(Ordering::Acquire));

        // Whitespace-only edit also skips spellcheck queueing and timers.
        app.shell
            .doc
            .commit(
                "whitespace line",
                ass_core::EditCommand::ModifyEventText {
                    index: 0,
                    before: String::new(),
                    after: "   \t  ".to_owned(),
                },
                document::CommitType::TEXT,
            )
            .expect("commit");
        app.sync_spellcheck(0, 0);
        assert!(app.spell_sync.active_dirty_since.is_none());
        assert!(app.spell_sync.next_debounce_wait(0).is_none());
        std::thread::sleep(Duration::from_millis(20));
        assert!(!app.spellcheck.poll_results());
        assert!(!woke.load(Ordering::Acquire));
    }

    #[test]
    fn h03_03_next_frame_repaint_and_lang_tone_cache_invalidation() {
        let mut script = EditorApp::default_untitled_script();
        script
            .ensure_events_section_mut()
            .push_event(ass_core::AssEvent::dialogue(
                ass_core::AssTime::from_cs(100),
                ass_core::AssTime::from_cs(200),
                "Xin chao the gioi",
            ));
        let mut app = EditorApp::new_without_demo_media(script);
        app.shell.settings.spellcheck.enabled = true;
        app.shell.settings.spellcheck.language = "vi".to_owned();
        app.shell.settings.spellcheck.tone_style = "new".to_owned();

        // Line switch arms SpellStamp::NextFrame -> needs_immediate_repaint() must be true!
        app.sync_spellcheck(1, 100);
        assert!(
            app.spell_sync.needs_immediate_repaint(),
            "line switch must request next-frame repaint"
        );
        // Switching language or tone invalidates active_key & grid_key immediately.
        app.flush_spellcheck_visible();
        let prev_active_key = app.spell_sync.active_key;
        let prev_grid_key = app.spell_sync.grid_key;
        app.shell.settings.spellcheck.tone_style = "old".to_owned();
        app.refresh_cfg();
        app.flush_spellcheck_visible();
        assert_ne!(app.spell_sync.active_key, prev_active_key);
        assert_ne!(app.spell_sync.grid_key, prev_grid_key);
    }

    #[test]
    fn opus_40_hash_lang_tone_distinguishes_custom_languages() {
        let tone = ToneStyle::Modern;
        let fr = hash_lang_tone(&SpellLanguage::Custom("fr_FR".to_owned()), tone);
        let de = hash_lang_tone(&SpellLanguage::Custom("de_DE".to_owned()), tone);
        assert_ne!(
            fr, de,
            "Opus #40: SpellLanguage::Custom inner string must contribute to hash_lang_tone"
        );
    }

    #[test]
    fn w19_h21_map_spans_to_display_handles_folded_extradata_prefixes_in_all_modes() {
        let cases = [
            "{=0}hello wrdd here",
            "{=0=1}hello wrdd here",
            "{=0}{=1}hello wrdd here",
            r"{=0}{\b1}hello wrdd here",
        ];
        for raw in cases {
            let pos = raw.find("wrdd").expect("wrdd offset");
            let spans = vec![MisspelledSpan {
                start: pos,
                end: pos + 4,
                word: "wrdd".to_owned(),
                suggestions: Vec::new(),
                kind: spellcheck::SpanKind::Spelling,
            }];
            for (mode, marker) in [
                (TagDisplayMode::Show, ui_grid::HiddenTagMarker::None),
                (
                    TagDisplayMode::Simplify,
                    ui_grid::HiddenTagMarker::AegisubCircle,
                ),
                (TagDisplayMode::Hide, ui_grid::HiddenTagMarker::None),
            ] {
                let mut disp = String::new();
                let mut markers = Vec::new();
                ui_grid::format_grid_row_text(
                    raw,
                    &syntax_highlight::GridDisplayConfig {
                        mode,
                        ..syntax_highlight::GridDisplayConfig::default()
                    },
                    marker,
                    false,
                    &mut disp,
                    &mut markers,
                );
                let mut out = Vec::new();
                EditorApp::map_spans_to_display(raw, &disp, mode, &spans, &mut out);
                assert_eq!(
                    out.len(),
                    1,
                    "H-21(2): expected 1 mapped span for raw={raw:?}, disp={disp:?}, mode={mode:?}"
                );
                assert_eq!(
                    &disp[out[0].range.start..out[0].range.end],
                    "wrdd",
                    "H-21(2): mapped span text mismatch for raw={raw:?}, mode={mode:?}"
                );
            }
        }

        // Also verify chained `{=0}{=1}` when a caller strips both prefixes in `Show` mode.
        let chained_raw = "{=0}{=1}hello wrdd here";
        let chained_pos = chained_raw.find("wrdd").expect("wrdd offset");
        let chained_spans = vec![MisspelledSpan {
            start: chained_pos,
            end: chained_pos + 4,
            word: "wrdd".to_owned(),
            suggestions: Vec::new(),
            kind: spellcheck::SpanKind::Spelling,
        }];
        let mut out = Vec::new();
        EditorApp::map_spans_to_display(
            chained_raw,
            "hello wrdd here",
            TagDisplayMode::Show,
            &chained_spans,
            &mut out,
        );
        assert_eq!(out.len(), 1);
        assert_eq!(
            &"hello wrdd here"[out[0].range.start..out[0].range.end],
            "wrdd"
        );
    }

    #[test]
    fn show_spell_spans_keep_literal_blocks_and_skip_clipped_words() {
        let raw = "{=1}{=2}{=literal}teh \u{0111} teh";
        let span = |start| MisspelledSpan {
            start,
            end: start + 3,
            word: "teh".to_owned(),
            suggestions: Vec::new(),
            kind: spellcheck::SpanKind::Spelling,
        };
        let spans = [
            span(raw.find("teh").unwrap()),
            span(raw.rfind("teh").unwrap()),
        ];
        let mut out = Vec::new();
        let display = "{=literal}teh \u{0111} t\u{2026}";
        EditorApp::map_spans_to_display(raw, display, TagDisplayMode::Show, &spans, &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].range, 10..13);
        EditorApp::map_spans_to_display(raw, raw, TagDisplayMode::Show, &spans, &mut out);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].range, 18..21);
    }

    #[test]
    fn w19_h21_folded_row_keeps_grid_spell_underlines_in_show_mode() {
        let mut script = ScriptFile::new_default();
        let sec = script.ensure_events_section_mut();
        sec.push_event(ass_core::AssEvent::dialogue(
            ass_core::AssTime::from_cs(0),
            ass_core::AssTime::from_cs(200),
            "{=1}hello zzzbadword".to_owned(),
        ));
        sec.push_event(ass_core::AssEvent::dialogue(
            ass_core::AssTime::from_cs(200),
            ass_core::AssTime::from_cs(400),
            "{=2}next line".to_owned(),
        ));
        let mut app = EditorApp::new_without_demo_media(script);
        app.shell.settings.spellcheck.enabled = true;
        app.shell.settings.spellcheck.language = "en".to_owned();
        app.shell.grid.display_cfg.mode = TagDisplayMode::Show;
        app.sync_ui_from_doc();
        app.shell.grid.spell.visible_rows = vec![0, 1];
        app.flush_spellcheck_visible();

        let disp0 = app.shell.grid.row_display_text(0).expect("row 0 display");
        assert_eq!(disp0, "hello zzzbadword");
        let row_spans = app.shell.grid.spell.row_spans(0);
        assert!(
            row_spans
                .iter()
                .any(|sp| disp0.get(sp.range.clone()) == Some("zzzbadword")),
            "H-21(2): folded line in Show mode must keep grid underline on zzzbadword, got {row_spans:?}"
        );
    }
}
