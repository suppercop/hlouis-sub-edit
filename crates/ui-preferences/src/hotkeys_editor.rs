//! Interactive context-aware Hotkey Editor page inside Preferences (`egui 0.37`),
//! featuring Aegisub-style "press the new key" live capture (Esc cancels), manual
//! modifier + key controls, and pre-save conflict detection.

use commands::{CommandRegistry, HotkeyContext, KeyChord};
use egui::{Event, Key, Modifiers, RichText, ScrollArea, Ui};
use i18n_catalog::{Catalog, Locale};
use std::collections::HashMap;
use std::fmt::Write as _;

/// Contexts exposed in the Preferences Hotkey Editor dropdown.
pub const EDITABLE_CONTEXTS: &[(HotkeyContext, &str)] = &[
    (HotkeyContext::Default, "Default (Global)"),
    (HotkeyContext::Always, "Always"),
    (HotkeyContext::Audio, "Audio"),
    (HotkeyContext::Video, "Video"),
    (HotkeyContext::SubtitleGrid, "Subtitle Grid"),
    (HotkeyContext::SubtitleEditBox, "Edit Box"),
];

/// Common key names for the manual hotkey chord builder.
const KEY_CHOICES: &[&str] = &[
    "A",
    "B",
    "C",
    "D",
    "E",
    "F",
    "G",
    "H",
    "I",
    "J",
    "K",
    "L",
    "M",
    "N",
    "O",
    "P",
    "Q",
    "R",
    "S",
    "T",
    "U",
    "V",
    "W",
    "X",
    "Y",
    "Z",
    "0",
    "1",
    "2",
    "3",
    "4",
    "5",
    "6",
    "7",
    "8",
    "9",
    "F1",
    "F2",
    "F3",
    "F4",
    "F5",
    "F6",
    "F7",
    "F8",
    "F9",
    "F10",
    "F11",
    "F12",
    "Space",
    "Return",
    "Escape",
    "Tab",
    "Backspace",
    "Delete",
    "Insert",
    "Home",
    "End",
    "PageUp",
    "PageDown",
    "Left",
    "Right",
    "Up",
    "Down",
    "-",
    "=",
    "[",
    "]",
    ";",
    "'",
    ",",
    ".",
    "/",
    "\\",
    "`",
];

#[derive(Debug, Clone)]
struct CachedCommandRow {
    id: &'static str,
    label: String,
    first_chord: Option<KeyChord>,
}

/// Interactive UI state for the Preferences Context Hotkey Editor.
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)]
pub struct HotkeyEditorState {
    pub context: HotkeyContext,
    pub selected_command: Option<String>,
    pub mod_ctrl: bool,
    pub mod_alt: bool,
    pub mod_shift: bool,
    pub key_name: String,
    /// When `true`, the next key press is captured into `(mod_ctrl, mod_alt, mod_shift, key_name)`.
    pub capturing: bool,
    pub status_message: Option<String>,
    // Per-frame render cache (rebuilt only on context/filter/locale/binding changes).
    cache_valid: bool,
    cache_context: HotkeyContext,
    cache_locale: Option<Locale>,
    cache_filter: String,
    cached_rows: Vec<CachedCommandRow>,
    cached_conflict_count: usize,
    // Scratch buffers avoiding per-frame format! allocations on steady-state Hotkeys frames.
    edit_header_buf: String,
    edit_header_key: Option<(Option<String>, Locale)>,
    capture_btn_buf: String,
    capture_btn_key: Option<(bool, bool, bool, String, Locale)>,
}

impl Default for HotkeyEditorState {
    fn default() -> Self {
        Self {
            context: HotkeyContext::Default,
            selected_command: None,
            mod_ctrl: true,
            mod_alt: false,
            mod_shift: false,
            key_name: "K".to_owned(),
            capturing: false,
            status_message: None,
            cache_valid: false,
            cache_context: HotkeyContext::Default,
            cache_locale: None,
            cache_filter: String::new(),
            cached_rows: Vec::new(),
            cached_conflict_count: 0,
            edit_header_buf: String::with_capacity(48),
            edit_header_key: None,
            capture_btn_buf: String::with_capacity(48),
            capture_btn_key: None,
        }
    }
}

impl HotkeyEditorState {
    /// Invalidates the cached command/binding list so the next frame refreshes from
    /// [`CommandRegistry`].
    pub const fn invalidate_cache(&mut self) {
        self.cache_valid = false;
    }

    /// Builds a [`KeyChord`] from the current modifier checkboxes and key selection.
    #[must_use]
    pub fn build_chord(&self) -> Option<KeyChord> {
        let mut mods = 0u8;
        if self.mod_ctrl {
            mods |= KeyChord::CTRL;
        }
        if self.mod_alt {
            mods |= KeyChord::ALT;
        }
        if self.mod_shift {
            mods |= KeyChord::SHIFT;
        }
        KeyChord::from_parts(mods, &self.key_name)
    }

    /// Processes a live key press while `self.capturing` is active.
    /// `Escape` cancels capture; any other supported key records modifiers + key name and exits capture.
    pub fn capture_key_event(&mut self, key: Key, modifiers: Modifiers) -> bool {
        if !self.capturing {
            return false;
        }
        if key == Key::Escape {
            self.capturing = false;
            self.status_message = Some("Key capture cancelled.".to_owned());
            return true;
        }
        if let Some(name) = egui_key_to_name(key) {
            self.mod_ctrl = modifiers.ctrl || modifiers.command;
            self.mod_alt = modifiers.alt;
            self.mod_shift = modifiers.shift;
            name.clone_into(&mut self.key_name);
            self.capturing = false;
            self.status_message = self
                .build_chord()
                .map(|c| format!("Captured {} (not yet saved).", c.display_en()));
            return true;
        }
        false
    }

    /// Checks whether the pending chord conflicts with a different command already bound in
    /// `self.context` **before** saving.
    #[must_use]
    pub fn preview_conflict(&self, commands: &CommandRegistry) -> Option<String> {
        let chord = self.build_chord()?;
        if let Some(existing) = commands.lookup(self.context, chord)
            && self.selected_command.as_deref() != Some(existing)
        {
            return Some(existing.to_owned());
        }
        None
    }

    /// Binds the currently selected command to the editor's chord in `self.context`.
    pub fn apply_binding(&mut self, commands: &mut CommandRegistry) -> bool {
        let Some(ref cmd_id) = self.selected_command else {
            self.status_message = Some("Select a command first.".to_owned());
            return false;
        };
        let Some(chord) = self.build_chord() else {
            self.status_message = Some(format!("Invalid key: '{}'", self.key_name));
            return false;
        };
        commands.bind(self.context, chord, cmd_id);
        self.cache_valid = false;
        self.status_message = Some(format!(
            "Bound {} -> {} ({:?})",
            chord.display_en(),
            cmd_id,
            self.context
        ));
        true
    }

    fn sync_cache(&mut self, filter: &str, commands: &CommandRegistry, catalog: &Catalog) {
        let loc = catalog.locale();
        if self.cache_valid
            && self.cache_context == self.context
            && self.cache_locale == Some(loc)
            && self.cache_filter == filter
        {
            return;
        }
        self.cache_context = self.context;
        self.cache_locale = Some(loc);
        self.cache_filter.clear();
        self.cache_filter.push_str(filter);
        self.cached_conflict_count = commands.conflicts().len();

        let bindings = commands.bindings_for_context(self.context);
        let mut by_cmd: HashMap<&str, Vec<KeyChord>> = HashMap::with_capacity(bindings.len());
        for (chord, id) in &bindings {
            by_cmd.entry(id.as_str()).or_default().push(*chord);
        }

        let q = filter.to_ascii_lowercase();
        self.cached_rows.clear();
        for cmd in commands::COMMANDS {
            if !q.is_empty() {
                let id_match = contains_ascii_ci(cmd.id, &q);
                let name_match = catalog
                    .get(cmd.ftl_name)
                    .is_some_and(|n| contains_ascii_ci(n, &q));
                if !id_match && !name_match {
                    continue;
                }
            }
            let chords = by_cmd.get(cmd.id);
            let first_chord = chords.and_then(|v| v.first().copied());
            let mut label = String::with_capacity(cmd.id.len() + 20);
            label.push_str(cmd.id);
            label.push_str("  [");
            if let Some(list) = chords {
                for (idx, chord) in list.iter().enumerate() {
                    if idx > 0 {
                        label.push_str(", ");
                    }
                    let _ = write!(label, "{}", chord.display_en());
                }
            } else {
                label.push_str("(unbound)");
            }
            label.push(']');
            self.cached_rows.push(CachedCommandRow {
                id: cmd.id,
                label,
                first_chord,
            });
        }
        self.cache_valid = true;
    }

    fn edit_header_text(&mut self, catalog: &Catalog) -> &str {
        let loc = catalog.locale();
        let needs_rebuild = match &self.edit_header_key {
            Some((prev_cmd, prev_loc)) => {
                *prev_loc != loc || prev_cmd.as_deref() != self.selected_command.as_deref()
            }
            None => true,
        };
        if needs_rebuild || self.edit_header_buf.is_empty() {
            let sel_label = self.selected_command.as_deref().unwrap_or_else(|| {
                catalog
                    .get("prefs-hotkeys-click-above")
                    .unwrap_or("(click a command above)")
            });
            if !catalog.format_into(
                "prefs-hotkeys-edit-for",
                &[("cmd", sel_label)],
                &mut self.edit_header_buf,
            ) {
                self.edit_header_buf.clear();
                let _ = write!(self.edit_header_buf, "Edit binding for: {sel_label}");
            }
            self.edit_header_key = Some((self.selected_command.clone(), loc));
        }
        &self.edit_header_buf
    }

    fn capture_button_text(&mut self, catalog: &Catalog) -> &str {
        if self.capturing {
            return catalog
                .get("prefs-hotkeys-press-combo")
                .unwrap_or("Press a key combination (Esc to cancel)...");
        }
        let loc = catalog.locale();
        let matches = self
            .capture_btn_key
            .as_ref()
            .is_some_and(|(c, a, s, k, l)| {
                *c == self.mod_ctrl
                    && *a == self.mod_alt
                    && *s == self.mod_shift
                    && k == &self.key_name
                    && *l == loc
            });
        if !matches || self.capture_btn_buf.is_empty() {
            let current_none = catalog.get("prefs-hotkeys-none").unwrap_or("None");
            let current_disp;
            let current_ref = if let Some(chord) = self.build_chord() {
                current_disp = chord.display_en();
                current_disp.as_str()
            } else {
                current_none
            };
            if !catalog.format_into(
                "prefs-hotkeys-press-new",
                &[("chord", current_ref)],
                &mut self.capture_btn_buf,
            ) {
                self.capture_btn_buf.clear();
                let _ = write!(
                    self.capture_btn_buf,
                    "Press new key...  [Current: {current_ref}]"
                );
            }
            self.capture_btn_key = Some((
                self.mod_ctrl,
                self.mod_alt,
                self.mod_shift,
                self.key_name.clone(),
                loc,
            ));
        }
        &self.capture_btn_buf
    }
}

#[inline]
fn contains_ascii_ci(haystack: &str, needle_lower: &str) -> bool {
    let h = haystack.as_bytes();
    let n = needle_lower.as_bytes();
    if n.is_empty() {
        return true;
    }
    if n.len() > h.len() {
        return false;
    }
    let first = n[0];
    let limit = h.len() - n.len();
    let mut i = 0;
    while i <= limit {
        if h[i].to_ascii_lowercase() == first {
            let mut matched = true;
            let mut j = 1;
            while j < n.len() {
                if h[i + j].to_ascii_lowercase() != n[j] {
                    matched = false;
                    break;
                }
                j += 1;
            }
            if matched {
                return true;
            }
        }
        i += 1;
    }
    false
}

/// Maps an `egui::Key` to its canonical Aegisub key name string.
#[must_use]
pub const fn egui_key_to_name(key: Key) -> Option<&'static str> {
    match key {
        Key::A => Some("A"),
        Key::B => Some("B"),
        Key::C => Some("C"),
        Key::D => Some("D"),
        Key::E => Some("E"),
        Key::F => Some("F"),
        Key::G => Some("G"),
        Key::H => Some("H"),
        Key::I => Some("I"),
        Key::J => Some("J"),
        Key::K => Some("K"),
        Key::L => Some("L"),
        Key::M => Some("M"),
        Key::N => Some("N"),
        Key::O => Some("O"),
        Key::P => Some("P"),
        Key::Q => Some("Q"),
        Key::R => Some("R"),
        Key::S => Some("S"),
        Key::T => Some("T"),
        Key::U => Some("U"),
        Key::V => Some("V"),
        Key::W => Some("W"),
        Key::X => Some("X"),
        Key::Y => Some("Y"),
        Key::Z => Some("Z"),
        Key::Num0 => Some("0"),
        Key::Num1 => Some("1"),
        Key::Num2 => Some("2"),
        Key::Num3 => Some("3"),
        Key::Num4 => Some("4"),
        Key::Num5 => Some("5"),
        Key::Num6 => Some("6"),
        Key::Num7 => Some("7"),
        Key::Num8 => Some("8"),
        Key::Num9 => Some("9"),
        Key::F1 => Some("F1"),
        Key::F2 => Some("F2"),
        Key::F3 => Some("F3"),
        Key::F4 => Some("F4"),
        Key::F5 => Some("F5"),
        Key::F6 => Some("F6"),
        Key::F7 => Some("F7"),
        Key::F8 => Some("F8"),
        Key::F9 => Some("F9"),
        Key::F10 => Some("F10"),
        Key::F11 => Some("F11"),
        Key::F12 => Some("F12"),
        Key::Space => Some("Space"),
        Key::Enter => Some("Return"),
        Key::Tab => Some("Tab"),
        Key::Backspace => Some("Backspace"),
        Key::Delete => Some("Delete"),
        Key::Insert => Some("Insert"),
        Key::Home => Some("Home"),
        Key::End => Some("End"),
        Key::PageUp => Some("PageUp"),
        Key::PageDown => Some("PageDown"),
        Key::ArrowLeft => Some("Left"),
        Key::ArrowRight => Some("Right"),
        Key::ArrowUp => Some("Up"),
        Key::ArrowDown => Some("Down"),
        Key::Minus => Some("-"),
        Key::Equals | Key::Plus => Some("="),
        Key::OpenBracket => Some("["),
        Key::CloseBracket => Some("]"),
        Key::Semicolon => Some(";"),
        Key::Quote => Some("'"),
        Key::Comma => Some(","),
        Key::Period => Some("."),
        Key::Slash => Some("/"),
        Key::Backslash => Some("\\"),
        Key::Backtick => Some("`"),
        _ => None,
    }
}

fn context_label(ctx: HotkeyContext, catalog: &Catalog) -> &'static str {
    let (key, fallback) = match ctx {
        HotkeyContext::Default => ("prefs-hotkeys-ctx-default", "Default (Global)"),
        HotkeyContext::Always => ("prefs-hotkeys-ctx-always", "Always"),
        HotkeyContext::MainFrame => ("prefs-hotkeys-ctx-main", "Main Frame"),
        HotkeyContext::Audio => ("prefs-hotkeys-ctx-audio", "Audio"),
        HotkeyContext::Video => ("prefs-hotkeys-ctx-video", "Video"),
        HotkeyContext::SubtitleGrid => ("prefs-hotkeys-ctx-grid", "Subtitle Grid"),
        HotkeyContext::SubtitleEditBox => ("prefs-hotkeys-ctx-editbox", "Edit Box"),
        HotkeyContext::Timing => ("prefs-hotkeys-ctx-timing", "Timing"),
        HotkeyContext::Karaoke => ("prefs-hotkeys-ctx-karaoke", "Karaoke"),
        HotkeyContext::StylingAssistant => ("prefs-hotkeys-ctx-styling", "Styling Assistant"),
    };
    catalog.get(key).unwrap_or(fallback)
}

/// Renders the interactive Context Hotkey Editor inside the Preferences `Hotkeys` page.
#[allow(clippy::too_many_lines)]
pub fn show_hotkeys_editor_page(
    ui: &mut Ui,
    filter: &mut String,
    editor: &mut HotkeyEditorState,
    commands: &mut CommandRegistry,
    catalog: &Catalog,
) {
    // Poll live keyboard input when capture mode is armed.
    if editor.capturing {
        let captured: Option<(Key, Modifiers)> = ui.ctx().input(|i| {
            for ev in &i.events {
                if let Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    ..
                } = *ev
                {
                    return Some((key, modifiers));
                }
            }
            None
        });
        if let Some((key, mods)) = captured {
            let _ = editor.capture_key_event(key, mods);
        }
    }

    ui.heading(catalog.get("prefs-page-hotkeys").unwrap_or("Hotkeys"));

    // 1. Context selector + Filter + Reset
    ui.horizontal_wrapped(|ui| {
        ui.label(catalog.get("prefs-hotkeys-context").unwrap_or("Context:"));
        egui::ComboBox::from_id_salt("prefs_hotkeys_context")
            .selected_text(context_label(editor.context, catalog))
            .width(150.0)
            .show_ui(ui, |ui| {
                for &(ctx, _) in EDITABLE_CONTEXTS {
                    ui.selectable_value(&mut editor.context, ctx, context_label(ctx, catalog));
                }
            });

        ui.label(catalog.get("prefs-hotkeys-filter").unwrap_or("Filter:"));
        ui.add(
            egui::TextEdit::singleline(filter)
                .hint_text(
                    catalog
                        .get("prefs-hotkeys-search-hint")
                        .unwrap_or("Search command..."),
                )
                .desired_width(140.0),
        );

        if ui
            .button(
                catalog
                    .get("prefs-hotkeys-reset")
                    .unwrap_or("Reset Defaults"),
            )
            .clicked()
        {
            commands.reset_to_defaults();
            editor.invalidate_cache();
            editor.status_message = Some(
                catalog
                    .get("prefs-hotkeys-reset-done")
                    .unwrap_or("Restored default hotkeys.")
                    .to_owned(),
            );
        }
    });

    editor.sync_cache(filter, commands, catalog);

    let err_color = ui.visuals().error_fg_color;
    if editor.cached_conflict_count > 0 {
        let cnt = editor.cached_conflict_count.to_string();
        let mut msg = String::new();
        if !catalog.format_into("prefs-hotkeys-conflicts", &[("count", &cnt)], &mut msg) {
            msg = format!("Registered conflicts: {}", editor.cached_conflict_count);
        }
        ui.colored_label(err_color, msg);
    }

    ui.separator();

    // 2. Virtualized scrollable command + binding list for the selected context
    let mut unbind_chord: Option<KeyChord> = None;
    let mut clicked_cmd: Option<&'static str> = None;
    let row_height = ui
        .spacing()
        .interact_size
        .y
        .max(ui.text_style_height(&egui::TextStyle::Body) + 4.0);
    let unbind_lbl = catalog.get("prefs-hotkeys-unbind").unwrap_or("Unbind");

    ScrollArea::vertical()
        .id_salt("prefs_hotkeys_list")
        .max_height(155.0)
        .show_rows(ui, row_height, editor.cached_rows.len(), |ui, range| {
            for row in &editor.cached_rows[range] {
                let selected = editor.selected_command.as_deref() == Some(row.id);
                ui.horizontal(|ui| {
                    if ui.selectable_label(selected, &row.label).clicked() {
                        clicked_cmd = Some(row.id);
                    }
                    if let Some(first_chord) = row.first_chord
                        && ui.small_button(unbind_lbl).clicked()
                    {
                        unbind_chord = Some(first_chord);
                    }
                });
            }
        });

    if let Some(id) = clicked_cmd {
        editor.selected_command = Some(id.to_owned());
    }

    if let Some(chord) = unbind_chord {
        commands.unbind(editor.context, chord);
        editor.invalidate_cache();
        let chord_str = chord.display_en();
        let ctx_str = context_label(editor.context, catalog);
        let mut msg = String::new();
        if !catalog.format_into(
            "prefs-hotkeys-unbound",
            &[("chord", &chord_str), ("context", ctx_str)],
            &mut msg,
        ) {
            msg = format!("Unbound {chord_str} in {ctx_str}");
        }
        editor.status_message = Some(msg);
    }

    ui.separator();

    // 3. Inline Aegisub-style "Press the new key" capture field + manual chord builder
    ui.group(|ui| {
        ui.label(RichText::new(editor.edit_header_text(catalog)).strong());

        ui.horizontal(|ui| {
            let capturing = editor.capturing;
            let cap_label = editor.capture_button_text(catalog);
            let btn = if capturing {
                egui::Button::new(RichText::new(cap_label).strong())
                    .fill(ui.visuals().selection.bg_fill)
            } else {
                egui::Button::new(cap_label)
            };
            if ui.add(btn).clicked() {
                editor.capturing = !editor.capturing;
            }
        });

        ui.horizontal_wrapped(|ui| {
            ui.checkbox(&mut editor.mod_ctrl, "Ctrl");
            ui.checkbox(&mut editor.mod_alt, "Alt");
            ui.checkbox(&mut editor.mod_shift, "Shift");
            egui::ComboBox::from_id_salt("prefs_hotkeys_key")
                .selected_text(&editor.key_name)
                .width(84.0)
                .show_ui(ui, |ui| {
                    for &k in KEY_CHOICES {
                        if ui.selectable_label(editor.key_name == k, k).clicked() {
                            k.clone_into(&mut editor.key_name);
                        }
                    }
                });
            if ui
                .button(
                    catalog
                        .get("prefs-hotkeys-bind-update")
                        .unwrap_or("Bind / Update"),
                )
                .clicked()
            {
                let _ = editor.apply_binding(commands);
            }
        });

        // Pre-save conflict warning banner
        if let Some(conflict_cmd) = editor.preview_conflict(commands) {
            let chord_disp = editor
                .build_chord()
                .map_or_else(String::new, KeyChord::display_en);
            let ctx_str = context_label(editor.context, catalog);
            let mut msg = String::new();
            if !catalog.format_into(
                "prefs-hotkeys-conflict-msg",
                &[
                    ("chord", &chord_disp),
                    ("cmd", &conflict_cmd),
                    ("context", ctx_str),
                ],
                &mut msg,
            ) {
                msg = format!(
                    "Conflict: {chord_disp} is already bound to '{conflict_cmd}' in {ctx_str}."
                );
            }
            ui.colored_label(err_color, msg);
        }

        if let Some(ref msg) = editor.status_message {
            ui.small(msg);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use i18n_catalog::Locale;

    #[test]
    fn key_capture_handles_backspace_brackets_and_escape() {
        let mut st = HotkeyEditorState {
            capturing: true,
            ..Default::default()
        };
        assert!(st.capture_key_event(Key::Backspace, Modifiers::NONE));
        assert!(!st.capturing);
        assert_eq!(st.key_name, "Backspace");

        st.capturing = true;
        assert!(st.capture_key_event(Key::OpenBracket, Modifiers::CTRL));
        assert_eq!(st.key_name, "[");
        assert!(st.mod_ctrl);

        st.capturing = true;
        assert!(st.capture_key_event(Key::Escape, Modifiers::NONE));
        assert!(!st.capturing);
        assert_eq!(st.key_name, "[");
    }

    #[test]
    fn hotkey_cache_invalidates_on_bind_and_filter() {
        let mut reg = CommandRegistry::new_default();
        let cat = Catalog::for_locale(Locale::En);
        let mut st = HotkeyEditorState::default();
        st.sync_cache("", &reg, &cat);
        let total = st.cached_rows.len();
        assert!(total > 10);

        st.sync_cache("subtitle/open", &reg, &cat);
        assert!(st.cached_rows.len() < total);
        assert!(st.cached_rows.iter().any(|r| r.id == "subtitle/open"));

        st.selected_command = Some("subtitle/open".to_owned());
        st.mod_ctrl = true;
        st.mod_alt = true;
        st.key_name = "F9".to_owned();
        assert!(st.apply_binding(&mut reg));
        assert!(!st.cache_valid);
    }

    #[test]
    fn hotkey_cache_invalidates_on_locale_change() {
        let reg = CommandRegistry::new_default();
        let cat_en = Catalog::for_locale(Locale::En);
        let cat_vi = Catalog::for_locale(Locale::Vi);
        let mut st = HotkeyEditorState::default();

        // Pick a command whose English and Vietnamese localized names differ.
        let sample = commands::COMMANDS
            .iter()
            .find_map(|cmd| {
                let en = cat_en.get(cmd.ftl_name)?;
                let vi = cat_vi.get(cmd.ftl_name)?;
                (en != vi && !vi.is_empty()).then_some((cmd.id, vi))
            })
            .expect("at least one localized command name");

        st.sync_cache(sample.1, &reg, &cat_en);
        let en_matched = st.cached_rows.iter().any(|r| r.id == sample.0);
        st.sync_cache(sample.1, &reg, &cat_vi);
        let vi_matched = st.cached_rows.iter().any(|r| r.id == sample.0);
        assert!(
            vi_matched,
            "Vietnamese query '{}' must match {} after locale switch (en_matched={en_matched})",
            sample.1, sample.0
        );
    }
}
