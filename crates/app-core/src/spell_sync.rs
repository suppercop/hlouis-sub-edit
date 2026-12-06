//! Per-frame glue between the off-thread [`spellcheck::AsyncSpellChecker`], the edit box and
//! the subtitle grid.
//!
//! An unchanged frame costs one `try_recv` and a handful of integer compares: grid rows are only
//! re-requested when they scroll into view, their text changes, or the dictionary / language /
//! tone-style revision changes, and rapid typing on the active line is debounced so background
//! spell-check work never contends with keystroke frames.

use crate::EditorApp;
use spellcheck::{MisspelledSpan, SpanKind, SpellLanguage, ToneStyle, to_nfc};
use std::ops::Range;
use std::time::{Duration, Instant};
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
}

/// Mutable bookkeeping owned by [`EditorApp`].
#[derive(Debug, Default)]
pub(crate) struct SpellSync {
    active_key: Option<(usize, u64, u64)>,
    active_last_idx: Option<usize>,
    active_dirty_since: Option<SpellStamp>,
    active_grid_pending: bool,
    grid_key: Option<(Range<usize>, u64)>,
    grid_pending_vis: Option<(Range<usize>, SpellStamp)>,
    cfg: Option<ResolvedCfg>,
    updated: Vec<usize>,
    dirty: Vec<usize>,
    span_buf: Vec<SpellSpan>,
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

#[inline]
fn is_spell_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '\'' || ch == '-'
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
        if has_karaoke_override_tag(raw) {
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
        let cfg = ResolvedCfg {
            non_text_rev,
            info_lang_src: info_lang.map(str::to_owned),
            info_tone_src: info_tone.map(str::to_owned),
            lang_src: sc.language.clone(),
            tone_src: sc.tone_style.clone(),
            lang: self.active_spell_language(),
            tone: self.active_tone_style(),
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

    /// Maps raw-ASS misspelled word spans onto the grid's stripped `display_text` on word
    /// boundaries so edit box and grid always share the exact same single source of truth (never
    /// checking override tags, drawings, or escape sequences, and never highlighting a substring
    /// inside a longer valid word).
    fn map_spans_to_display(display: &str, spans: &[MisspelledSpan], out: &mut Vec<SpellSpan>) {
        out.clear();
        if spans.is_empty() || display.is_empty() {
            return;
        }
        let mut cursor = 0usize;
        for s in spans {
            if s.word.is_empty() {
                continue;
            }
            let mut search = cursor;
            while search < display.len() {
                let Some(rel) = display[search..].find(&s.word) else {
                    break;
                };
                let start = search + rel;
                let end = start + s.word.len();
                let before_ok = display[..start]
                    .chars()
                    .next_back()
                    .is_none_or(|c| !is_spell_word_char(c));
                let after_ok = display[end..]
                    .chars()
                    .next()
                    .is_none_or(|c| !is_spell_word_char(c));
                if before_ok && after_ok {
                    out.push(SpellSpan {
                        range: start..end,
                        soft: s.kind == SpanKind::ToneStyle,
                    });
                    cursor = end;
                    break;
                }
                let step = display[start..].chars().next().map_or(1, char::len_utf8);
                search = start + step;
            }
        }
    }

    /// Requests / applies the spans of one grid row (keeps the previous spans while pending).
    fn refresh_grid_row(&mut self, row: usize, lang: &SpellLanguage) {
        let Some(raw) = self.shell.doc.effective_event_text(row) else {
            return;
        };
        if self.should_skip_row_spellcheck(row, raw) {
            self.shell.grid.spell.set_row(row, &[]);
            return;
        }
        let Some(spans) = self
            .spellcheck
            .get_or_queue_ready(GRID_KEY_BASE + row, raw, lang, 0)
        else {
            return;
        };
        let Some(disp) = self.shell.grid.row_display_text(row) else {
            return;
        };
        let buf = &mut self.spell_sync.span_buf;
        Self::map_spans_to_display(disp, spans, buf);
        self.shell.grid.spell.set_row(row, buf);
    }

    fn active_spell_target(&self, active_idx: usize) -> (bool, usize, usize, Option<String>) {
        let edit_second = crate::second_sub_bridge::edit_target_is_second(self);
        if edit_second && let Some(ref sec) = self.second_sub {
            let s_idx = sec.doc.active_line().unwrap_or(0);
            let raw = sec.doc.effective_event_text(s_idx).map(str::to_owned);
            (true, s_idx, SECOND_KEY_BASE + s_idx, raw)
        } else {
            let raw = self
                .shell
                .doc
                .effective_event_text(active_idx)
                .map(str::to_owned);
            (false, active_idx, active_idx, raw)
        }
    }

    fn should_skip_spell_for_target(&self, edit_second: bool, idx: usize, raw: &str) -> bool {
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

    fn sync_active_line_spell(&mut self, active_idx: usize, active_arrived: bool, now_ns: u64) {
        let edit_second = crate::second_sub_bridge::edit_target_is_second(self);
        let (target_idx, target_commit_id, spell_key) =
            if edit_second && let Some(ref sec) = self.second_sub {
                let s_idx = sec.doc.active_line().unwrap_or(0);
                (s_idx, sec.doc.commit_id(), SECOND_KEY_BASE + s_idx)
            } else {
                (active_idx, self.shell.doc.commit_id(), active_idx)
            };
        let key = (spell_key, target_commit_id, self.spellcheck.dict_rev());
        let switched_line = self.spell_sync.active_last_idx != Some(spell_key);
        let key_changed = self.spell_sync.active_key != Some(key);

        if !active_arrived && !key_changed && self.spell_sync.active_dirty_since.is_none() {
            return;
        }

        // Defer spellcheck work on rapid typing AND on immediate line-switch frame 0 so
        // selection clicks/arrows pay 0 us for spellcheck (stale underlines are cleared at once
        // and the background check runs on the next frame).
        if !active_arrived && key_changed {
            self.spell_sync.active_key = Some(key);
            self.spell_sync.active_last_idx = Some(spell_key);
            self.spell_sync.active_grid_pending = !edit_second;
            if !self.shell.editbox.spell_errors.is_empty() {
                self.shell.editbox.spell_errors.clear();
            }
            self.shell.editbox.spell_errors_key = None;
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
        let (_, _, _, target_raw) = self.active_spell_target(active_idx);
        let Some(raw_text) = target_raw else {
            self.shell.editbox.spell_errors.clear();
            self.shell.editbox.spell_errors_key = None;
            self.spell_sync.cfg = Some(cfg);
            self.spell_sync.active_key = Some(key);
            self.spell_sync.active_last_idx = Some(spell_key);
            return;
        };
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
                .get_or_queue(spell_key, &raw_text, &cfg.lang, 5);
            let out = &mut self.shell.editbox.spell_errors;
            out.clear();
            out.extend(spans.iter().map(to_info));
            self.shell.editbox.spell_errors_key = Some((target_idx, text_hash));
            // Mirror the exact same checked spans into the active grid row so edit box & grid never disagree.
            if !edit_second && let Some(disp) = self.shell.grid.row_display_text(target_idx) {
                let buf = &mut self.spell_sync.span_buf;
                Self::map_spans_to_display(disp, spans, buf);
                self.shell.grid.spell.set_row(target_idx, buf);
            }
        }
        self.spell_sync.cfg = Some(cfg);
        self.spell_sync.active_key = Some(key);
        self.spell_sync.active_last_idx = Some(spell_key);
    }

    fn sync_grid_spell(&mut self, active_idx: usize, now_ns: u64) {
        let Some(cfg) = self.spell_sync.cfg.take() else {
            return;
        };
        self.sync_grid_spell_with(&cfg.lang, active_idx, now_ns);
        self.spell_sync.cfg = Some(cfg);
    }

    fn sync_grid_spell_with(&mut self, lang: &SpellLanguage, active_idx: usize, now_ns: u64) {
        let vis = self.shell.grid.spell.last_visible_range.clone();
        let all_dirty = self.shell.grid.spell.take_all_dirty();
        let mut dirty = std::mem::take(&mut self.spell_sync.dirty);
        dirty.clear();
        self.shell.grid.spell.take_dirty_rows(&mut dirty);
        if vis.is_empty() {
            self.spell_sync.dirty = dirty;
            return;
        }
        let defer_active = self.spell_sync.active_dirty_since.is_some();
        if !defer_active && self.spell_sync.active_grid_pending {
            self.spell_sync.active_grid_pending = false;
            if vis.contains(&active_idx) {
                self.refresh_grid_row(active_idx, lang);
            }
        }
        let grid_key = (vis.clone(), self.spellcheck.dict_rev());
        let viewport_changed = self.spell_sync.grid_key.as_ref() != Some(&grid_key);
        if all_dirty || (viewport_changed && self.spell_sync.grid_key.is_none()) {
            self.spell_sync.grid_pending_vis = None;
            for row in vis.clone() {
                if defer_active && row == active_idx {
                    continue;
                }
                self.refresh_grid_row(row, lang);
            }
            self.spell_sync.grid_key = Some(grid_key);
        } else if viewport_changed {
            // Debounce scroll viewport changes so rapid scrolling / jumps do not flood the worker.
            let ready = match &self.spell_sync.grid_pending_vis {
                Some((pending_vis, since)) if *pending_vis == vis => {
                    since.elapsed_at_least(now_ns, GRID_SCROLL_DEBOUNCE_NS, GRID_SCROLL_DEBOUNCE)
                }
                _ => {
                    self.spell_sync.grid_pending_vis = Some((vis.clone(), SpellStamp::now(now_ns)));
                    false
                }
            };
            if ready {
                self.spell_sync.grid_pending_vis = None;
                for row in vis.clone() {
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
            return;
        }
        self.refresh_cfg();
        let mut updated = std::mem::take(&mut self.spell_sync.updated);
        updated.clear();
        let arrived = self.spellcheck.poll_results_collect(&mut updated);
        let active_arrived = arrived
            && (updated.contains(&active_idx) || updated.contains(&(SECOND_KEY_BASE + active_idx)));
        self.spell_sync.updated = updated;
        self.sync_active_line_spell(active_idx, active_arrived, now_ns);
        self.sync_grid_spell(active_idx, now_ns);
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
        let Some(lang) = self.spell_sync.cfg.as_ref().map(|c| c.lang.clone()) else {
            return;
        };
        let active_idx = self.shell.doc.active_line().unwrap_or(0);
        if let Some(raw_text) = self
            .shell
            .doc
            .effective_event_text(active_idx)
            .map(str::to_owned)
        {
            let text_hash = ui_editbox::spell_text_hash(&raw_text);
            if self.should_skip_row_spellcheck(active_idx, &raw_text) {
                self.shell.editbox.spell_errors.clear();
                self.shell.editbox.spell_errors_key = Some((active_idx, text_hash));
                self.shell.grid.spell.set_row(active_idx, &[]);
            } else {
                let spans = self
                    .spellcheck
                    .check_sync_cached(active_idx, &raw_text, &lang, 5);
                self.shell.editbox.spell_errors = spans.iter().map(to_info).collect();
                self.shell.editbox.spell_errors_key = Some((active_idx, text_hash));
            }
        } else {
            self.shell.editbox.spell_errors.clear();
            self.shell.editbox.spell_errors_key = None;
        }

        let vis = self.shell.grid.spell.last_visible_range.clone();
        let range = if vis.is_empty() {
            0..self.shell.grid.model.row_count().min(32)
        } else {
            vis
        };
        for row in range.clone() {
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
            Self::map_spans_to_display(&disp, row_spans, buf);
            self.shell.grid.spell.set_row(row, buf);
        }
        self.spell_sync.active_key = Some((
            active_idx,
            self.shell.doc.commit_id(),
            self.spellcheck.dict_rev(),
        ));
        self.spell_sync.active_last_idx = Some(active_idx);
        self.spell_sync.active_dirty_since = None;
        self.spell_sync.active_grid_pending = false;
        self.spell_sync.grid_pending_vis = None;
        self.spell_sync.grid_key = Some((range, self.spellcheck.dict_rev()));
    }
}
