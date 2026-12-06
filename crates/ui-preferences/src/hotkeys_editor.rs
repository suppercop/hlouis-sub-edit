//! Interactive context-aware Hotkey Editor page inside Preferences (`egui 0.37`),
//! featuring Aegisub-style "press the new key" live capture (Esc cancels), manual
//! modifier + key controls, and pre-save conflict detection.

use commands::{CommandRegistry, HotkeyContext, KeyChord};
use egui::{Color32, Event, Galley, Key, Modifiers, ScrollArea, Sense, TextStyle, Ui, Vec2};
use i18n_catalog::{Catalog, Locale};
use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::Arc;
use ui_theme::GalleyEpoch;

/// Contexts exposed in the Preferences Hotkey Editor dropdown (all 10 contexts).
pub const EDITABLE_CONTEXTS: &[(HotkeyContext, &str)] = &[
    (HotkeyContext::Default, "Default (Global)"),
    (HotkeyContext::Always, "Always"),
    (HotkeyContext::MainFrame, "Main Frame"),
    (HotkeyContext::Audio, "Audio"),
    (HotkeyContext::Video, "Video"),
    (HotkeyContext::SubtitleGrid, "Subtitle Grid"),
    (HotkeyContext::SubtitleEditBox, "Edit Box"),
    (HotkeyContext::Timing, "Timing"),
    (HotkeyContext::Karaoke, "Karaoke"),
    (HotkeyContext::StylingAssistant, "Styling Assistant"),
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
    "+",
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
    galley: Option<Arc<Galley>>,
}

#[derive(Clone)]
struct ConflictMsgCache {
    context: HotkeyContext,
    mod_ctrl: bool,
    mod_alt: bool,
    mod_shift: bool,
    key_name: String,
    conflict_cmd: String,
    galley: Arc<Galley>,
}

#[derive(Clone, Default)]
struct HotkeyGalleyCache {
    epoch: GalleyEpoch,
    generation: u64,
    locale: Option<Locale>,
    font_sizes: (u32, u32, u32),
    body_font: Option<egui::FontId>,
    heading: Option<Arc<Galley>>,
    context_lbl: Option<Arc<Galley>>,
    filter_lbl: Option<Arc<Galley>>,
    search_hint: &'static str,
    reset_btn: Option<Arc<Galley>>,
    unbind_btn: Option<Arc<Galley>>,
    bind_btn: Option<Arc<Galley>>,
    mod_ctrl: Option<Arc<Galley>>,
    mod_alt: Option<Arc<Galley>>,
    mod_shift: Option<Arc<Galley>>,
    ctx_labels: [&'static str; 10],
    edit_header_galley: Option<Arc<Galley>>,
    capture_btn_galley: Option<(bool, Arc<Galley>)>,
    conflict_count_galley: Option<(usize, Arc<Galley>)>,
    conflict_msg_cache: Option<ConflictMsgCache>,
}

impl std::fmt::Debug for HotkeyGalleyCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HotkeyGalleyCache")
            .field("generation", &self.generation)
            .field("locale", &self.locale)
            .finish_non_exhaustive()
    }
}

impl HotkeyGalleyCache {
    #[allow(clippy::too_many_lines)]
    fn sync(&mut self, ui: &Ui, catalog: &Catalog) {
        let epoch_gen = self.epoch.sync(ui.ctx());
        let loc = catalog.locale();
        let style = ui.style();
        let body_font = TextStyle::Body.resolve(style);
        let button_font = TextStyle::Button.resolve(style);
        let heading_font = TextStyle::Heading.resolve(style);
        let sizes = (
            body_font.size.to_bits(),
            button_font.size.to_bits(),
            heading_font.size.to_bits(),
        );
        if self.generation == epoch_gen
            && self.locale == Some(loc)
            && self.font_sizes == sizes
            && self.heading.is_some()
        {
            return;
        }

        ui.ctx().fonts_mut(|f| {
            let mut layout = |text: &str, font: &egui::FontId| {
                f.layout_no_wrap(text.to_owned(), font.clone(), Color32::PLACEHOLDER)
            };
            self.heading = Some(layout(
                catalog.get("prefs-page-hotkeys").unwrap_or("Hotkeys"),
                &heading_font,
            ));
            self.context_lbl = Some(layout(
                catalog.get("prefs-hotkeys-context").unwrap_or("Context:"),
                &body_font,
            ));
            self.filter_lbl = Some(layout(
                catalog.get("prefs-hotkeys-filter").unwrap_or("Filter:"),
                &body_font,
            ));
            self.reset_btn = Some(layout(
                catalog
                    .get("prefs-hotkeys-reset")
                    .unwrap_or("Reset Defaults"),
                &button_font,
            ));
            self.unbind_btn = Some(layout(
                catalog.get("prefs-hotkeys-unbind").unwrap_or("Unbind"),
                &button_font,
            ));
            self.bind_btn = Some(layout(
                catalog
                    .get("prefs-hotkeys-bind-update")
                    .unwrap_or("Bind / Update"),
                &button_font,
            ));
            self.mod_ctrl = Some(layout("Ctrl", &body_font));
            self.mod_alt = Some(layout("Alt", &body_font));
            self.mod_shift = Some(layout("Shift", &body_font));
        });
        self.search_hint = catalog
            .get("prefs-hotkeys-search-hint")
            .unwrap_or("Search command...");
        self.ctx_labels = [
            context_label(HotkeyContext::Always, catalog),
            context_label(HotkeyContext::Default, catalog),
            context_label(HotkeyContext::MainFrame, catalog),
            context_label(HotkeyContext::SubtitleGrid, catalog),
            context_label(HotkeyContext::SubtitleEditBox, catalog),
            context_label(HotkeyContext::Audio, catalog),
            context_label(HotkeyContext::Video, catalog),
            context_label(HotkeyContext::Timing, catalog),
            context_label(HotkeyContext::Karaoke, catalog),
            context_label(HotkeyContext::StylingAssistant, catalog),
        ];
        self.body_font = Some(body_font);
        self.edit_header_galley = None;
        self.capture_btn_galley = None;
        self.conflict_count_galley = None;
        self.conflict_msg_cache = None;
        self.generation = epoch_gen;
        self.locale = Some(loc);
        self.font_sizes = sizes;
    }

    #[inline]
    const fn context_str(&self, ctx: HotkeyContext) -> &'static str {
        let idx = match ctx {
            HotkeyContext::Always => 0,
            HotkeyContext::Default => 1,
            HotkeyContext::MainFrame => 2,
            HotkeyContext::SubtitleGrid => 3,
            HotkeyContext::SubtitleEditBox => 4,
            HotkeyContext::Audio => 5,
            HotkeyContext::Video => 6,
            HotkeyContext::Timing => 7,
            HotkeyContext::Karaoke => 8,
            HotkeyContext::StylingAssistant => 9,
        };
        self.ctx_labels[idx]
    }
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
    rows_galley_key: (u64, u32),
    chrome_cache: HotkeyGalleyCache,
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
            rows_galley_key: (0, 0),
            chrome_cache: HotkeyGalleyCache::default(),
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
        self.capture_key_event_locale(key, modifiers, Locale::En)
    }

    /// Locale-aware variant of [`Self::capture_key_event`].
    pub fn capture_key_event_locale(
        &mut self,
        key: Key,
        modifiers: Modifiers,
        locale: Locale,
    ) -> bool {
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
                .map(|c| format!("Captured {} (not yet saved).", format_chord(c, locale)));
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
        commands.rebind(self.context, chord, cmd_id);
        self.cache_valid = false;
        let loc = self.cache_locale.unwrap_or(Locale::En);
        self.status_message = Some(format!(
            "Bound {} -> {} ({:?})",
            format_chord(chord, loc),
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
                    let _ = write!(label, "{}", format_chord(*chord, loc));
                }
            } else {
                label.push_str("(unbound)");
            }
            label.push(']');
            self.cached_rows.push(CachedCommandRow {
                id: cmd.id,
                label,
                first_chord,
                galley: None,
            });
        }
        self.chrome_cache.conflict_count_galley = None;
        self.chrome_cache.conflict_msg_cache = None;
        self.cache_valid = true;
    }

    fn edit_header_text(&mut self, catalog: &Catalog) -> bool {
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
        needs_rebuild
    }

    fn sync_capture_button_buf(&mut self, catalog: &Catalog) -> bool {
        if self.capturing {
            return false;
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
        let rebuilt = !matches || self.capture_btn_buf.is_empty();
        if rebuilt {
            let current_none = catalog.get("prefs-hotkeys-none").unwrap_or("None");
            let current_disp;
            let current_ref = if let Some(chord) = self.build_chord() {
                current_disp = format_chord(chord, loc);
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
        rebuilt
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
        Key::Escape => Some("Escape"),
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
        Key::Equals => Some("="),
        Key::Plus => Some("+"),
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

/// Converts an `egui` `(Key, Modifiers)` event directly into a [`KeyChord`], shared between
/// the Hotkey Editor and `ui-shell` keyboard dispatch.
#[must_use]
pub fn egui_key_to_chord(key: Key, mods: Modifiers) -> Option<KeyChord> {
    let name = egui_key_to_name(key)?;
    let mut m = 0u8;
    if mods.ctrl || mods.command {
        m |= KeyChord::CTRL;
    }
    if mods.alt {
        m |= KeyChord::ALT;
    }
    if mods.shift {
        m |= KeyChord::SHIFT;
    }
    KeyChord::from_parts(m, name)
}

#[inline]
fn format_chord(chord: KeyChord, locale: Locale) -> String {
    if locale == Locale::Vi {
        chord.display_vi()
    } else {
        chord.display_en()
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

#[inline]
fn paint_colored_galley(ui: &mut Ui, galley: &Arc<Galley>, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(galley.size(), Sense::hover());
    if ui.is_rect_visible(rect) {
        ui.painter().galley(rect.min, Arc::clone(galley), color);
    }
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
    let filter_id = ui.make_persistent_id("prefs_hotkeys_filter_input");
    let filter_focused = ui.memory(|m| m.has_focus(filter_id));

    // Poll live keyboard input when capture mode is armed and filter does not own focus.
    if editor.capturing && !filter_focused && !ui.ctx().egui_wants_keyboard_input() {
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
        if let Some((key, mods)) = captured
            && editor.capture_key_event_locale(key, mods, catalog.locale())
        {
            ui.ctx().input_mut(|i| {
                let _ = i.consume_key(mods, key);
                if key == Key::Escape {
                    let _ = i.consume_key(Modifiers::NONE, Key::Escape);
                }
            });
        }
    }

    editor.chrome_cache.sync(ui, catalog);
    let cur_row_key = (
        editor.chrome_cache.generation,
        editor.chrome_cache.font_sizes.0,
    );
    if editor.rows_galley_key != cur_row_key {
        for row in &mut editor.cached_rows {
            row.galley = None;
        }
        editor.rows_galley_key = cur_row_key;
    }

    if let Some(ref heading) = editor.chrome_cache.heading {
        crate::paint_galley(ui, heading);
    }

    // 1. Context selector + Filter + Reset
    ui.horizontal_wrapped(|ui| {
        if let Some(ref ctx_lbl) = editor.chrome_cache.context_lbl {
            crate::paint_galley(ui, ctx_lbl);
        }
        let sel_ctx_label = editor.chrome_cache.context_str(editor.context);
        let ctx_labels = editor.chrome_cache.ctx_labels;
        let idx_for = |c: HotkeyContext| -> usize {
            match c {
                HotkeyContext::Always => 0,
                HotkeyContext::Default => 1,
                HotkeyContext::MainFrame => 2,
                HotkeyContext::SubtitleGrid => 3,
                HotkeyContext::SubtitleEditBox => 4,
                HotkeyContext::Audio => 5,
                HotkeyContext::Video => 6,
                HotkeyContext::Timing => 7,
                HotkeyContext::Karaoke => 8,
                HotkeyContext::StylingAssistant => 9,
            }
        };
        egui::ComboBox::from_id_salt("prefs_hotkeys_context")
            .selected_text(sel_ctx_label)
            .width(150.0)
            .show_ui(ui, |ui| {
                for &(ctx, _) in EDITABLE_CONTEXTS {
                    ui.selectable_value(&mut editor.context, ctx, ctx_labels[idx_for(ctx)]);
                }
            });

        if let Some(ref filter_lbl) = editor.chrome_cache.filter_lbl {
            crate::paint_galley(ui, filter_lbl);
        }
        let filter_resp = ui.add(
            egui::TextEdit::singleline(filter)
                .id(filter_id)
                .hint_text(editor.chrome_cache.search_hint)
                .desired_width(140.0),
        );
        if filter_resp.gained_focus() || filter_resp.has_focus() {
            editor.capturing = false;
        }

        let reset_clicked = editor
            .chrome_cache
            .reset_btn
            .as_ref()
            .is_some_and(|g| crate::fast_button(ui, g));
        if reset_clicked {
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
        let count = editor.cached_conflict_count;
        let rebuild = editor
            .chrome_cache
            .conflict_count_galley
            .as_ref()
            .is_none_or(|(c, _)| *c != count);
        if rebuild {
            let cnt = count.to_string();
            let mut msg = String::new();
            if !catalog.format_into("prefs-hotkeys-conflicts", &[("count", &cnt)], &mut msg) {
                msg = format!("Registered conflicts: {count}");
            }
            let font = editor
                .chrome_cache
                .body_font
                .clone()
                .unwrap_or_else(|| TextStyle::Body.resolve(ui.style()));
            let g = ui
                .ctx()
                .fonts_mut(|f| f.layout_no_wrap(msg, font, Color32::PLACEHOLDER));
            editor.chrome_cache.conflict_count_galley = Some((count, g));
        }
        if let Some((_, ref g)) = editor.chrome_cache.conflict_count_galley {
            paint_colored_galley(ui, g, err_color);
        }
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
    let body_font = editor
        .chrome_cache
        .body_font
        .clone()
        .unwrap_or_else(|| TextStyle::Body.resolve(ui.style()));
    let unbind_galley = editor.chrome_cache.unbind_btn.clone();
    let selected_cmd = editor.selected_command.clone();
    let ctx_ui = ui.ctx().clone();

    ScrollArea::vertical()
        .id_salt("prefs_hotkeys_list")
        .max_height(155.0)
        .show_rows(ui, row_height, editor.cached_rows.len(), |ui, range| {
            let pad = ui.spacing().button_padding;
            let gap = ui.spacing().item_spacing.x;
            let avail_w = ui.available_width().max(240.0);
            let unbind_w = unbind_galley
                .as_ref()
                .map_or(0.0, |g| g.size().x + pad.x * 2.0);
            let enabled = ui.is_enabled();
            for row in &mut editor.cached_rows[range] {
                let selected = selected_cmd.as_deref() == Some(row.id);
                let label_g = row.galley.get_or_insert_with(|| {
                    ctx_ui.fonts_mut(|f| {
                        f.layout_no_wrap(row.label.clone(), body_font.clone(), Color32::PLACEHOLDER)
                    })
                });
                let (_, row_rect) = ui.allocate_space(Vec2::new(avail_w, row_height));
                let has_unbind = row.first_chord.is_some() && unbind_galley.is_some();
                let max_lbl_w = (avail_w - if has_unbind { unbind_w + gap } else { 0.0 }).max(40.0);
                let lbl_w = (label_g.size().x + pad.x * 2.0).min(max_lbl_w);
                let lbl_rect =
                    egui::Rect::from_min_size(row_rect.min, Vec2::new(lbl_w, row_height));
                let lbl_resp = ui.interact(
                    lbl_rect,
                    ui.scope_id().with(("hk_row", row.id)),
                    Sense::click(),
                );
                lbl_resp.widget_info(|| {
                    egui::WidgetInfo::selected(
                        egui::Role::Button,
                        enabled,
                        selected,
                        label_g.text(),
                    )
                });
                if ui.is_rect_visible(lbl_rect) {
                    let visuals = ui.style().interact_selectable(&lbl_resp, selected);
                    let painter = ui.painter();
                    if selected || lbl_resp.hovered() || lbl_resp.has_focus() {
                        painter.rect(
                            lbl_rect,
                            visuals.corner_radius,
                            visuals.bg_fill,
                            visuals.bg_stroke,
                            egui::StrokeKind::Inside,
                        );
                    }
                    let text_pos = egui::pos2(
                        lbl_rect.min.x + pad.x,
                        lbl_rect.center().y - label_g.size().y * 0.5,
                    );
                    painter.with_clip_rect(lbl_rect).galley(
                        text_pos,
                        Arc::clone(label_g),
                        visuals.text_color(),
                    );
                }
                if lbl_resp.clicked() {
                    clicked_cmd = Some(row.id);
                }

                if let (Some(first_chord), Some(ub_g)) = (row.first_chord, unbind_galley.as_ref()) {
                    let ub_h = (ub_g.size().y + 4.0).min(row_height);
                    let ub_rect = egui::Rect::from_min_size(
                        egui::pos2(lbl_rect.max.x + gap, row_rect.center().y - ub_h * 0.5),
                        Vec2::new(unbind_w, ub_h),
                    );
                    let ub_resp = ui.interact(
                        ub_rect,
                        ui.scope_id().with(("hk_unbind", row.id)),
                        Sense::click(),
                    );
                    ub_resp.widget_info(|| {
                        egui::WidgetInfo::labeled(egui::Role::Button, enabled, ub_g.text())
                    });
                    if ui.is_rect_visible(ub_rect) {
                        let visuals = ui.style().interact(&ub_resp);
                        let painter = ui.painter();
                        painter.rect(
                            ub_rect,
                            visuals.corner_radius,
                            visuals.weak_bg_fill,
                            visuals.bg_stroke,
                            egui::StrokeKind::Inside,
                        );
                        let pos = egui::pos2(
                            ub_rect.center().x - ub_g.size().x * 0.5,
                            ub_rect.center().y - ub_g.size().y * 0.5,
                        );
                        painter.galley(pos, Arc::clone(ub_g), visuals.text_color());
                    }
                    if ub_resp.clicked() {
                        unbind_chord = Some(first_chord);
                    }
                }
            }
        });

    if let Some(id) = clicked_cmd {
        editor.selected_command = Some(id.to_owned());
    }

    if let Some(chord) = unbind_chord {
        commands.unbind(editor.context, chord);
        editor.invalidate_cache();
        let chord_str = format_chord(chord, catalog.locale());
        let ctx_str = editor.chrome_cache.context_str(editor.context);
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
        let hdr_rebuilt = editor.edit_header_text(catalog);
        if hdr_rebuilt || editor.chrome_cache.edit_header_galley.is_none() {
            let font = editor
                .chrome_cache
                .body_font
                .clone()
                .unwrap_or_else(|| TextStyle::Body.resolve(ui.style()));
            let g = ui.ctx().fonts_mut(|f| {
                f.layout_no_wrap(editor.edit_header_buf.clone(), font, Color32::PLACEHOLDER)
            });
            editor.chrome_cache.edit_header_galley = Some(g);
        }
        if let Some(ref hdr_g) = editor.chrome_cache.edit_header_galley {
            paint_colored_galley(ui, hdr_g, ui.visuals().strong_text_color());
        }

        ui.horizontal(|ui| {
            let capturing = editor.capturing;
            let cap_rebuilt = editor.sync_capture_button_buf(catalog);
            let need_cap_galley = cap_rebuilt
                || editor
                    .chrome_cache
                    .capture_btn_galley
                    .as_ref()
                    .is_none_or(|(prev_cap, _)| *prev_cap != capturing);
            if need_cap_galley {
                let button_font = TextStyle::Button.resolve(ui.style());
                let text = if capturing {
                    catalog
                        .get("prefs-hotkeys-press-combo")
                        .unwrap_or("Press a key combination (Esc to cancel)...")
                        .to_owned()
                } else {
                    editor.capture_btn_buf.clone()
                };
                let g = ui
                    .ctx()
                    .fonts_mut(|f| f.layout_no_wrap(text, button_font, Color32::PLACEHOLDER));
                editor.chrome_cache.capture_btn_galley = Some((capturing, g));
            }
            if let Some((_, ref cap_g)) = editor.chrome_cache.capture_btn_galley {
                if capturing {
                    let pad = ui.spacing().button_padding;
                    let size = Vec2::new(
                        cap_g.size().x + pad.x * 2.0,
                        (cap_g.size().y + pad.y * 2.0).max(ui.spacing().interact_size.y),
                    );
                    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
                    resp.widget_info(|| {
                        egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), cap_g.text())
                    });
                    if ui.is_rect_visible(rect) {
                        let visuals = ui.style().interact(&resp);
                        let painter = ui.painter();
                        painter.rect(
                            rect,
                            visuals.corner_radius,
                            ui.visuals().selection.bg_fill,
                            visuals.bg_stroke,
                            egui::StrokeKind::Inside,
                        );
                        let pos = egui::pos2(
                            rect.center().x - cap_g.size().x * 0.5,
                            rect.center().y - cap_g.size().y * 0.5,
                        );
                        painter.galley(pos, Arc::clone(cap_g), visuals.text_color());
                    }
                    if resp.clicked() {
                        editor.capturing = false;
                    }
                } else if crate::fast_button(ui, cap_g) {
                    editor.capturing = true;
                }
            }
        });

        ui.horizontal_wrapped(|ui| {
            if let Some(ref ctrl_g) = editor.chrome_cache.mod_ctrl {
                crate::fast_checkbox(ui, &mut editor.mod_ctrl, ctrl_g);
            }
            if let Some(ref alt_g) = editor.chrome_cache.mod_alt {
                crate::fast_checkbox(ui, &mut editor.mod_alt, alt_g);
            }
            if let Some(ref shift_g) = editor.chrome_cache.mod_shift {
                crate::fast_checkbox(ui, &mut editor.mod_shift, shift_g);
            }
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
            let bind_clicked = editor
                .chrome_cache
                .bind_btn
                .as_ref()
                .is_some_and(|g| crate::fast_button(ui, g));
            if bind_clicked {
                let _ = editor.apply_binding(commands);
            }
        });

        // Pre-save conflict warning banner
        if let Some(conflict_cmd) = editor.preview_conflict(commands) {
            let need_rebuild = editor
                .chrome_cache
                .conflict_msg_cache
                .as_ref()
                .is_none_or(|c| {
                    c.context != editor.context
                        || c.mod_ctrl != editor.mod_ctrl
                        || c.mod_alt != editor.mod_alt
                        || c.mod_shift != editor.mod_shift
                        || c.key_name != editor.key_name
                        || c.conflict_cmd != conflict_cmd
                });
            if need_rebuild {
                let loc = catalog.locale();
                let chord_disp = editor
                    .build_chord()
                    .map_or_else(String::new, |c| format_chord(c, loc));
                let ctx_str = editor.chrome_cache.context_str(editor.context);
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
                let font = editor
                    .chrome_cache
                    .body_font
                    .clone()
                    .unwrap_or_else(|| TextStyle::Body.resolve(ui.style()));
                let g = ui
                    .ctx()
                    .fonts_mut(|f| f.layout_no_wrap(msg, font, Color32::PLACEHOLDER));
                editor.chrome_cache.conflict_msg_cache = Some(ConflictMsgCache {
                    context: editor.context,
                    mod_ctrl: editor.mod_ctrl,
                    mod_alt: editor.mod_alt,
                    mod_shift: editor.mod_shift,
                    key_name: editor.key_name.clone(),
                    conflict_cmd,
                    galley: g,
                });
            }
            if let Some(ref c) = editor.chrome_cache.conflict_msg_cache {
                paint_colored_galley(ui, &c.galley, err_color);
            }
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

    #[test]
    fn hotkeys_editor_reuses_row_galleys_on_steady_frame_and_invalidates_on_ppp_change() {
        let mut reg = CommandRegistry::new_default();
        let cat = Catalog::for_locale(Locale::En);
        let mut filter = String::new();
        let mut st = HotkeyEditorState::default();
        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        let raw = || egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::Vec2::new(620.0, 480.0),
            )),
            ..Default::default()
        };

        for _ in 0..3 {
            let mut out = ctx.run_ui(raw(), |ui| {
                show_hotkeys_editor_page(ui, &mut filter, &mut st, &mut reg, &cat);
            });
            out.textures_delta.clear();
        }
        let g1 = st
            .cached_rows
            .iter()
            .find_map(|r| r.galley.as_ref().map(Arc::clone))
            .expect("visible hotkey row galley must be cached");

        let mut out2 = ctx.run_ui(raw(), |ui| {
            show_hotkeys_editor_page(ui, &mut filter, &mut st, &mut reg, &cat);
        });
        out2.textures_delta.clear();
        let g2 = st
            .cached_rows
            .iter()
            .find_map(|r| r.galley.as_ref().map(Arc::clone))
            .expect("visible hotkey row galley still cached");
        assert!(Arc::ptr_eq(&g1, &g2), "steady frame must reuse row galley");

        ctx.set_pixels_per_point(2.0);
        let mut out3 = ctx.run_ui(raw(), |ui| {
            show_hotkeys_editor_page(ui, &mut filter, &mut st, &mut reg, &cat);
        });
        assert_eq!(ui_theme::galley_check::count_stale(&ctx, &out3.shapes), 0);
        out3.textures_delta.clear();
    }

    #[test]
    fn editable_contexts_cover_all_ten_contexts_and_plus_equals_keys_work() {
        assert_eq!(EDITABLE_CONTEXTS.len(), 10);
        for expected in [
            HotkeyContext::Default,
            HotkeyContext::Always,
            HotkeyContext::MainFrame,
            HotkeyContext::Audio,
            HotkeyContext::Video,
            HotkeyContext::SubtitleGrid,
            HotkeyContext::SubtitleEditBox,
            HotkeyContext::Timing,
            HotkeyContext::Karaoke,
            HotkeyContext::StylingAssistant,
        ] {
            assert!(
                EDITABLE_CONTEXTS.iter().any(|&(c, _)| c == expected),
                "missing context {expected:?}"
            );
        }
        assert!(KEY_CHOICES.contains(&"+"));
        assert_eq!(egui_key_to_name(Key::Plus), Some("+"));
        assert_eq!(egui_key_to_name(Key::Equals), Some("="));
        assert_eq!(egui_key_to_name(Key::Escape), Some("Escape"));
        let c_plus = egui_key_to_chord(Key::Plus, Modifiers::CTRL).expect("Ctrl++ chord");
        assert_eq!(c_plus.display_en(), "Ctrl++");
    }

    #[test]
    fn apply_binding_rebinds_and_prunes_resolved_conflicts() {
        let mut reg = CommandRegistry::new_default();
        let chord = KeyChord::from_parts(KeyChord::CTRL | KeyChord::ALT, "F9").expect("chord");
        reg.bind(HotkeyContext::Video, chord, "video/play");
        reg.bind(HotkeyContext::Video, chord, "video/pause");
        assert_ne!(reg.conflicts(), []);

        let mut st = HotkeyEditorState {
            context: HotkeyContext::Video,
            selected_command: Some("video/pause".to_owned()),
            mod_ctrl: true,
            mod_alt: true,
            key_name: "F9".to_owned(),
            ..Default::default()
        };
        assert!(st.apply_binding(&mut reg));
        assert_eq!(reg.lookup(HotkeyContext::Video, chord), Some("video/pause"));
        assert!(
            reg.conflicts()
                .iter()
                .all(|c| !(c.context == HotkeyContext::Video && c.chord == chord)),
            "resolved conflict must be removed by rebind"
        );
    }

    #[test]
    fn hotkeys_display_localized_vi_and_filter_focus_disarms_capture() {
        let mut reg = CommandRegistry::new_default();
        let cat_vi = Catalog::for_locale(Locale::Vi);
        let mut st = HotkeyEditorState {
            context: HotkeyContext::Always,
            ..Default::default()
        };
        st.sync_cache("", &reg, &cat_vi);
        assert!(
            st.cached_rows
                .iter()
                .any(|r| r.label.contains("Phím số") || r.label.contains("Phím cách")),
            "Vietnamese locale must render chord display_vi()"
        );

        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        let mut filter = String::new();
        let mut filter_id = None;
        let mut out0 = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::Vec2::new(620.0, 480.0),
                )),
                ..Default::default()
            },
            |ui| {
                filter_id = Some(ui.make_persistent_id("prefs_hotkeys_filter_input"));
                show_hotkeys_editor_page(ui, &mut filter, &mut st, &mut reg, &cat_vi);
            },
        );
        out0.textures_delta.clear();
        if let Some(fid) = filter_id {
            ctx.memory_mut(|m| m.request_focus(fid));
        }
        st.capturing = true;
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::Vec2::new(620.0, 480.0),
            )),
            events: vec![egui::Event::Key {
                key: Key::A,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            }],
            ..Default::default()
        };
        let mut out = ctx.run_ui(raw, |ui| {
            show_hotkeys_editor_page(ui, &mut filter, &mut st, &mut reg, &cat_vi);
        });
        out.textures_delta.clear();
        assert!(
            !st.capturing,
            "focusing filter must disarm hotkey capture cleanly"
        );
    }
}
