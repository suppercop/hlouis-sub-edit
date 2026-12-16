//! 1-indexed Aegisub `subtitles` Lua `UserData` proxy (`subs`) and index translation.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use ass_core::model::DEFAULT_EVENT_FORMAT;
use ass_core::serializer::inherit_opaque_event_columns;
use ass_core::{
    AssEvent, AssStyle, AssTime, EventEntry, EventKind, KeyValueEntry, ScriptFile, StyleEntry,
};
use mlua::{Lua, MetaMethod, Table, UserData, UserDataMethods, Value, Variadic};

use crate::error::AutomationError;

/// Maximum batch size for `subs.append` / `subs.delete` / returned selection tables.
pub(crate) const MAX_SUBS_BATCH: usize = 500_000;

/// Stored `[Script Info]` entry alongside whether it was modified inside Lua.
#[derive(Debug, Clone)]
pub(crate) struct InfoRow {
    pub key: String,
    pub value: String,
    pub original_entry_idx: Option<usize>,
    pub dirty: bool,
}

/// Stored `[V4+ Styles]` entry alongside dirty state for lossless cache preservation.
#[derive(Debug, Clone)]
pub(crate) struct StyleRow {
    pub style: AssStyle,
    pub dirty: bool,
}

/// Stored `[Events]` entry either referencing the immutable baseline by 0-based index (COW)
/// or indexing into `SubsState::edited_events` (packed to 8 bytes so large-script slot arrays
/// stay L2-cache resident).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EventSlot {
    Baseline(u32),
    Edited(u32),
}

const _: () = assert!(std::mem::size_of::<EventSlot>() == 8);

/// Logical row kind for appending or replacing in `SubsState`.
#[derive(Debug, Clone)]
enum ParsedLuaLine {
    Info { key: String, value: String },
    Style(AssStyle),
    Event(AssEvent),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EventColumnMode {
    Canonical,
    PreserveOpaque,
}

/// Mutable subtitle buffer backing Aegisub's 1-indexed `subs` object during a macro run.
#[derive(Debug, Clone)]
pub struct SubsState {
    baseline: Arc<ScriptFile>,
    info: Vec<InfoRow>,
    styles: Vec<StyleRow>,
    baseline_event_count: usize,
    event_columns: EventColumnMode,
    events: Option<Vec<EventSlot>>,
    edited_events: Vec<AssEvent>,
    info_deleted_or_reordered: bool,
    styles_deleted_or_reordered: bool,
    events_deleted_or_reordered: bool,
}

impl SubsState {
    /// Creates an isolated editable subtitle snapshot from `script`.
    #[must_use]
    pub fn from_script(script: &ScriptFile) -> Self {
        Self::from_shared_script(Arc::new(script.clone()))
    }

    /// Creates an isolated editable subtitle snapshot sharing `script` via copy-on-write [`Arc`].
    #[must_use]
    pub fn from_shared_script(script: Arc<ScriptFile>) -> Self {
        let info = script.script_info().map_or_else(Vec::new, |sec| {
            sec.entries
                .iter()
                .enumerate()
                .filter_map(|(entry_idx, e)| match e {
                    KeyValueEntry::KeyValue { key, value, .. } => Some(InfoRow {
                        key: key.clone(),
                        value: value.clone(),
                        original_entry_idx: Some(entry_idx),
                        dirty: false,
                    }),
                    _ => None,
                })
                .collect()
        });

        let styles = script
            .styles()
            .map(|s| StyleRow {
                style: s.clone(),
                dirty: false,
            })
            .collect();

        let event_section = script.events_section();
        let baseline_event_count =
            event_section.map_or(0, ass_core::model::EventsSection::event_count);
        let event_columns = if event_section.is_some_and(|section| {
            !section
                .format
                .iter()
                .map(String::as_str)
                .eq(DEFAULT_EVENT_FORMAT.iter().copied())
        }) {
            EventColumnMode::PreserveOpaque
        } else {
            EventColumnMode::Canonical
        };

        Self {
            baseline: script,
            info,
            styles,
            baseline_event_count,
            event_columns,
            events: None,
            edited_events: Vec::new(),
            info_deleted_or_reordered: false,
            styles_deleted_or_reordered: false,
            events_deleted_or_reordered: false,
        }
    }

    #[inline]
    fn events_len(&self) -> usize {
        self.events
            .as_ref()
            .map_or(self.baseline_event_count, Vec::len)
    }

    #[inline]
    fn ensure_events_materialized(&mut self) {
        if self.events.is_none() {
            let count = self.baseline_event_count;
            let slots = (0..count)
                .map(|i| EventSlot::Baseline(u32::try_from(i).unwrap_or(u32::MAX)))
                .collect();
            self.events = Some(slots);
        }
    }

    #[inline]
    fn push_edited_event(&mut self, ev: AssEvent) -> EventSlot {
        let idx = u32::try_from(self.edited_events.len()).unwrap_or(u32::MAX);
        self.edited_events.push(ev);
        EventSlot::Edited(idx)
    }

    #[inline]
    fn event_at(&self, e_idx: usize) -> Option<&AssEvent> {
        let Some(events) = &self.events else {
            if e_idx >= self.baseline_event_count {
                return None;
            }
            return self.baseline.events_section()?.get_event(e_idx);
        };
        match *events.get(e_idx)? {
            EventSlot::Baseline(orig_idx) => self
                .baseline
                .events_section()
                .and_then(|s| s.get_event(orig_idx as usize)),
            EventSlot::Edited(edit_idx) => self.edited_events.get(edit_idx as usize),
        }
    }

    #[inline]
    pub(crate) fn info_rows(&self) -> &[InfoRow] {
        &self.info
    }

    #[inline]
    pub(crate) fn style_rows(&self) -> &[StyleRow] {
        &self.styles
    }

    fn margin_v_at(&self, idx1: usize) -> Option<i64> {
        let idx0 = idx1.checked_sub(1)?;
        if idx0 < self.info.len() {
            return None;
        }
        let s_idx = idx0 - self.info.len();
        if s_idx < self.styles.len() {
            return Some(i64::from(self.styles[s_idx].style.margin_v()));
        }
        let e_idx = s_idx - self.styles.len();
        self.event_at(e_idx).map(|ev| i64::from(ev.margin_v()))
    }

    /// Number of exposed lines (`#subs`), ordered `[Script Info]` -> `[V4+ Styles]` -> `[Events]`.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.info.len() + self.styles.len() + self.events_len()
    }

    /// Returns true if the buffer has zero rows.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Header offset before event lines (`info.len() + styles.len()`).
    #[inline]
    #[must_use]
    pub fn event_offset(&self) -> usize {
        self.info.len() + self.styles.len()
    }

    /// Translates 0-based event selection and active event into 1-based Lua `subs` indices.
    #[must_use]
    pub fn events_to_lua_selection(
        &self,
        selected_events: &[usize],
        active_event: Option<usize>,
    ) -> (Vec<usize>, Option<usize>) {
        let offset = self.event_offset();
        let ev_count = self.events_len();
        let sel = selected_events
            .iter()
            .copied()
            .filter(|&i| i < ev_count)
            .map(|i| offset + i + 1)
            .collect();
        let act = active_event
            .filter(|&i| i < ev_count)
            .map(|i| offset + i + 1);
        (sel, act)
    }

    /// Translates 1-based Lua `subs` selection indices back into 0-based event indices.
    #[must_use]
    pub fn lua_to_events_selection(
        &self,
        lua_sel: &[isize],
        lua_act: Option<isize>,
    ) -> (Option<Vec<usize>>, Option<usize>) {
        self.lua_opt_to_events_selection((!lua_sel.is_empty()).then_some(lua_sel), lua_act)
    }

    /// Distinguishes returned empty selection `{}` (`Some(vec![])`) from omitted/`nil` (`None`).
    #[must_use]
    pub(crate) fn lua_opt_to_events_selection(
        &self,
        lua_sel: Option<&[isize]>,
        lua_act: Option<isize>,
    ) -> (Option<Vec<usize>>, Option<usize>) {
        let offset = self.event_offset();
        let ev_count = self.events_len();
        let translate = |idx1: isize| -> Option<usize> {
            if idx1 <= 0 {
                return None;
            }
            let z = (idx1 - 1).cast_unsigned();
            let ev_idx = z.checked_sub(offset)?;
            (ev_idx < ev_count).then_some(ev_idx)
        };
        let sel = lua_sel.map(|items| {
            let mut out: Vec<usize> = items.iter().copied().filter_map(translate).collect();
            out.sort_unstable();
            out.dedup();
            out
        });
        let act = lua_act.and_then(translate);
        (sel, act)
    }

    /// Materializes edited rows back into a complete `ScriptFile` preserving untouched sections/lines.
    #[must_use]
    pub fn into_script(self) -> ScriptFile {
        let info_dirty = self.info_deleted_or_reordered || self.info.iter().any(|r| r.dirty);
        let styles_dirty = self.styles_deleted_or_reordered || self.styles.iter().any(|r| r.dirty);
        let events_dirty = self.events_deleted_or_reordered || !self.edited_events.is_empty();

        if !info_dirty && !styles_dirty && !events_dirty {
            return Arc::try_unwrap(self.baseline).unwrap_or_else(|arc| (*arc).clone());
        }

        let mut script = Arc::try_unwrap(self.baseline).unwrap_or_else(|arc| (*arc).clone());

        // Apply [Script Info] edits back to baseline.
        if info_dirty {
            let info_sec = script.ensure_script_info_mut();
            if self.info_deleted_or_reordered {
                let mut rebuilt = Vec::with_capacity(self.info.len() + 2);
                for entry in &info_sec.entries {
                    if matches!(entry, KeyValueEntry::Comment(_) | KeyValueEntry::Raw(_)) {
                        rebuilt.push(entry.clone());
                    }
                }
                for row in &self.info {
                    rebuilt.push(KeyValueEntry::KeyValue {
                        key: row.key.clone(),
                        separator: ": ".to_owned(),
                        value: row.value.clone(),
                    });
                }
                rebuilt.push(KeyValueEntry::Blank);
                info_sec.entries = rebuilt;
            } else {
                for row in &self.info {
                    if row.dirty {
                        if let Some(idx) = row.original_entry_idx
                            && let Some(KeyValueEntry::KeyValue { key, value, .. }) =
                                info_sec.entries.get_mut(idx)
                        {
                            row.key.clone_into(key);
                            row.value.clone_into(value);
                        } else {
                            info_sec.set(row.key.clone(), row.value.clone());
                        }
                    }
                }
            }
        }

        // Apply [V4+ Styles] edits back to baseline.
        if styles_dirty {
            let styles_sec = script.ensure_styles_section_mut();
            let mut preserved_comments = Vec::new();
            for entry in &styles_sec.entries {
                if matches!(entry, StyleEntry::Comment(_) | StyleEntry::Raw(_)) {
                    preserved_comments.push(entry.clone());
                }
            }
            let mut entries = preserved_comments;
            entries.extend(
                self.styles
                    .into_iter()
                    .map(|r| StyleEntry::Style(Box::new(r.style))),
            );
            entries.push(StyleEntry::Blank);
            styles_sec.entries = entries;
        }

        // Apply [Events] edits cleanly.
        if events_dirty && let Some(events) = self.events {
            Self::apply_events_edits(
                &mut script,
                self.events_deleted_or_reordered,
                events,
                self.edited_events,
            );
        }

        script
    }

    fn apply_events_edits(
        script: &mut ScriptFile,
        deleted_or_reordered: bool,
        events: Vec<EventSlot>,
        mut edited_events: Vec<AssEvent>,
    ) {
        let take_edited = |edited: &mut [AssEvent], edit_idx: u32| -> AssEvent {
            edited.get_mut(edit_idx as usize).map_or_else(
                || AssEvent::dialogue(AssTime::from_cs(0), AssTime::from_cs(0), ""),
                |src| {
                    std::mem::replace(
                        src,
                        AssEvent::dialogue(AssTime::from_cs(0), AssTime::from_cs(0), ""),
                    )
                },
            )
        };
        let events_sec = script.ensure_events_section_mut();
        if deleted_or_reordered {
            let comments: Vec<EventEntry> = events_sec
                .entries()
                .iter()
                .filter(|e| matches!(e, EventEntry::Comment(_) | EventEntry::Raw(_)))
                .cloned()
                .collect();
            let mut new_entries = comments;
            new_entries.reserve(events.len());
            for slot in events {
                let ev = match slot {
                    EventSlot::Baseline(orig_idx) => {
                        events_sec.get_event_mut(orig_idx as usize).map_or_else(
                            || AssEvent::dialogue(AssTime::from_cs(0), AssTime::from_cs(0), ""),
                            |dst| {
                                std::mem::replace(
                                    dst,
                                    AssEvent::dialogue(
                                        AssTime::from_cs(0),
                                        AssTime::from_cs(0),
                                        "",
                                    ),
                                )
                            },
                        )
                    }
                    EventSlot::Edited(edit_idx) => take_edited(&mut edited_events, edit_idx),
                };
                new_entries.push(EventEntry::Event(ev));
            }
            events_sec.set_entries(new_entries);
        } else if let Some(entries) = events_sec.entries_mut_dense() {
            for (idx, slot) in events.into_iter().enumerate() {
                if let EventSlot::Edited(edit_idx) = slot
                    && let Some(EventEntry::Event(dst)) = entries.get_mut(idx)
                {
                    *dst = take_edited(&mut edited_events, edit_idx);
                }
            }
        } else {
            for (idx, slot) in events.into_iter().enumerate() {
                if let EventSlot::Edited(edit_idx) = slot
                    && let Some(dst) = events_sec.get_event_mut(idx)
                {
                    *dst = take_edited(&mut edited_events, edit_idx);
                }
            }
        }
    }

    fn get_lua_line_with_mt(
        &self,
        lua: &Lua,
        idx1: isize,
        event_mt: Option<Table>,
    ) -> mlua::Result<Value> {
        if idx1 <= 0 {
            return Ok(Value::Nil);
        }
        let idx0 = (idx1 - 1).cast_unsigned();
        if idx0 < self.info.len() {
            let row = &self.info[idx0];
            let tbl = lua.create_table_with_capacity(0, 5)?;
            tbl.raw_set("class", "info")?;
            tbl.raw_set("section", "[Script Info]")?;
            tbl.raw_set("key", row.key.as_str())?;
            tbl.raw_set("value", row.value.as_str())?;
            tbl.raw_set("raw", format!("{}: {}", row.key, row.value))?;
            return Ok(Value::Table(tbl));
        }
        let s_idx = idx0 - self.info.len();
        if s_idx < self.styles.len() {
            return style_to_lua(lua, &self.styles[s_idx].style);
        }
        let e_idx = s_idx - self.styles.len();
        if let Some(ev) = self.event_at(e_idx) {
            return event_to_lua(lua, ev, event_mt);
        }
        Ok(Value::Nil)
    }

    fn replace_line(&mut self, idx1: usize, parsed: ParsedLuaLine) -> Result<(), AutomationError> {
        let idx0 = idx1 - 1;
        if idx0 < self.info.len() {
            match parsed {
                ParsedLuaLine::Info { key, value } => {
                    let row = &mut self.info[idx0];
                    row.key = key;
                    row.value = value;
                    row.dirty = true;
                    return Ok(());
                }
                _ => {
                    return Err(AutomationError::SubsError(format!(
                        "cannot replace [Script Info] line {idx1} with a different line class"
                    )));
                }
            }
        }
        let s_idx = idx0 - self.info.len();
        if s_idx < self.styles.len() {
            match parsed {
                ParsedLuaLine::Style(style) => {
                    self.styles[s_idx] = StyleRow { style, dirty: true };
                    return Ok(());
                }
                _ => {
                    return Err(AutomationError::SubsError(format!(
                        "cannot replace [V4+ Styles] line {idx1} with a different line class"
                    )));
                }
            }
        }
        let e_idx = s_idx - self.styles.len();
        if e_idx < self.events_len() {
            match parsed {
                ParsedLuaLine::Event(mut ev) => {
                    if self.event_columns == EventColumnMode::PreserveOpaque
                        && let Some(original) = self.event_at(e_idx)
                    {
                        inherit_opaque_event_columns(original, &mut ev);
                    }
                    self.ensure_events_materialized();
                    if let Some(events) = &self.events
                        && let EventSlot::Edited(edit_idx) = events[e_idx]
                        && let Some(dst) = self.edited_events.get_mut(edit_idx as usize)
                    {
                        *dst = ev;
                        return Ok(());
                    }
                    let slot = self.push_edited_event(ev);
                    if let Some(events) = &mut self.events {
                        events[e_idx] = slot;
                    }
                    return Ok(());
                }
                _ => {
                    return Err(AutomationError::SubsError(format!(
                        "cannot replace [Events] line {idx1} with a different line class"
                    )));
                }
            }
        }
        Err(AutomationError::SubsError(format!(
            "line index {idx1} out of range (1..={})",
            self.len()
        )))
    }

    fn append_line(&mut self, parsed: ParsedLuaLine) {
        match parsed {
            ParsedLuaLine::Info { key, value } => {
                self.info_deleted_or_reordered = true;
                self.info.push(InfoRow {
                    key,
                    value,
                    original_entry_idx: None,
                    dirty: true,
                });
            }
            ParsedLuaLine::Style(style) => {
                self.styles_deleted_or_reordered = true;
                self.styles.push(StyleRow { style, dirty: true });
            }
            ParsedLuaLine::Event(event) => {
                self.events_deleted_or_reordered = true;
                self.ensure_events_materialized();
                let slot = self.push_edited_event(event);
                if let Some(events) = &mut self.events {
                    events.push(slot);
                }
            }
        }
    }

    fn insert_before(&mut self, idx1: usize, parsed: ParsedLuaLine) -> Result<(), AutomationError> {
        let total = self.len();
        if idx1 == 0 || idx1 > total + 1 {
            return Err(AutomationError::SubsError(format!(
                "insert index {idx1} out of range (1..={})",
                total + 1
            )));
        }
        if idx1 == total + 1 {
            self.append_line(parsed);
            return Ok(());
        }
        let idx0 = idx1 - 1;
        match parsed {
            ParsedLuaLine::Info { key, value } => {
                let pos = idx0.min(self.info.len());
                self.info_deleted_or_reordered = true;
                self.info.insert(
                    pos,
                    InfoRow {
                        key,
                        value,
                        original_entry_idx: None,
                        dirty: true,
                    },
                );
            }
            ParsedLuaLine::Style(style) => {
                let pos = idx0.saturating_sub(self.info.len()).min(self.styles.len());
                self.styles_deleted_or_reordered = true;
                self.styles.insert(pos, StyleRow { style, dirty: true });
            }
            ParsedLuaLine::Event(event) => {
                let pos = idx0
                    .saturating_sub(self.event_offset())
                    .min(self.events_len());
                self.events_deleted_or_reordered = true;
                self.ensure_events_materialized();
                let slot = self.push_edited_event(event);
                if let Some(events) = &mut self.events {
                    events.insert(pos, slot);
                }
            }
        }
        Ok(())
    }

    fn insert_many_before(
        &mut self,
        base_idx1: usize,
        parsed_lines: Vec<ParsedLuaLine>,
    ) -> Result<(), AutomationError> {
        let total = self.len();
        if base_idx1 == 0 || base_idx1 > total + 1 {
            return Err(AutomationError::SubsError(format!(
                "insert index {base_idx1} out of range (1..={})",
                total + 1
            )));
        }
        if parsed_lines.is_empty() {
            return Ok(());
        }
        let idx0 = base_idx1 - 1;
        let info_pos = idx0.min(self.info.len());
        let style_pos = idx0.saturating_sub(self.info.len()).min(self.styles.len());
        let event_pos = idx0
            .saturating_sub(self.event_offset())
            .min(self.events_len());

        let mut info_batch = Vec::new();
        let mut style_batch = Vec::new();
        let mut event_batch = Vec::new();
        for parsed in parsed_lines {
            match parsed {
                ParsedLuaLine::Info { key, value } => info_batch.push(InfoRow {
                    key,
                    value,
                    original_entry_idx: None,
                    dirty: true,
                }),
                ParsedLuaLine::Style(style) => style_batch.push(StyleRow { style, dirty: true }),
                ParsedLuaLine::Event(event) => {
                    self.ensure_events_materialized();
                    event_batch.push(self.push_edited_event(event));
                }
            }
        }
        if !info_batch.is_empty() {
            self.info_deleted_or_reordered = true;
            self.info.splice(info_pos..info_pos, info_batch);
        }
        if !style_batch.is_empty() {
            self.styles_deleted_or_reordered = true;
            self.styles.splice(style_pos..style_pos, style_batch);
        }
        if !event_batch.is_empty() {
            self.events_deleted_or_reordered = true;
            self.ensure_events_materialized();
            if let Some(events) = &mut self.events {
                events.splice(event_pos..event_pos, event_batch);
            }
        }
        Ok(())
    }

    fn delete_indices(&mut self, mut indices1: Vec<usize>) -> Result<(), AutomationError> {
        let total = self.len();
        for &idx1 in &indices1 {
            if idx1 == 0 || idx1 > total {
                return Err(AutomationError::SubsError(format!(
                    "delete index {idx1} out of range (1..={total})"
                )));
            }
        }
        if indices1.is_empty() {
            return Ok(());
        }
        indices1.sort_unstable();
        indices1.dedup();

        let info_len = self.info.len();
        let styles_len = self.styles.len();
        let info_end = info_len;
        let styles_end = info_len + styles_len;

        let split_info = indices1.partition_point(|&idx1| idx1 - 1 < info_end);
        let split_styles = indices1.partition_point(|&idx1| idx1 - 1 < styles_end);
        let (info_del, rest) = indices1.split_at(split_info);
        let (styles_del, events_del) = rest.split_at(split_styles - split_info);

        if !info_del.is_empty() {
            retain_excluding_sorted(&mut self.info, 0, info_del);
            self.info_deleted_or_reordered = true;
        }
        if !styles_del.is_empty() {
            retain_excluding_sorted(&mut self.styles, info_len, styles_del);
            self.styles_deleted_or_reordered = true;
        }
        if !events_del.is_empty() {
            if let Some(events) = &mut self.events {
                retain_excluding_sorted(events, styles_end, events_del);
            } else {
                let count = self.baseline_event_count;
                let mut filtered = Vec::with_capacity(count.saturating_sub(events_del.len()));
                let mut cursor = 0usize;
                for orig_idx in 0..count {
                    let cur_idx1 = styles_end + orig_idx + 1;
                    while cursor < events_del.len() && events_del[cursor] < cur_idx1 {
                        cursor += 1;
                    }
                    if cursor < events_del.len() && events_del[cursor] == cur_idx1 {
                        cursor += 1;
                    } else {
                        filtered.push(EventSlot::Baseline(
                            u32::try_from(orig_idx).unwrap_or(u32::MAX),
                        ));
                    }
                }
                self.events = Some(filtered);
            }
            self.events_deleted_or_reordered = true;
        }
        Ok(())
    }

    fn delete_range(&mut self, first1: usize, last1: usize) -> Result<(), AutomationError> {
        if first1 == 0 {
            return Err(AutomationError::SubsError(
                "deleterange start index must be >= 1".to_owned(),
            ));
        }
        if first1 > last1 {
            return Ok(());
        }
        let total = self.len();
        if last1 > total {
            return Err(AutomationError::SubsError(format!(
                "deleterange end index {last1} exceeds #subs ({total})"
            )));
        }

        let start0 = first1 - 1;
        let end0 = last1;
        let info_len = self.info.len();
        let styles_len = self.styles.len();
        let events_len = self.events_len();

        let info_s = start0.min(info_len);
        let info_e = end0.min(info_len);
        if info_s < info_e {
            self.info.drain(info_s..info_e);
            self.info_deleted_or_reordered = true;
        }

        let style_s = start0.saturating_sub(info_len).min(styles_len);
        let style_e = end0.saturating_sub(info_len).min(styles_len);
        if style_s < style_e {
            self.styles.drain(style_s..style_e);
            self.styles_deleted_or_reordered = true;
        }

        let event_base = info_len + styles_len;
        let event_s = start0.saturating_sub(event_base).min(events_len);
        let event_e = end0.saturating_sub(event_base).min(events_len);
        if event_s < event_e {
            if let Some(events) = &mut self.events {
                events.drain(event_s..event_e);
            } else {
                let kept = events_len - (event_e - event_s);
                let mut filtered = Vec::with_capacity(kept);
                filtered.extend(
                    (0..event_s).map(|i| EventSlot::Baseline(u32::try_from(i).unwrap_or(u32::MAX))),
                );
                filtered.extend(
                    (event_e..events_len)
                        .map(|i| EventSlot::Baseline(u32::try_from(i).unwrap_or(u32::MAX))),
                );
                self.events = Some(filtered);
            }
            self.events_deleted_or_reordered = true;
        }

        Ok(())
    }
}

#[inline]
fn retain_excluding_sorted<T>(vec: &mut Vec<T>, base0: usize, sorted_1based: &[usize]) {
    let mut cursor = 0usize;
    let mut vec_idx = 0usize;
    vec.retain(|_| {
        let cur_idx1 = base0 + vec_idx + 1;
        vec_idx += 1;
        while cursor < sorted_1based.len() && sorted_1based[cursor] < cur_idx1 {
            cursor += 1;
        }
        if cursor < sorted_1based.len() && sorted_1based[cursor] == cur_idx1 {
            cursor += 1;
            false
        } else {
            true
        }
    });
}

fn event_to_lua(lua: &Lua, ev: &AssEvent, event_mt: Option<Table>) -> mlua::Result<Value> {
    let tbl = lua.create_table_with_capacity(0, 15)?;
    tbl.raw_set("class", "dialogue")?;
    tbl.raw_set("section", "[Events]")?;
    tbl.raw_set("comment", ev.kind() == EventKind::Comment)?;
    tbl.raw_set("layer", ev.layer())?;
    tbl.raw_set(
        "start_time",
        i64::try_from(ev.start().as_ms()).unwrap_or(i64::MAX),
    )?;
    tbl.raw_set(
        "end_time",
        i64::try_from(ev.end().as_ms()).unwrap_or(i64::MAX),
    )?;
    tbl.raw_set("style", ev.style())?;
    tbl.raw_set("actor", ev.name())?;
    tbl.raw_set("margin_l", ev.margin_l())?;
    tbl.raw_set("margin_r", ev.margin_r())?;
    tbl.raw_set("margin_t", ev.margin_v())?;
    tbl.raw_set("margin_b", ev.margin_v())?;
    tbl.raw_set("margin_v", ev.margin_v())?;
    tbl.raw_set("effect", ev.effect())?;
    tbl.raw_set("text", ev.text())?;
    if let Some(mt) = event_mt {
        let _ = tbl.set_metatable(Some(mt));
    }
    Ok(Value::Table(tbl))
}

pub(crate) fn style_to_lua(lua: &Lua, st: &AssStyle) -> mlua::Result<Value> {
    let tbl = lua.create_table_with_capacity(0, 27)?;
    tbl.raw_set("class", "style")?;
    tbl.raw_set("section", "[V4+ Styles]")?;
    tbl.raw_set("name", st.name())?;
    tbl.raw_set("fontname", st.fontname())?;
    tbl.raw_set("fontsize", st.fontsize())?;
    tbl.raw_set("color1", st.primary_colour())?;
    tbl.raw_set("color2", st.secondary_colour())?;
    tbl.raw_set("color3", st.outline_colour())?;
    tbl.raw_set("color4", st.back_colour())?;
    let bold_w = st.bold();
    tbl.raw_set("bold", ass_bold_is_on(bold_w))?;
    if bold_w != 0 && bold_w != -1 {
        tbl.raw_set("__bold_weight", bold_w)?;
    }
    tbl.raw_set("italic", st.italic() != 0)?;
    tbl.raw_set("underline", st.underline() != 0)?;
    tbl.raw_set("strikeout", st.strike_out() != 0)?;
    tbl.raw_set("scale_x", st.scale_x())?;
    tbl.raw_set("scale_y", st.scale_y())?;
    tbl.raw_set("spacing", st.spacing())?;
    tbl.raw_set("angle", st.angle())?;
    tbl.raw_set("borderstyle", st.border_style())?;
    tbl.raw_set("outline", st.outline())?;
    tbl.raw_set("shadow", st.shadow())?;
    tbl.raw_set("align", st.alignment())?;
    tbl.raw_set("margin_l", st.margin_l())?;
    tbl.raw_set("margin_r", st.margin_r())?;
    tbl.raw_set("margin_t", st.margin_v())?;
    tbl.raw_set("margin_b", st.margin_v())?;
    tbl.raw_set("margin_v", st.margin_v())?;
    tbl.raw_set("encoding", st.encoding())?;
    Ok(Value::Table(tbl))
}

#[inline]
fn tbl_field<const USE_GET: bool>(tbl: &Table, key: &str) -> mlua::Result<Value> {
    if USE_GET {
        tbl.get(key)
    } else {
        tbl.raw_get(key)
    }
}

fn read_str<const USE_GET: bool>(tbl: &Table, key: &str, default: &str) -> mlua::Result<String> {
    match tbl_field::<USE_GET>(tbl, key)? {
        Value::Nil => Ok(if default.is_empty() {
            String::new()
        } else {
            default.to_owned()
        }),
        Value::String(s) => {
            let text = s.to_str()?;
            Ok(if text.is_empty() {
                String::new()
            } else {
                text.to_owned()
            })
        }
        Value::Integer(i) => Ok(i.to_string()),
        Value::Number(f) => Ok(f.to_string()),
        Value::Boolean(b) => Ok(b.to_string()),
        other => Err(mlua::Error::FromLuaConversionError {
            from: other.type_name(),
            to: format!("string field '{key}'"),
            message: None,
        }),
    }
}

fn read_opt_i64<const USE_GET: bool>(tbl: &Table, key: &str) -> mlua::Result<Option<i64>> {
    match tbl_field::<USE_GET>(tbl, key)? {
        Value::Nil => Ok(None),
        Value::Integer(i) => Ok(Some(i)),
        Value::Number(f) if f.is_finite() =>
        {
            #[allow(clippy::cast_possible_truncation)]
            Ok(Some(f.round() as i64))
        }
        other => Err(mlua::Error::FromLuaConversionError {
            from: other.type_name(),
            to: format!("integer field '{key}'"),
            message: None,
        }),
    }
}

#[inline]
fn resolve_margin_for_parse<const USE_GET: bool>(
    tbl: &Table,
    lazy_orig: Option<(&Rc<RefCell<SubsState>>, usize)>,
    default: i64,
) -> Result<i64, AutomationError> {
    let mt = read_opt_i64::<USE_GET>(tbl, "margin_t")?;
    let mb = read_opt_i64::<USE_GET>(tbl, "margin_b")?;
    let mv_raw = read_opt_i64::<USE_GET>(tbl, "margin_v")?;
    if mt == mv_raw && mb == mv_raw {
        return Ok(mv_raw.unwrap_or(default));
    }
    let orig_mv = lazy_orig.and_then(|(cell, idx)| cell.borrow().margin_v_at(idx));
    Ok(resolve_margin_v(mt, mb, mv_raw, orig_mv, default))
}

fn read_i64<const USE_GET: bool>(tbl: &Table, key: &str, default: i64) -> mlua::Result<i64> {
    Ok(read_opt_i64::<USE_GET>(tbl, key)?.unwrap_or(default))
}

#[inline]
fn resolve_margin_v(
    mt: Option<i64>,
    mb: Option<i64>,
    mv: Option<i64>,
    orig_mv: Option<i64>,
    default: i64,
) -> i64 {
    if let Some(orig) = orig_mv {
        if let Some(t) = mt
            && t != orig
            && mv == Some(orig)
        {
            return t;
        }
        if let Some(v) = mv
            && v != orig
            && mt == Some(orig)
        {
            return v;
        }
        if let Some(b) = mb
            && b != orig
            && mt.is_none_or(|t| t == orig)
            && mv.is_none_or(|v| v == orig)
        {
            return b;
        }
        return mt.or(mv).or(mb).unwrap_or(default);
    }
    match (mt, mv, mb) {
        (Some(t), Some(v), Some(b)) => {
            if t != v {
                if t == b { v } else { t }
            } else if b != t {
                b
            } else {
                t
            }
        }
        (Some(t), Some(_), None) | (Some(t), None, _) => t,
        (None, Some(v), _) => v,
        (None, None, Some(b)) => b,
        (None, None, None) => default,
    }
}

fn read_f64<const USE_GET: bool>(tbl: &Table, key: &str, default: f64) -> mlua::Result<f64> {
    match tbl_field::<USE_GET>(tbl, key)? {
        Value::Nil => Ok(default),
        Value::Integer(i) => Ok(i as f64),
        Value::Number(f) if f.is_finite() => Ok(f),
        Value::Number(_) => Err(mlua::Error::FromLuaConversionError {
            from: "number",
            to: format!("finite float field '{key}'"),
            message: Some("expected finite float".to_owned()),
        }),
        other => Err(mlua::Error::FromLuaConversionError {
            from: other.type_name(),
            to: format!("float field '{key}'"),
            message: None,
        }),
    }
}

fn clamp_i32(v: i64) -> i32 {
    #[allow(clippy::cast_possible_truncation)]
    {
        v.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
    }
}

fn val_to_isize(v: &Value) -> Option<isize> {
    match v {
        Value::Integer(i) => isize::try_from(*i).ok(),
        Value::Number(f) if f.is_finite() =>
        {
            #[allow(clippy::cast_possible_truncation)]
            Some(f.trunc() as isize)
        }
        _ => None,
    }
}

fn val_to_usize(v: &Value, min_val: usize) -> Option<usize> {
    match v {
        Value::Integer(i) => usize::try_from(*i).ok().filter(|&u| u >= min_val),
        Value::Number(f) if f.is_finite() && *f >= min_val as f64 =>
        {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            Some(f.trunc() as usize)
        }
        _ => None,
    }
}

#[inline]
const fn ass_bold_is_on(weight: i32) -> bool {
    weight < 0 || weight == 1 || weight >= 700
}

fn read_bold_i32<const USE_GET: bool>(tbl: &Table, default: i32) -> mlua::Result<i32> {
    match tbl_field::<USE_GET>(tbl, "bold")? {
        Value::Boolean(b) => {
            if let Ok(raw_val) = tbl_field::<USE_GET>(tbl, "__bold_weight") {
                let raw = match raw_val {
                    Value::Integer(i) => Some(clamp_i32(i)),
                    Value::Number(f) if f.is_finite() =>
                    {
                        #[allow(clippy::cast_possible_truncation)]
                        Some(f.round().clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32)
                    }
                    _ => None,
                };
                if let Some(w) = raw
                    && b == ass_bold_is_on(w)
                {
                    return Ok(w);
                }
            }
            Ok(if b { -1 } else { 0 })
        }
        Value::Integer(i) => Ok(clamp_i32(i)),
        Value::Number(f) if f.is_finite() =>
        {
            #[allow(clippy::cast_possible_truncation)]
            Ok(f.round().clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32)
        }
        _ => Ok(default),
    }
}

fn read_flag_i32<const USE_GET: bool>(tbl: &Table, key: &str, default: i32) -> mlua::Result<i32> {
    match tbl_field::<USE_GET>(tbl, key)? {
        Value::Boolean(b) => Ok(if b { -1 } else { 0 }),
        Value::Integer(i) => Ok(if i == 0 { 0 } else { -1 }),
        Value::Number(f) => Ok(if f == 0.0 { 0 } else { -1 }),
        _ => Ok(default),
    }
}

enum LineClassKind {
    Dialogue,
    Info,
    Style,
}

#[inline]
fn read_line_class_kind<const USE_GET: bool>(
    tbl: &Table,
) -> Result<LineClassKind, AutomationError> {
    match tbl_field::<USE_GET>(tbl, "class")? {
        Value::Nil => Ok(LineClassKind::Dialogue),
        Value::String(s) => match s.as_bytes().as_ref() {
            b"dialogue" | b"" => Ok(LineClassKind::Dialogue),
            b"info" => Ok(LineClassKind::Info),
            b"style" => Ok(LineClassKind::Style),
            _ => {
                let text = s.to_str()?;
                Err(AutomationError::SubsError(format!(
                    "unsupported subtitle line class '{text}'"
                )))
            }
        },
        other => Err(mlua::Error::FromLuaConversionError {
            from: other.type_name(),
            to: "string field 'class'".to_owned(),
            message: None,
        }
        .into()),
    }
}

fn parse_lua_line_table(
    tbl: &Table,
    lazy_orig: Option<(&Rc<RefCell<SubsState>>, usize)>,
    known_event_mt: Option<&Table>,
) -> Result<ParsedLuaLine, AutomationError> {
    let use_get = match tbl.metatable() {
        None => false,
        Some(mt) => known_event_mt != Some(&mt),
    };
    if use_get {
        parse_lua_line_table_inner::<true>(tbl, lazy_orig)
    } else {
        parse_lua_line_table_inner::<false>(tbl, lazy_orig)
    }
}

fn parse_lua_line_table_inner<const USE_GET: bool>(
    tbl: &Table,
    lazy_orig: Option<(&Rc<RefCell<SubsState>>, usize)>,
) -> Result<ParsedLuaLine, AutomationError> {
    match read_line_class_kind::<USE_GET>(tbl)? {
        LineClassKind::Info => {
            let key = read_str::<USE_GET>(tbl, "key", "")?;
            if key.is_empty() {
                return Err(AutomationError::SubsError(
                    "info line requires non-empty 'key'".to_owned(),
                ));
            }
            let value = read_str::<USE_GET>(tbl, "value", "")?;
            Ok(ParsedLuaLine::Info { key, value })
        }
        LineClassKind::Style => {
            let mut st = AssStyle::default();
            st.set_name(read_str::<USE_GET>(tbl, "name", "Default")?);
            st.set_fontname(read_str::<USE_GET>(tbl, "fontname", "Arial")?);
            st.set_fontsize(read_f64::<USE_GET>(tbl, "fontsize", 48.0)?);
            st.set_primary_colour(read_str::<USE_GET>(tbl, "color1", "&H00FFFFFF")?);
            st.set_secondary_colour(read_str::<USE_GET>(tbl, "color2", "&H000000FF")?);
            st.set_outline_colour(read_str::<USE_GET>(tbl, "color3", "&H00000000")?);
            st.set_back_colour(read_str::<USE_GET>(tbl, "color4", "&H00000000")?);
            st.set_bold(read_bold_i32::<USE_GET>(tbl, 0)?);
            st.set_italic(read_flag_i32::<USE_GET>(tbl, "italic", 0)?);
            st.set_underline(read_flag_i32::<USE_GET>(tbl, "underline", 0)?);
            st.set_strike_out(read_flag_i32::<USE_GET>(tbl, "strikeout", 0)?);
            st.set_scale_x(read_f64::<USE_GET>(tbl, "scale_x", 100.0)?);
            st.set_scale_y(read_f64::<USE_GET>(tbl, "scale_y", 100.0)?);
            st.set_spacing(read_f64::<USE_GET>(tbl, "spacing", 0.0)?);
            st.set_angle(read_f64::<USE_GET>(tbl, "angle", 0.0)?);
            let bs = match tbl_field::<USE_GET>(tbl, "borderstyle")? {
                Value::Nil => read_i64::<USE_GET>(tbl, "border_style", 1)?,
                _ => read_i64::<USE_GET>(tbl, "borderstyle", 1)?,
            };
            st.set_border_style(clamp_i32(bs));
            st.set_outline(read_f64::<USE_GET>(tbl, "outline", 2.0)?);
            st.set_shadow(read_f64::<USE_GET>(tbl, "shadow", 2.0)?);
            let align = match tbl_field::<USE_GET>(tbl, "align")? {
                Value::Nil => read_i64::<USE_GET>(tbl, "alignment", 2)?,
                _ => read_i64::<USE_GET>(tbl, "align", 2)?,
            };
            st.set_alignment(clamp_i32(align));
            st.set_margin_l(clamp_i32(read_i64::<USE_GET>(tbl, "margin_l", 10)?));
            st.set_margin_r(clamp_i32(read_i64::<USE_GET>(tbl, "margin_r", 10)?));
            let mv = resolve_margin_for_parse::<USE_GET>(tbl, lazy_orig, 10)?;
            st.set_margin_v(clamp_i32(mv));
            st.set_encoding(clamp_i32(read_i64::<USE_GET>(tbl, "encoding", 1)?));
            Ok(ParsedLuaLine::Style(st))
        }
        LineClassKind::Dialogue => {
            let start_ms =
                u64::try_from(read_i64::<USE_GET>(tbl, "start_time", 0)?.max(0)).unwrap_or(0);
            let end_ms =
                u64::try_from(read_i64::<USE_GET>(tbl, "end_time", 5000)?.max(0)).unwrap_or(5000);
            let text = read_str::<USE_GET>(tbl, "text", "")?;
            let mut ev = AssEvent::dialogue(
                AssTime::from_ms_rounded(start_ms),
                AssTime::from_ms_rounded(end_ms),
                text,
            );
            let is_comment = matches!(tbl_field::<USE_GET>(tbl, "comment")?, Value::Boolean(true));
            ev.set_kind(if is_comment {
                EventKind::Comment
            } else {
                EventKind::Dialogue
            });
            ev.set_layer(clamp_i32(read_i64::<USE_GET>(tbl, "layer", 0)?));
            ev.set_style(read_str::<USE_GET>(tbl, "style", "Default")?);
            ev.set_name(read_str::<USE_GET>(tbl, "actor", "")?);
            ev.set_margin_l(clamp_i32(read_i64::<USE_GET>(tbl, "margin_l", 0)?));
            ev.set_margin_r(clamp_i32(read_i64::<USE_GET>(tbl, "margin_r", 0)?));
            let mv = resolve_margin_for_parse::<USE_GET>(tbl, lazy_orig, 0)?;
            ev.set_margin_v(clamp_i32(mv));
            ev.set_effect(read_str::<USE_GET>(tbl, "effect", "")?);
            Ok(ParsedLuaLine::Event(ev))
        }
    }
}

/// Internal handle cloned into cached Lua closures without referencing `lua_cache`
/// (prevents `Rc` cycles across Lua registry values).
#[derive(Clone)]
struct SubsInner {
    state: Rc<RefCell<SubsState>>,
    read_only: bool,
}

#[derive(Default)]
struct SubsLuaCache {
    methods: [Option<mlua::Function>; 4],
    event_mt: Option<Table>,
}

/// Lua `UserData` proxy wrapping `Rc<RefCell<SubsState>>` cleanly with zero lock contention.
#[derive(Clone)]
pub(crate) struct SubsHandle {
    inner: SubsInner,
    lua_cache: Rc<RefCell<SubsLuaCache>>,
}

impl SubsHandle {
    #[must_use]
    pub fn new(state: Rc<RefCell<SubsState>>, read_only: bool) -> Self {
        Self {
            inner: SubsInner { state, read_only },
            lua_cache: Rc::new(RefCell::new(SubsLuaCache::default())),
        }
    }

    #[inline]
    pub(crate) fn state(&self) -> &Rc<RefCell<SubsState>> {
        &self.inner.state
    }

    fn cached_event_mt(&self, lua: &Lua) -> mlua::Result<Table> {
        if let Some(ref mt) = self.lua_cache.borrow().event_mt {
            return Ok(mt.clone());
        }
        let mt = lua.create_table_with_capacity(0, 1)?;
        let idx_fn = lua.create_function(|lua, (tbl, key): (Table, Value)| {
            if let Value::String(s) = key
                && s.as_bytes().as_ref() == b"extra"
            {
                let empty = lua.create_table()?;
                tbl.raw_set("extra", empty.clone())?;
                return Ok(Value::Table(empty));
            }
            Ok(Value::Nil)
        })?;
        mt.raw_set("__index", idx_fn)?;
        self.lua_cache.borrow_mut().event_mt = Some(mt.clone());
        Ok(mt)
    }

    fn cached_method(&self, lua: &Lua, slot: usize) -> mlua::Result<mlua::Function> {
        if let Some(ref f) = self.lua_cache.borrow().methods[slot] {
            return Ok(f.clone());
        }
        let inner = self.inner.clone();
        let f = match slot {
            0 => build_append_fn(lua, inner)?,
            1 => build_insert_fn(lua, inner)?,
            2 => build_delete_fn(lua, inner)?,
            _ => build_deleterange_fn(lua, inner)?,
        };
        self.lua_cache.borrow_mut().methods[slot] = Some(f.clone());
        Ok(f)
    }
}

fn strip_self_arg(args: Variadic<Value>) -> Vec<Value> {
    let mut vals: Vec<Value> = args.into_iter().collect();
    if let Some(Value::UserData(ud)) = vals.first()
        && ud.is::<SubsHandle>()
    {
        vals.remove(0);
    }
    vals
}

fn ensure_writable(read_only: bool) -> mlua::Result<()> {
    if read_only {
        Err(mlua::Error::external(AutomationError::SubsError(
            "subtitles object is read-only during validation".to_owned(),
        )))
    } else {
        Ok(())
    }
}

fn build_append_fn(lua: &Lua, handle: SubsInner) -> mlua::Result<mlua::Function> {
    lua.create_function(move |_, args: Variadic<Value>| {
        ensure_writable(handle.read_only)?;
        let items = strip_self_arg(args);
        let initial_len = handle.state.borrow().len();
        if initial_len >= MAX_SUBS_BATCH {
            return Err(mlua::Error::external(AutomationError::SubsError(format!(
                "subtitle line count {initial_len} reached maximum {MAX_SUBS_BATCH}"
            ))));
        }
        let mut total_incoming: usize = 0;
        let mut tables = Vec::with_capacity(items.len());
        for item in items {
            let Value::Table(t) = item else {
                return Err(mlua::Error::external(AutomationError::SubsError(format!(
                    "subs.append expects line table, got {}",
                    item.type_name()
                ))));
            };
            let has_class = !t.raw_get::<Value>("class")?.is_nil();
            let raw_len = t.raw_len();
            let is_empty_batch = !has_class
                && raw_len == 0
                && t.metatable().is_none()
                && t.pairs::<Value, Value>().next().is_none();
            if is_empty_batch {
                continue;
            }
            let is_batch = !has_class && raw_len > 0;
            let count = if is_batch { raw_len } else { 1 };
            total_incoming = total_incoming.saturating_add(count);
            if count > MAX_SUBS_BATCH || initial_len.saturating_add(total_incoming) > MAX_SUBS_BATCH
            {
                return Err(mlua::Error::external(AutomationError::SubsError(format!(
                    "subs.append total lines exceed maximum {MAX_SUBS_BATCH}"
                ))));
            }
            tables.push((t, is_batch, count));
        }
        let mut parsed_lines = Vec::with_capacity(total_incoming.min(1024));
        for (t, is_batch, len) in tables {
            if is_batch {
                parsed_lines.reserve(len.min(1024));
                for i in 1..=len {
                    if let Value::Table(sub_t) = t.raw_get::<Value>(i)? {
                        parsed_lines.push(
                            parse_lua_line_table(&sub_t, None, None)
                                .map_err(mlua::Error::external)?,
                        );
                    }
                }
            } else {
                parsed_lines
                    .push(parse_lua_line_table(&t, None, None).map_err(mlua::Error::external)?);
            }
        }
        let mut st = handle.state.borrow_mut();
        if st.len().saturating_add(parsed_lines.len()) > MAX_SUBS_BATCH {
            return Err(mlua::Error::external(AutomationError::SubsError(format!(
                "subs.append total lines exceed maximum {MAX_SUBS_BATCH}"
            ))));
        }
        for parsed in parsed_lines {
            st.append_line(parsed);
        }
        Ok(())
    })
}

fn build_insert_fn(lua: &Lua, handle: SubsInner) -> mlua::Result<mlua::Function> {
    lua.create_function(move |_, args: Variadic<Value>| {
        ensure_writable(handle.read_only)?;
        let items = strip_self_arg(args);
        let base_idx = items
            .first()
            .and_then(|v| val_to_usize(v, 1))
            .ok_or_else(|| {
                mlua::Error::external(AutomationError::SubsError(
                    "subs.insert index must be >= 1".to_owned(),
                ))
            })?;
        let initial_len = handle.state.borrow().len();
        let insert_count = items.len().saturating_sub(1);
        if initial_len.saturating_add(insert_count) > MAX_SUBS_BATCH {
            return Err(mlua::Error::external(AutomationError::SubsError(format!(
                "subs.insert total lines exceed maximum {MAX_SUBS_BATCH}"
            ))));
        }
        let mut parsed_lines = Vec::with_capacity(insert_count.min(1024));
        for item in items.into_iter().skip(1) {
            let Value::Table(t) = item else {
                return Err(mlua::Error::external(AutomationError::SubsError(
                    "subs.insert expects line tables".to_owned(),
                )));
            };
            parsed_lines.push(parse_lua_line_table(&t, None, None).map_err(mlua::Error::external)?);
        }
        let mut st = handle.state.borrow_mut();
        if st.len().saturating_add(parsed_lines.len()) > MAX_SUBS_BATCH {
            return Err(mlua::Error::external(AutomationError::SubsError(format!(
                "subs.insert total lines exceed maximum {MAX_SUBS_BATCH}"
            ))));
        }
        if base_idx > st.len() + 1 {
            return Err(mlua::Error::external(AutomationError::SubsError(format!(
                "insert index {base_idx} out of range (1..={})",
                st.len() + 1
            ))));
        }
        st.insert_many_before(base_idx, parsed_lines)
            .map_err(mlua::Error::external)?;
        Ok(())
    })
}

fn build_delete_fn(lua: &Lua, handle: SubsInner) -> mlua::Result<mlua::Function> {
    lua.create_function(move |_, args: Variadic<Value>| {
        ensure_writable(handle.read_only)?;
        let items = strip_self_arg(args);
        let mut indices = Vec::new();
        for item in items {
            if let Some(idx) = val_to_usize(&item, 1) {
                indices.push(idx);
            } else if let Value::Table(t) = item {
                let len = t.raw_len();
                if len > MAX_SUBS_BATCH {
                    return Err(mlua::Error::external(AutomationError::SubsError(format!(
                        "subs.delete table length {len} exceeds maximum batch size {MAX_SUBS_BATCH}"
                    ))));
                }
                indices.reserve(len.min(1024));
                for k in 1..=len {
                    let elem = t.raw_get::<Value>(k)?;
                    let Some(idx) = val_to_usize(&elem, 1) else {
                        return Err(mlua::Error::external(AutomationError::SubsError(format!(
                            "subs.delete table element must be positive integer, got {}",
                            elem.type_name()
                        ))));
                    };
                    indices.push(idx);
                }
            } else {
                return Err(mlua::Error::external(AutomationError::SubsError(format!(
                    "subs.delete expects line index or table, got {}",
                    item.type_name()
                ))));
            }
        }
        handle
            .state
            .borrow_mut()
            .delete_indices(indices)
            .map_err(mlua::Error::external)
    })
}

fn build_deleterange_fn(lua: &Lua, handle: SubsInner) -> mlua::Result<mlua::Function> {
    lua.create_function(move |_, args: Variadic<Value>| {
        ensure_writable(handle.read_only)?;
        let items = strip_self_arg(args);
        let a = items
            .first()
            .and_then(|v| val_to_usize(v, 1))
            .ok_or_else(|| {
                mlua::Error::external(AutomationError::SubsError(
                    "subs.deleterange requires valid 1-based start and end".to_owned(),
                ))
            })?;
        let b = items
            .get(1)
            .and_then(|v| val_to_usize(v, 0))
            .ok_or_else(|| {
                mlua::Error::external(AutomationError::SubsError(
                    "subs.deleterange requires valid end index".to_owned(),
                ))
            })?;
        handle
            .state
            .borrow_mut()
            .delete_range(a, b)
            .map_err(mlua::Error::external)
    })
}

impl UserData for SubsHandle {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_meta_method(MetaMethod::Len, |_, this, ()| {
            #[allow(clippy::cast_possible_wrap)]
            Ok(this.inner.state.borrow().len() as i64)
        });

        methods.add_meta_method(MetaMethod::Index, |lua, this, key: Value| {
            if let Some(idx) = val_to_isize(&key) {
                let mt = this.cached_event_mt(lua)?;
                return this
                    .inner
                    .state
                    .borrow()
                    .get_lua_line_with_mt(lua, idx, Some(mt));
            }
            let Value::String(s) = key else {
                return Ok(Value::Nil);
            };
            let name = s.to_str()?;
            match name.as_ref() {
                "n" =>
                {
                    #[allow(clippy::cast_possible_wrap)]
                    Ok(Value::Integer(this.inner.state.borrow().len() as i64))
                }
                "append" => Ok(Value::Function(this.cached_method(lua, 0)?)),
                "insert" => Ok(Value::Function(this.cached_method(lua, 1)?)),
                "delete" => Ok(Value::Function(this.cached_method(lua, 2)?)),
                "deleterange" => Ok(Value::Function(this.cached_method(lua, 3)?)),
                _ => Ok(Value::Nil),
            }
        });

        methods.add_meta_method(
            MetaMethod::NewIndex,
            |_, this, (key, val): (Value, Value)| {
                ensure_writable(this.inner.read_only)?;
                let idx = val_to_isize(&key).ok_or_else(|| {
                    mlua::Error::external(AutomationError::SubsError(format!(
                        "subs assignment key must be integer, got {}",
                        key.type_name()
                    )))
                })?;
                match val {
                    Value::Nil => {
                        if idx <= 0 {
                            return Err(mlua::Error::external(AutomationError::SubsError(
                                format!("cannot delete line at non-positive index {idx}"),
                            )));
                        }
                        this.inner
                            .state
                            .borrow_mut()
                            .delete_indices(vec![idx.cast_unsigned()])
                            .map_err(mlua::Error::external)
                    }
                    Value::Table(tbl) => {
                        let lazy_orig = if idx > 0 {
                            Some((&this.inner.state, idx.cast_unsigned()))
                        } else {
                            None
                        };
                        let known_mt = this.lua_cache.borrow().event_mt.clone();
                        let parsed = parse_lua_line_table(&tbl, lazy_orig, known_mt.as_ref())
                            .map_err(mlua::Error::external)?;
                        let mut st = this.inner.state.borrow_mut();
                        match idx.cmp(&0) {
                            std::cmp::Ordering::Equal => {
                                if st.len() >= MAX_SUBS_BATCH {
                                    return Err(mlua::Error::external(AutomationError::SubsError(
                                        format!(
                                            "subtitle line count exceeds maximum {MAX_SUBS_BATCH}"
                                        ),
                                    )));
                                }
                                st.append_line(parsed);
                                Ok(())
                            }
                            std::cmp::Ordering::Less => {
                                if st.len() >= MAX_SUBS_BATCH {
                                    return Err(mlua::Error::external(AutomationError::SubsError(
                                        format!(
                                            "subtitle line count exceeds maximum {MAX_SUBS_BATCH}"
                                        ),
                                    )));
                                }
                                st.insert_before(idx.unsigned_abs(), parsed)
                                    .map_err(mlua::Error::external)
                            }
                            std::cmp::Ordering::Greater => st
                                .replace_line(idx.cast_unsigned(), parsed)
                                .map_err(mlua::Error::external),
                        }
                    }
                    other => Err(mlua::Error::external(AutomationError::SubsError(format!(
                        "subs[{}] expects line table or nil, got {}",
                        idx,
                        other.type_name()
                    )))),
                }
            },
        );
    }
}

#[cfg(test)]
mod w14_subs_perf_tests {
    use super::*;
    use std::time::Instant;

    // A single preemption can exceed 20 ms. Keep the ceiling on a fixed
    // median of three independent runs; every run must produce the right rows.
    fn median_time(mut run: impl FnMut() -> std::time::Duration) -> std::time::Duration {
        let mut samples = [run(), run(), run()];
        samples.sort_unstable();
        samples[1]
    }

    #[test]
    fn delete_range_and_indices_100k_are_linear_under_20ms() {
        let mut big = ScriptFile::new_default();
        {
            let ev_sec = big.ensure_events_section_mut();
            for i in 0..200_000u32 {
                ev_sec.push_event(AssEvent::dialogue(
                    AssTime::from_cs(i * 10),
                    AssTime::from_cs(i * 10 + 9),
                    "",
                ));
            }
        }
        let shared = Arc::new(big);

        let off = SubsState::from_shared_script(Arc::clone(&shared)).event_offset();
        let range_time = median_time(|| {
            let mut s1 = SubsState::from_shared_script(Arc::clone(&shared));
            assert!(s1.events.is_none(), "events slot vec must start lazy");
            let t0 = Instant::now();
            s1.delete_range(off + 1, off + 100_000)
                .expect("delete_range");
            let took = t0.elapsed();
            let s1_events = s1.events.as_deref().expect("materialized after delete");
            assert_eq!(s1_events.len(), 100_000);
            assert!(matches!(s1_events[0], EventSlot::Baseline(100_000)));
            took
        });
        assert!(
            range_time.as_millis() < 20,
            "100k delete_range took {range_time:?} (median of 3)"
        );

        let del_indices: Vec<usize> = (0..100_000).map(|i| off + 1 + i * 2).collect();
        let indices_time = median_time(|| {
            let mut s2 = SubsState::from_shared_script(Arc::clone(&shared));
            assert!(s2.events.is_none(), "events slot vec must start lazy");
            let idx = del_indices.clone();
            let t1 = Instant::now();
            s2.delete_indices(idx).expect("delete_indices");
            let took = t1.elapsed();
            let s2_events = s2.events.as_deref().expect("materialized after delete");
            assert_eq!(s2_events.len(), 100_000);
            assert!(matches!(s2_events[0], EventSlot::Baseline(1)));
            assert!(matches!(s2_events[1], EventSlot::Baseline(3)));
            took
        });
        assert!(
            indices_time.as_millis() < 20,
            "100k delete_indices took {indices_time:?} (median of 3)"
        );
    }

    #[test]
    fn from_shared_script_is_lazy_until_first_event_mutation() {
        let mut script = ScriptFile::new_default();
        {
            let ev_sec = script.ensure_events_section_mut();
            for i in 0..32u32 {
                ev_sec.push_event(AssEvent::dialogue(
                    AssTime::from_cs(i * 10),
                    AssTime::from_cs(i * 10 + 9),
                    format!("Line {i}"),
                ));
            }
        }
        let shared = Arc::new(script);

        // Pure read-only path (e.g. Automation menu validation) must never materialize `events`.
        let mut ro = SubsState::from_shared_script(Arc::clone(&shared));
        assert!(ro.events.is_none());
        assert_eq!(ro.len(), ro.event_offset() + 32);
        assert_eq!(ro.event_at(0).map(AssEvent::text), Some("Line 0"));
        assert_eq!(ro.event_at(31).map(AssEvent::text), Some("Line 31"));
        assert!(ro.event_at(32).is_none());
        let (lua_sel, lua_act) = ro.events_to_lua_selection(&[0, 31, 99], Some(31));
        assert_eq!(lua_sel, vec![ro.event_offset() + 1, ro.event_offset() + 32]);
        assert_eq!(lua_act, Some(ro.event_offset() + 32));
        // Editing [Script Info] alone must keep `events` unmaterialized.
        ro.replace_line(
            1,
            ParsedLuaLine::Info {
                key: "Title".to_owned(),
                value: "Lazy Test".to_owned(),
            },
        )
        .expect("replace info");
        assert!(ro.events.is_none());
        let readonly_script = ro.into_script();
        assert_eq!(
            readonly_script
                .events_section()
                .map_or(0, ass_core::model::EventsSection::event_count),
            32
        );
        assert_eq!(
            readonly_script.script_info().and_then(|s| s.get("Title")),
            Some("Lazy Test")
        );

        // First event mutation materializes `events` and persists edits accurately.
        let mut rw = SubsState::from_shared_script(Arc::clone(&shared));
        assert!(rw.events.is_none());
        let off = rw.event_offset();
        rw.replace_line(
            off + 2,
            ParsedLuaLine::Event(AssEvent::dialogue(
                AssTime::from_cs(100),
                AssTime::from_cs(200),
                "Edited 1a",
            )),
        )
        .expect("replace event");
        assert!(rw.events.is_some());
        assert_eq!(rw.edited_events.len(), 1);
        // Overwriting the same event line again reuses its arena slot in-place.
        rw.replace_line(
            off + 2,
            ParsedLuaLine::Event(AssEvent::dialogue(
                AssTime::from_cs(100),
                AssTime::from_cs(200),
                "Edited 1",
            )),
        )
        .expect("replace event again");
        assert_eq!(rw.edited_events.len(), 1);
        let edited_script = rw.into_script();
        assert_eq!(
            edited_script
                .events_section()
                .map_or(0, ass_core::model::EventsSection::event_count),
            32
        );
        assert_eq!(
            edited_script
                .events_section()
                .and_then(|s| s.get_event(1))
                .map(AssEvent::text),
            Some("Edited 1")
        );
    }

    #[test]
    fn opus_41_insert_many_before_preserves_order_even_below_event_offset() {
        let mut script = ScriptFile::new_default();
        {
            let ev_sec = script.ensure_events_section_mut();
            ev_sec.push_event(AssEvent::dialogue(
                AssTime::ZERO,
                AssTime::from_cs(100),
                "Existing",
            ));
        }
        let shared = Arc::new(script);
        let mut st = SubsState::from_shared_script(shared);
        assert!(st.event_offset() > 1);
        assert!(st.events.is_none());

        let mk_ev = |txt: &str| {
            ParsedLuaLine::Event(AssEvent::dialogue(
                AssTime::ZERO,
                AssTime::from_cs(100),
                txt,
            ))
        };
        st.insert_many_before(1, vec![mk_ev("A"), mk_ev("B"), mk_ev("C")])
            .expect("insert_many_before");
        let out_script = st.into_script();
        let texts: Vec<&str> = out_script.events().map(AssEvent::text).collect();
        assert_eq!(texts, vec!["A", "B", "C", "Existing"]);
    }
}
