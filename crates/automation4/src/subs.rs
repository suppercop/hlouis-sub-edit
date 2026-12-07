//! 1-indexed Aegisub `subtitles` Lua `UserData` proxy (`subs`) and index translation.

use std::cell::RefCell;
use std::rc::Rc;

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

/// Stored `[Events]` entry alongside dirty state for lossless `raw_line` cache preservation.
#[derive(Debug, Clone)]
pub(crate) struct EventRow {
    pub event: AssEvent,
    pub dirty: bool,
}

/// Logical row kind for appending or replacing in `SubsState`.
#[derive(Debug, Clone)]
enum ParsedLuaLine {
    Info { key: String, value: String },
    Style(AssStyle),
    Event(AssEvent),
}

/// Mutable subtitle buffer backing Aegisub's 1-indexed `subs` object during a macro run.
#[derive(Debug, Clone)]
pub struct SubsState {
    baseline: ScriptFile,
    info: Vec<InfoRow>,
    styles: Vec<StyleRow>,
    events: Vec<EventRow>,
    info_deleted_or_reordered: bool,
    styles_deleted_or_reordered: bool,
    events_deleted_or_reordered: bool,
}

impl SubsState {
    /// Creates an isolated editable subtitle snapshot from `script`.
    #[must_use]
    pub fn from_script(script: &ScriptFile) -> Self {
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

        let events = script
            .events()
            .map(|e| EventRow {
                event: e.clone(),
                dirty: false,
            })
            .collect();

        Self {
            baseline: script.clone(),
            info,
            styles,
            events,
            info_deleted_or_reordered: false,
            styles_deleted_or_reordered: false,
            events_deleted_or_reordered: false,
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
        self.events
            .get(e_idx)
            .map(|r| i64::from(r.event.margin_v()))
    }

    /// Number of exposed lines (`#subs`), ordered `[Script Info]` -> `[V4+ Styles]` -> `[Events]`.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.info.len() + self.styles.len() + self.events.len()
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
        let ev_count = self.events.len();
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
        let offset = self.event_offset();
        let ev_count = self.events.len();
        let translate = |idx1: isize| -> Option<usize> {
            if idx1 <= 0 {
                return None;
            }
            let z = (idx1 - 1).cast_unsigned();
            let ev_idx = z.checked_sub(offset)?;
            (ev_idx < ev_count).then_some(ev_idx)
        };
        let sel = if lua_sel.is_empty() {
            None
        } else {
            let mut out: Vec<usize> = lua_sel.iter().copied().filter_map(translate).collect();
            out.sort_unstable();
            out.dedup();
            Some(out)
        };
        let act = lua_act.and_then(translate);
        (sel, act)
    }

    /// Materializes edited rows back into a complete `ScriptFile` preserving untouched sections/lines.
    #[must_use]
    pub fn into_script(mut self) -> ScriptFile {
        // Apply [Script Info] edits back to baseline.
        if !self.info_deleted_or_reordered && !self.info.iter().any(|r| r.dirty) {
            // Untouched info section preserved verbatim.
        } else {
            let info_sec = self.baseline.ensure_script_info_mut();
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
        if self.styles_deleted_or_reordered || self.styles.iter().any(|r| r.dirty) {
            let styles_sec = self.baseline.ensure_styles_section_mut();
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
        if self.events_deleted_or_reordered || self.events.iter().any(|r| r.dirty) {
            let events_sec = self.baseline.ensure_events_section_mut();
            let comments: Vec<EventEntry> = events_sec
                .entries()
                .iter()
                .filter(|e| matches!(e, EventEntry::Comment(_) | EventEntry::Raw(_)))
                .cloned()
                .collect();
            let mut new_entries = comments;
            new_entries.reserve(self.events.len());
            for row in self.events {
                new_entries.push(EventEntry::Event(row.event));
            }
            events_sec.set_entries(new_entries);
        }

        self.baseline
    }

    fn get_lua_line(&self, lua: &Lua, idx1: isize) -> mlua::Result<Value> {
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
        if e_idx < self.events.len() {
            return event_to_lua(lua, &self.events[e_idx].event);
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
        if e_idx < self.events.len() {
            match parsed {
                ParsedLuaLine::Event(ev) => {
                    self.events[e_idx] = EventRow {
                        event: ev,
                        dirty: true,
                    };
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
                self.events.push(EventRow { event, dirty: true });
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
                    .min(self.events.len());
                self.events_deleted_or_reordered = true;
                self.events.insert(pos, EventRow { event, dirty: true });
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
        indices1.sort_unstable();
        indices1.dedup();
        for idx1 in indices1.into_iter().rev() {
            let idx0 = idx1 - 1;
            if idx0 < self.info.len() {
                self.info.remove(idx0);
                self.info_deleted_or_reordered = true;
            } else {
                let s_idx = idx0 - self.info.len();
                if s_idx < self.styles.len() {
                    self.styles.remove(s_idx);
                    self.styles_deleted_or_reordered = true;
                } else {
                    let e_idx = s_idx - self.styles.len();
                    self.events.remove(e_idx);
                    self.events_deleted_or_reordered = true;
                }
            }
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
        let indices: Vec<usize> = (first1..=last1).collect();
        self.delete_indices(indices)
    }
}

fn event_to_lua(lua: &Lua, ev: &AssEvent) -> mlua::Result<Value> {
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
    tbl.raw_set("extra", lua.create_table()?)?;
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
    tbl.raw_set("bold", st.bold() != 0)?;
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

fn read_str(tbl: &Table, key: &str, default: &str) -> mlua::Result<String> {
    match tbl.get::<Value>(key)? {
        Value::Nil => Ok(default.to_owned()),
        Value::String(s) => Ok(s.to_str()?.to_owned()),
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

fn read_opt_i64(tbl: &Table, key: &str) -> mlua::Result<Option<i64>> {
    match tbl.get::<Value>(key)? {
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

fn read_i64(tbl: &Table, key: &str, default: i64) -> mlua::Result<i64> {
    Ok(read_opt_i64(tbl, key)?.unwrap_or(default))
}

#[inline]
fn resolve_margin_v(
    mt: Option<i64>,
    mb: Option<i64>,
    mv: Option<i64>,
    orig_mv: Option<i64>,
    default: i64,
) -> i64 {
    match (mt, mv) {
        (Some(t), Some(v)) => {
            if t == v {
                t
            } else if let Some(orig) = orig_mv {
                if t != orig && v == orig {
                    t
                } else if v != orig && t == orig {
                    v
                } else {
                    t
                }
            } else if let Some(b) = mb {
                if t == b && v != b { v } else { t }
            } else {
                t
            }
        }
        (Some(t), None) => t,
        (None, Some(v)) => v,
        (None, None) => mb.unwrap_or(default),
    }
}

fn read_f64(tbl: &Table, key: &str, default: f64) -> mlua::Result<f64> {
    match tbl.get::<Value>(key)? {
        Value::Nil => Ok(default),
        Value::Integer(i) => Ok(i as f64),
        Value::Number(f) => Ok(f),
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

fn read_flag_i32(tbl: &Table, key: &str, default: i32) -> mlua::Result<i32> {
    match tbl.get::<Value>(key)? {
        Value::Boolean(b) => Ok(if b { -1 } else { 0 }),
        Value::Integer(i) => Ok(if i == 0 { 0 } else { -1 }),
        Value::Number(f) => Ok(if f == 0.0 { 0 } else { -1 }),
        _ => Ok(default),
    }
}

fn parse_lua_line_table(
    tbl: &Table,
    orig_mv: Option<i64>,
) -> Result<ParsedLuaLine, AutomationError> {
    let class = read_str(tbl, "class", "dialogue")?;
    match class.as_str() {
        "info" => {
            let key = read_str(tbl, "key", "")?;
            if key.is_empty() {
                return Err(AutomationError::SubsError(
                    "info line requires non-empty 'key'".to_owned(),
                ));
            }
            let value = read_str(tbl, "value", "")?;
            Ok(ParsedLuaLine::Info { key, value })
        }
        "style" => {
            let mut st = AssStyle::default();
            st.set_name(read_str(tbl, "name", "Default")?);
            st.set_fontname(read_str(tbl, "fontname", "Arial")?);
            st.set_fontsize(read_f64(tbl, "fontsize", 48.0)?);
            st.set_primary_colour(read_str(tbl, "color1", "&H00FFFFFF")?);
            st.set_secondary_colour(read_str(tbl, "color2", "&H000000FF")?);
            st.set_outline_colour(read_str(tbl, "color3", "&H00000000")?);
            st.set_back_colour(read_str(tbl, "color4", "&H00000000")?);
            st.set_bold(read_flag_i32(tbl, "bold", 0)?);
            st.set_italic(read_flag_i32(tbl, "italic", 0)?);
            st.set_underline(read_flag_i32(tbl, "underline", 0)?);
            st.set_strike_out(read_flag_i32(tbl, "strikeout", 0)?);
            st.set_scale_x(read_f64(tbl, "scale_x", 100.0)?);
            st.set_scale_y(read_f64(tbl, "scale_y", 100.0)?);
            st.set_spacing(read_f64(tbl, "spacing", 0.0)?);
            st.set_angle(read_f64(tbl, "angle", 0.0)?);
            let bs = match tbl.get::<Value>("borderstyle")? {
                Value::Nil => read_i64(tbl, "border_style", 1)?,
                _ => read_i64(tbl, "borderstyle", 1)?,
            };
            st.set_border_style(clamp_i32(bs));
            st.set_outline(read_f64(tbl, "outline", 2.0)?);
            st.set_shadow(read_f64(tbl, "shadow", 2.0)?);
            let align = match tbl.get::<Value>("align")? {
                Value::Nil => read_i64(tbl, "alignment", 2)?,
                _ => read_i64(tbl, "align", 2)?,
            };
            st.set_alignment(clamp_i32(align));
            st.set_margin_l(clamp_i32(read_i64(tbl, "margin_l", 10)?));
            st.set_margin_r(clamp_i32(read_i64(tbl, "margin_r", 10)?));
            let mt = read_opt_i64(tbl, "margin_t")?;
            let mb = read_opt_i64(tbl, "margin_b")?;
            let mv_raw = read_opt_i64(tbl, "margin_v")?;
            let mv = resolve_margin_v(mt, mb, mv_raw, orig_mv, 10);
            st.set_margin_v(clamp_i32(mv));
            st.set_encoding(clamp_i32(read_i64(tbl, "encoding", 1)?));
            Ok(ParsedLuaLine::Style(st))
        }
        "dialogue" | "" => {
            let start_ms = u64::try_from(read_i64(tbl, "start_time", 0)?.max(0)).unwrap_or(0);
            let end_ms = u64::try_from(read_i64(tbl, "end_time", 5000)?.max(0)).unwrap_or(5000);
            let text = read_str(tbl, "text", "")?;
            let mut ev = AssEvent::dialogue(
                AssTime::from_ms_rounded(start_ms),
                AssTime::from_ms_rounded(end_ms),
                text,
            );
            let is_comment = matches!(tbl.get::<Value>("comment")?, Value::Boolean(true));
            ev.set_kind(if is_comment {
                EventKind::Comment
            } else {
                EventKind::Dialogue
            });
            ev.set_layer(clamp_i32(read_i64(tbl, "layer", 0)?));
            ev.set_style(read_str(tbl, "style", "Default")?);
            ev.set_name(read_str(tbl, "actor", "")?);
            ev.set_margin_l(clamp_i32(read_i64(tbl, "margin_l", 0)?));
            ev.set_margin_r(clamp_i32(read_i64(tbl, "margin_r", 0)?));
            let mt = read_opt_i64(tbl, "margin_t")?;
            let mb = read_opt_i64(tbl, "margin_b")?;
            let mv_raw = read_opt_i64(tbl, "margin_v")?;
            let mv = resolve_margin_v(mt, mb, mv_raw, orig_mv, 0);
            ev.set_margin_v(clamp_i32(mv));
            ev.set_effect(read_str(tbl, "effect", "")?);
            Ok(ParsedLuaLine::Event(ev))
        }
        other => Err(AutomationError::SubsError(format!(
            "unsupported subtitle line class '{other}'"
        ))),
    }
}

/// Lua `UserData` proxy wrapping `Rc<RefCell<SubsState>>` cleanly with zero lock contention.
#[derive(Clone)]
pub(crate) struct SubsHandle {
    pub state: Rc<RefCell<SubsState>>,
    pub read_only: bool,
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

fn build_append_fn(lua: &Lua, handle: SubsHandle) -> mlua::Result<mlua::Function> {
    lua.create_function(move |_, args: Variadic<Value>| {
        ensure_writable(handle.read_only)?;
        let items = strip_self_arg(args);
        let mut parsed_lines = Vec::with_capacity(items.len().min(1024));
        for item in items {
            let Value::Table(t) = item else {
                return Err(mlua::Error::external(AutomationError::SubsError(format!(
                    "subs.append expects line table, got {}",
                    item.type_name()
                ))));
            };
            if t.raw_get::<Value>("class")?.is_nil() && t.raw_len() > 0 {
                let len = t.raw_len();
                if len > MAX_SUBS_BATCH {
                    return Err(mlua::Error::external(AutomationError::SubsError(format!(
                        "subs.append table length {len} exceeds maximum batch size {MAX_SUBS_BATCH}"
                    ))));
                }
                parsed_lines.reserve(len.min(1024));
                for i in 1..=len {
                    if let Value::Table(sub_t) = t.raw_get::<Value>(i)? {
                        parsed_lines.push(
                            parse_lua_line_table(&sub_t, None).map_err(mlua::Error::external)?,
                        );
                    }
                }
            } else {
                parsed_lines.push(parse_lua_line_table(&t, None).map_err(mlua::Error::external)?);
            }
        }
        let mut st = handle.state.borrow_mut();
        for parsed in parsed_lines {
            st.append_line(parsed);
        }
        Ok(())
    })
}

fn build_insert_fn(lua: &Lua, handle: SubsHandle) -> mlua::Result<mlua::Function> {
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
        let mut parsed_lines = Vec::with_capacity(items.len().saturating_sub(1).min(1024));
        for item in items.into_iter().skip(1) {
            let Value::Table(t) = item else {
                return Err(mlua::Error::external(AutomationError::SubsError(
                    "subs.insert expects line tables".to_owned(),
                )));
            };
            parsed_lines.push(parse_lua_line_table(&t, None).map_err(mlua::Error::external)?);
        }
        let mut st = handle.state.borrow_mut();
        if base_idx > st.len() + 1 {
            return Err(mlua::Error::external(AutomationError::SubsError(format!(
                "insert index {base_idx} out of range (1..={})",
                st.len() + 1
            ))));
        }
        for (offset, parsed) in parsed_lines.into_iter().enumerate() {
            st.insert_before(base_idx + offset, parsed)
                .map_err(mlua::Error::external)?;
        }
        Ok(())
    })
}

fn build_delete_fn(lua: &Lua, handle: SubsHandle) -> mlua::Result<mlua::Function> {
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

fn build_deleterange_fn(lua: &Lua, handle: SubsHandle) -> mlua::Result<mlua::Function> {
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
            Ok(this.state.borrow().len() as i64)
        });

        methods.add_meta_method(MetaMethod::Index, |lua, this, key: Value| {
            if let Some(idx) = val_to_isize(&key) {
                return this.state.borrow().get_lua_line(lua, idx);
            }
            let Value::String(s) = key else {
                return Ok(Value::Nil);
            };
            let name = s.to_str()?;
            let handle = this.clone();
            match name.as_ref() {
                "n" =>
                {
                    #[allow(clippy::cast_possible_wrap)]
                    Ok(Value::Integer(this.state.borrow().len() as i64))
                }
                "append" => Ok(Value::Function(build_append_fn(lua, handle)?)),
                "insert" => Ok(Value::Function(build_insert_fn(lua, handle)?)),
                "delete" => Ok(Value::Function(build_delete_fn(lua, handle)?)),
                "deleterange" => Ok(Value::Function(build_deleterange_fn(lua, handle)?)),
                _ => Ok(Value::Nil),
            }
        });

        methods.add_meta_method(
            MetaMethod::NewIndex,
            |_, this, (key, val): (Value, Value)| {
                ensure_writable(this.read_only)?;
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
                        this.state
                            .borrow_mut()
                            .delete_indices(vec![idx.cast_unsigned()])
                            .map_err(mlua::Error::external)
                    }
                    Value::Table(tbl) => {
                        let orig_mv = if idx > 0 {
                            this.state.borrow().margin_v_at(idx.cast_unsigned())
                        } else {
                            None
                        };
                        let parsed =
                            parse_lua_line_table(&tbl, orig_mv).map_err(mlua::Error::external)?;
                        let mut st = this.state.borrow_mut();
                        match idx.cmp(&0) {
                            std::cmp::Ordering::Equal => {
                                st.append_line(parsed);
                                Ok(())
                            }
                            std::cmp::Ordering::Less => st
                                .insert_before(idx.unsigned_abs(), parsed)
                                .map_err(mlua::Error::external),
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
