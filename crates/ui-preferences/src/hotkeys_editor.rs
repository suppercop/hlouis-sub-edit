//! Interactive context-aware Hotkey Editor page inside Preferences (`egui 0.37`),
//! featuring Aegisub-style "press the new key" live capture (Esc cancels), manual
//! modifier + key controls, and pre-save conflict detection.

use commands::{CommandRegistry, HotkeyContext, KeyChord};
use egui::{Color32, Event, Galley, Key, Modifiers, ScrollArea, Sense, TextStyle, Ui, Vec2};
use i18n_catalog::{Catalog, Locale};
use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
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
    "KP_0",
    "KP_1",
    "KP_2",
    "KP_3",
    "KP_4",
    "KP_5",
    "KP_6",
    "KP_7",
    "KP_8",
    "KP_9",
    "KP_Enter",
    "KP_Add",
    "KP_Subtract",
    "KP_Multiply",
    "KP_Divide",
    "KP_Decimal",
];

fn fmt_catalog(catalog: &Catalog, key: &str, args: &[(&str, &str)], fallback: String) -> String {
    let mut out = String::new();
    if catalog.format_into(key, args, &mut out) {
        out
    } else {
        fallback
    }
}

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
                    .unwrap_or("Reset All Defaults"),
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

    /// Records an already-resolved [`KeyChord`] (such as `KP_0`..`KP_Decimal` forwarded from
    /// platform `KeyLocation::Numpad` events before egui collapses them) while capturing is active.
    pub fn capture_chord(&mut self, chord: KeyChord, locale: Locale) -> bool {
        if !self.capturing {
            return false;
        }
        apply_chord_to_fields(
            chord,
            &mut self.mod_ctrl,
            &mut self.mod_alt,
            &mut self.mod_shift,
            &mut self.key_name,
        );
        self.capturing = false;
        let cat = Catalog::for_locale(locale);
        let chord_str = format_chord(chord, locale);
        self.status_message = Some(fmt_catalog(
            &cat,
            "prefs-hotkeys-captured",
            &[("chord", &chord_str)],
            format!("Captured {chord_str} (not yet saved)."),
        ));
        true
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
            let cat = Catalog::for_locale(locale);
            self.status_message = Some(
                cat.get("prefs-hotkeys-capture-cancelled")
                    .unwrap_or("Key capture cancelled.")
                    .to_owned(),
            );
            return true;
        }
        if let Some(name) = egui_key_to_name(key) {
            self.mod_ctrl = modifiers.ctrl || modifiers.command;
            self.mod_alt = modifiers.alt;
            self.mod_shift = modifiers.shift;
            name.clone_into(&mut self.key_name);
            self.capturing = false;
            let cat = Catalog::for_locale(locale);
            self.status_message = self.build_chord().map(|c| {
                let chord_str = format_chord(c, locale);
                fmt_catalog(
                    &cat,
                    "prefs-hotkeys-captured",
                    &[("chord", &chord_str)],
                    format!("Captured {chord_str} (not yet saved)."),
                )
            });
            return true;
        }
        false
    }

    /// Checks whether the pending chord conflicts with a different command already bound in
    /// `self.context` (or shadowed across contexts by [`HotkeyContext::Always`]) **before** saving.
    #[must_use]
    pub fn preview_conflict(&self, commands: &CommandRegistry) -> Option<String> {
        self.conflicting_binding(commands).map(|(_, cmd)| cmd)
    }

    fn conflicting_binding(&self, commands: &CommandRegistry) -> Option<(HotkeyContext, String)> {
        let target = self.selected_command.as_deref().unwrap_or("");
        commands
            .cross_context_conflicts(self.context, self.build_chord()?, target)
            .into_iter()
            .next()
    }

    /// Binds the currently selected command to the editor's chord in `self.context`.
    pub fn apply_binding(&mut self, commands: &mut CommandRegistry) -> bool {
        let loc = self.cache_locale.unwrap_or(Locale::En);
        let cat = Catalog::for_locale(loc);
        let Some(ref cmd_id) = self.selected_command else {
            self.status_message = Some(
                cat.get("prefs-hotkeys-select-cmd-first")
                    .unwrap_or("Select a command first.")
                    .to_owned(),
            );
            return false;
        };
        let Some(chord) = self.build_chord() else {
            self.status_message = Some(fmt_catalog(
                &cat,
                "prefs-hotkeys-invalid-key",
                &[("key", &self.key_name)],
                format!("Invalid key: '{}'", self.key_name),
            ));
            return false;
        };
        commands.rebind(self.context, chord, cmd_id);
        self.cache_valid = false;
        let chord_str = format_chord(chord, loc);
        let ctx_str = self.chrome_cache.context_str(self.context);
        self.status_message = Some(fmt_catalog(
            &cat,
            "prefs-hotkeys-bound",
            &[("chord", &chord_str), ("cmd", cmd_id), ("context", ctx_str)],
            format!("Bound {chord_str} -> {cmd_id} ({ctx_str})"),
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

        let trimmed = filter.trim();
        let q = if trimmed.is_ascii() {
            trimmed.to_ascii_lowercase()
        } else {
            trimmed.to_lowercase()
        };
        self.cached_rows.clear();
        for cmd in commands::COMMANDS {
            if !q.is_empty() {
                let id_match = contains_ci(cmd.id, &q);
                let name_match = contains_ci(resolve_command_label(cmd, catalog), &q);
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
                label.push_str(catalog.get("prefs-hotkeys-unbound-tag").unwrap_or(
                    if loc == Locale::Vi {
                        "(chưa gán)"
                    } else {
                        "(unbound)"
                    },
                ));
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

#[inline]
fn contains_ci(haystack: &str, needle_lower: &str) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    if needle_lower.is_ascii() {
        if contains_ascii_ci(haystack, needle_lower) {
            return true;
        }
        return !haystack.is_ascii() && haystack.to_lowercase().contains(needle_lower);
    }
    haystack.to_lowercase().contains(needle_lower)
}

#[inline]
fn resolve_command_label<'a>(cmd: &commands::CommandMeta, catalog: &'a Catalog) -> &'a str {
    let is_vi = catalog.locale() == Locale::Vi;
    catalog
        .get(cmd.ftl_name)
        .or_else(|| commands::ftl_get(cmd.ftl_name, is_vi))
        .unwrap_or(cmd.id)
}

#[inline]
fn resolve_command_help<'a>(cmd: &commands::CommandMeta, catalog: &'a Catalog) -> &'a str {
    let is_vi = catalog.locale() == Locale::Vi;
    catalog
        .get(cmd.ftl_help)
        .or_else(|| commands::ftl_get(cmd.ftl_help, is_vi))
        .unwrap_or("")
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

pub(crate) fn context_label(ctx: HotkeyContext, catalog: &Catalog) -> &'static str {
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
        if let Some((conflict_ctx, conflict_cmd)) = editor.conflicting_binding(commands) {
            let need_rebuild = editor
                .chrome_cache
                .conflict_msg_cache
                .as_ref()
                .is_none_or(|c| {
                    c.context != conflict_ctx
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
                let ctx_str = editor.chrome_cache.context_str(conflict_ctx);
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
                    context: conflict_ctx,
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

/// Resolves the default Aegisub `hotkey.json` path (`%APPDATA%\Aegisub\hotkey.json` on Windows,
/// `~/.aegisub/hotkey.json` on Unix).
#[must_use]
pub fn default_aegisub_hotkey_path() -> PathBuf {
    if let Ok(appdata) = std::env::var("APPDATA") {
        return PathBuf::from(appdata).join("Aegisub").join("hotkey.json");
    }
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home).join(".aegisub").join("hotkey.json");
    }
    PathBuf::from("Aegisub").join("hotkey.json")
}

/// Imports an Aegisub `hotkey.json` file from `path` into `commands`, returning a status message.
///
/// # Errors
/// Returns a human-readable error if the file cannot be read or parsed.
pub fn import_aegisub_hotkeys_from_path(
    path: &Path,
    commands: &mut CommandRegistry,
) -> Result<String, String> {
    import_aegisub_hotkeys_from_path_with_catalog(path, commands, &Catalog::for_locale(Locale::En))
}

/// Imports an Aegisub `hotkey.json` file from `path` into `commands`, formatting localized
/// status/error text via `catalog`.
///
/// # Errors
/// Returns a localized human-readable error if the file cannot be read or parsed.
pub fn import_aegisub_hotkeys_from_path_with_catalog(
    path: &Path,
    commands: &mut CommandRegistry,
    catalog: &Catalog,
) -> Result<String, String> {
    let path_str = path.display().to_string();
    let raw = fs::read_to_string(path).map_err(|e| {
        let err_str = e.to_string();
        fmt_catalog(
            catalog,
            "prefs-hotkeys-read-failed",
            &[("path", &path_str), ("err", &err_str)],
            format!("Failed to read {path_str}: {err_str}"),
        )
    })?;
    let count = commands.import_aegisub_hotkey_json(&raw).map_err(|e| {
        let err_str = e.to_string();
        fmt_catalog(
            catalog,
            "prefs-hotkeys-invalid-json",
            &[("err", &err_str)],
            format!("Invalid Aegisub hotkey.json: {err_str}"),
        )
    })?;
    let count_str = count.to_string();
    Ok(fmt_catalog(
        catalog,
        "prefs-hotkeys-imported-count",
        &[("count", &count_str), ("path", &path_str)],
        format!("Imported {count_str} Aegisub hotkey(s) from {path_str}"),
    ))
}

/// Filter pill selector for the standalone Hotkeys modal table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HotkeyFilterKind {
    #[default]
    All,
    Assigned,
    Customized,
    Conflicts,
}

/// Outcome returned by [`show_hotkeys_dialog`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeysDialogAction {
    None,
    Ok,
    Cancel,
    Apply,
    Help,
    ImportAegisub,
}

#[derive(Debug, Clone)]
struct StandaloneHotkeyRow {
    context: HotkeyContext,
    command_id: &'static str,
    command_label: String,
    context_label: String,
    default_text: String,
    current_text: String,
    is_customized: bool,
    has_conflict: bool,
}

/// Persistent UI state for the standalone redesigned Hotkeys dialog (`ActiveDialog::Hotkeys`).
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)]
pub struct StandaloneHotkeysState {
    pub selected_context: Option<HotkeyContext>,
    pub search: String,
    pub filter_kind: HotkeyFilterKind,
    pub selected_row: Option<(HotkeyContext, &'static str)>,
    pub mod_ctrl: bool,
    pub mod_alt: bool,
    pub mod_shift: bool,
    pub key_name: String,
    pub capturing: bool,
    pub status_message: Option<String>,
    pub status_is_error: bool,
    pub aegisub_hotkey_path: PathBuf,
    session_snapshot: Option<CommandRegistry>,
    cache_valid: bool,
    cache_context: Option<HotkeyContext>,
    cache_filter_kind: HotkeyFilterKind,
    cache_locale: Option<Locale>,
    cache_search: String,
    cached_rows: Vec<StandaloneHotkeyRow>,
    cached_conflict_count: usize,
    cached_bindings_hash: u64,
}

impl StandaloneHotkeysState {
    /// Records a pre-resolved [`KeyChord`] (e.g. `KP_0`..`KP_Decimal`) when standalone key
    /// capture is armed.
    pub fn capture_chord(&mut self, chord: KeyChord, locale: Locale) -> bool {
        if !self.capturing {
            return false;
        }
        apply_chord_to_fields(
            chord,
            &mut self.mod_ctrl,
            &mut self.mod_alt,
            &mut self.mod_shift,
            &mut self.key_name,
        );
        self.capturing = false;
        self.status_is_error = false;
        let cat = Catalog::for_locale(locale);
        let chord_str = format_chord(chord, locale);
        self.status_message = Some(fmt_catalog(
            &cat,
            "prefs-hotkeys-captured",
            &[("chord", &chord_str)],
            format!("Captured {chord_str} (not yet saved)."),
        ));
        true
    }
}

impl Default for StandaloneHotkeysState {
    fn default() -> Self {
        Self {
            selected_context: None,
            search: String::new(),
            filter_kind: HotkeyFilterKind::All,
            selected_row: None,
            mod_ctrl: true,
            mod_alt: false,
            mod_shift: false,
            key_name: "K".to_owned(),
            capturing: false,
            status_message: None,
            status_is_error: false,
            aegisub_hotkey_path: default_aegisub_hotkey_path(),
            session_snapshot: None,
            cache_valid: false,
            cache_context: None,
            cache_filter_kind: HotkeyFilterKind::All,
            cache_locale: None,
            cache_search: String::new(),
            cached_rows: Vec::new(),
            cached_conflict_count: 0,
            cached_bindings_hash: 0,
        }
    }
}

impl StandaloneHotkeysState {
    /// Captures the initial [`CommandRegistry`] snapshot if not already open so `Cancel` / `[X]`
    /// / `Esc` can cleanly discard uncommitted edits.
    pub fn begin_session(&mut self, commands: &CommandRegistry) {
        if self.session_snapshot.is_none() {
            self.session_snapshot = Some(commands.clone());
            self.search.clear();
            self.cache_search.clear();
            self.status_message = None;
            self.status_is_error = false;
            self.capturing = false;
            self.cache_valid = false;
        }
    }

    /// Commits changes (`OK`) and ends the modal session.
    pub fn commit_session(&mut self) {
        self.session_snapshot = None;
        self.capturing = false;
    }

    /// Saves current bindings as the new rollback baseline (`Apply`) while keeping the dialog
    /// open.
    pub fn apply_session(&mut self, commands: &CommandRegistry) {
        self.session_snapshot = Some(commands.clone());
        self.capturing = false;
    }

    /// Restores `commands` back to the session baseline (`Cancel` / `[X]` / `Esc`).
    pub fn cancel_session(&mut self, commands: &mut CommandRegistry) -> bool {
        self.capturing = false;
        self.search.clear();
        self.cache_search.clear();
        self.cache_valid = false;
        self.status_message = None;
        self.status_is_error = false;
        if let Some(saved) = self.session_snapshot.take() {
            *commands = saved;
            true
        } else {
            false
        }
    }

    /// Marks the cached table rows dirty so the next frame refreshes from `CommandRegistry`.
    pub const fn invalidate_cache(&mut self) {
        self.cache_valid = false;
    }

    /// Returns `true` when the active chord `(mod_ctrl, mod_alt, mod_shift, key_name)` is valid.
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

    /// Processes a live key press while `self.capturing` is armed (`Esc` cancels capture).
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
            self.status_is_error = false;
            let cat = Catalog::for_locale(locale);
            self.status_message = Some(
                cat.get("prefs-hotkeys-capture-cancelled")
                    .unwrap_or("Key capture cancelled.")
                    .to_owned(),
            );
            return true;
        }
        if let Some(name) = egui_key_to_name(key) {
            self.mod_ctrl = modifiers.ctrl || modifiers.command;
            self.mod_alt = modifiers.alt;
            self.mod_shift = modifiers.shift;
            name.clone_into(&mut self.key_name);
            self.capturing = false;
            self.status_is_error = false;
            if let Some(c) = self.build_chord() {
                let fmt = format_chord(c, locale);
                let cat = Catalog::for_locale(locale);
                self.status_message = Some(fmt_catalog(
                    &cat,
                    "prefs-hotkeys-captured",
                    &[("chord", &fmt)],
                    format!("Captured {fmt} (not yet saved)."),
                ));
            }
            return true;
        }
        false
    }

    /// Returns the conflicting command ID in `target_ctx` (or shadowed across contexts by
    /// [`HotkeyContext::Always`]) if the current chord already belongs to another command.
    #[must_use]
    pub fn preview_conflict(
        &self,
        target_ctx: HotkeyContext,
        target_cmd: Option<&str>,
        commands: &CommandRegistry,
    ) -> Option<String> {
        self.conflicting_binding(target_ctx, target_cmd, commands)
            .map(|(_, cmd)| cmd)
    }

    fn conflicting_binding(
        &self,
        target_ctx: HotkeyContext,
        target_cmd: Option<&str>,
        commands: &CommandRegistry,
    ) -> Option<(HotkeyContext, String)> {
        commands
            .cross_context_conflicts(target_ctx, self.build_chord()?, target_cmd.unwrap_or(""))
            .into_iter()
            .next()
    }

    fn effective_target(&self) -> (HotkeyContext, Option<&'static str>) {
        if let Some((ctx, cmd_id)) = self.selected_row
            && self.selected_context.is_none_or(|selected| selected == ctx)
        {
            return (ctx, Some(cmd_id));
        }
        (
            self.selected_context.unwrap_or(HotkeyContext::Default),
            None,
        )
    }

    fn select_row(&mut self, ctx: HotkeyContext, cmd_id: &'static str, commands: &CommandRegistry) {
        self.selected_row = Some((ctx, cmd_id));
        let active = commands.current_chords_for_command(ctx, cmd_id);
        let default = commands.default_chords_for_command(ctx, cmd_id);
        if let Some(chord) = active.first().or_else(|| default.first()).copied() {
            apply_chord_to_fields(
                chord,
                &mut self.mod_ctrl,
                &mut self.mod_alt,
                &mut self.mod_shift,
                &mut self.key_name,
            );
        }
    }

    /// Assigns the pending chord to the currently selected `(context, command)`.
    pub fn assign_selected(&mut self, commands: &mut CommandRegistry, catalog: &Catalog) -> bool {
        let (target_ctx, Some(cmd_id)) = self.effective_target() else {
            self.status_is_error = true;
            self.status_message = Some(
                catalog
                    .get("prefs-hotkeys-click-above")
                    .unwrap_or("Select a command first.")
                    .to_owned(),
            );
            return false;
        };
        let Some(chord) = self.build_chord() else {
            self.status_is_error = true;
            self.status_message = Some(fmt_catalog(
                catalog,
                "prefs-hotkeys-invalid-key",
                &[("key", &self.key_name)],
                format!("Invalid key: '{}'", self.key_name),
            ));
            return false;
        };
        commands.rebind(target_ctx, chord, cmd_id);
        self.invalidate_cache();
        let loc = catalog.locale();
        self.status_is_error = false;
        let chord_str = format_chord(chord, loc);
        let ctx_str = context_label(target_ctx, catalog);
        self.status_message = Some(fmt_catalog(
            catalog,
            "prefs-hotkeys-bound",
            &[("chord", &chord_str), ("cmd", cmd_id), ("context", ctx_str)],
            format!("{chord_str} -> {cmd_id} ({ctx_str})"),
        ));
        true
    }

    /// Clears all active shortcuts for the currently selected `(context, command)`.
    pub fn clear_selected(&mut self, commands: &mut CommandRegistry, catalog: &Catalog) -> bool {
        let (target_ctx, Some(cmd_id)) = self.effective_target() else {
            return false;
        };
        let removed = commands.clear_command_bindings(target_ctx, cmd_id);
        if removed == 0 {
            return false;
        }
        self.invalidate_cache();
        let ctx_str = context_label(target_ctx, catalog);
        self.status_is_error = false;
        self.status_message = Some(fmt_catalog(
            catalog,
            "prefs-hotkeys-cleared-cmd",
            &[("cmd", cmd_id), ("context", ctx_str)],
            format!("Cleared shortcut for '{cmd_id}' in {ctx_str}."),
        ));
        true
    }

    /// Resets the currently selected `(context, command)` back to its built-in default shortcut(s).
    pub fn reset_selected(&mut self, commands: &mut CommandRegistry, catalog: &Catalog) -> bool {
        let (target_ctx, Some(cmd_id)) = self.effective_target() else {
            return false;
        };
        if !commands.reset_command_to_default(target_ctx, cmd_id) {
            return false;
        }
        self.invalidate_cache();
        self.select_row(target_ctx, cmd_id, commands);
        self.status_is_error = false;
        self.status_message = Some(fmt_catalog(
            catalog,
            "prefs-hotkeys-reset-cmd-done",
            &[("cmd", cmd_id)],
            format!("Restored default shortcut for '{cmd_id}'."),
        ));
        true
    }

    /// Resets every hotkey across all contexts back to built-in defaults.
    pub fn reset_all(&mut self, commands: &mut CommandRegistry, catalog: &Catalog) {
        commands.reset_to_defaults();
        self.invalidate_cache();
        if let Some((ctx, cmd_id)) = self.selected_row {
            self.select_row(ctx, cmd_id, commands);
        }
        self.status_is_error = false;
        self.status_message = Some(
            catalog
                .get("prefs-hotkeys-reset-done")
                .unwrap_or("Restored default hotkeys.")
                .to_owned(),
        );
    }

    #[allow(clippy::too_many_lines)]
    fn sync_rows(&mut self, commands: &CommandRegistry, catalog: &Catalog) {
        let loc = catalog.locale();
        let conflict_count = commands.conflicts().len();
        if self.cache_valid
            && self.cache_context == self.selected_context
            && self.cache_filter_kind == self.filter_kind
            && self.cache_locale == Some(loc)
            && self.cache_search == self.search
            && self.cached_conflict_count == conflict_count
            && self.cached_bindings_hash == commands.custom_bindings_hash()
        {
            return;
        }
        self.cache_context = self.selected_context;
        self.cache_filter_kind = self.filter_kind;
        self.cache_locale = Some(loc);
        self.cache_search.clear();
        self.cache_search.push_str(&self.search);
        self.cached_conflict_count = conflict_count;
        self.cached_bindings_hash = commands.custom_bindings_hash();
        self.cached_rows.clear();

        let trimmed = self.search.trim();
        let q = if trimmed.is_ascii() {
            trimmed.to_ascii_lowercase()
        } else {
            trimmed.to_lowercase()
        };
        let all_contexts = self.selected_context.is_none();

        let mut active_by_cmd: HashMap<&str, [Vec<KeyChord>; 10]> = HashMap::new();
        for ctx in HotkeyContext::ALL {
            for (chord, cmd_id) in commands.bindings_for_context(ctx) {
                active_by_cmd
                    .entry(commands.get(&cmd_id).map_or("", |meta| meta.id))
                    .or_default()[ctx as usize]
                    .push(chord);
            }
        }

        let mut push_row = |ctx: HotkeyContext, cmd: &'static commands::CommandMeta| {
            let mut active = active_by_cmd
                .get(cmd.id)
                .map_or_else(Vec::new, |arr| arr[ctx as usize].clone());
            active.sort_unstable_by_key(|c| c.raw_code());
            let default = commands.default_chords_for_command(ctx, cmd.id);
            let is_customized = active != default;
            // Rebinding resolves a same-context collision, not an Always shadow.
            let has_conflict = active.iter().any(|&chord| {
                commands
                    .conflicts()
                    .iter()
                    .any(|c| c.context == ctx && c.chord == chord)
                    || !commands
                        .cross_context_conflicts(ctx, chord, cmd.id)
                        .is_empty()
            });

            let include = match self.filter_kind {
                HotkeyFilterKind::All => true,
                HotkeyFilterKind::Assigned => !active.is_empty(),
                HotkeyFilterKind::Customized => is_customized,
                HotkeyFilterKind::Conflicts => has_conflict,
            };
            if !include {
                return;
            }

            let command_label = resolve_command_label(cmd, catalog).to_owned();
            let ctx_label = context_label(ctx, catalog).to_owned();
            let default_text = format_chord_list(&default, loc, "—");
            let current_text = format_chord_list(&active, loc, "—");
            if !q.is_empty()
                && !contains_ci(cmd.id, &q)
                && !contains_ci(&command_label, &q)
                && !contains_ci(&ctx_label, &q)
                && !contains_ci(&current_text, &q)
                && !contains_ci(&default_text, &q)
            {
                return;
            }

            self.cached_rows.push(StandaloneHotkeyRow {
                context: ctx,
                command_id: cmd.id,
                command_label,
                context_label: ctx_label,
                default_text,
                current_text,
                is_customized,
                has_conflict,
            });
        };

        for cmd in commands::COMMANDS {
            if let Some(ctx) = self.selected_context {
                push_row(ctx, cmd);
            } else {
                let mut emitted_any = false;
                let defs = commands.all_default_chords_for_command(cmd.id);
                let active_arr = active_by_cmd.get(cmd.id);
                for ctx in HotkeyContext::ALL {
                    let has_def = defs.iter().any(|&(c, _)| c == ctx);
                    let has_act = active_arr.is_some_and(|arr| !arr[ctx as usize].is_empty());
                    if has_def || has_act {
                        push_row(ctx, cmd);
                        emitted_any = true;
                    }
                }
                if !emitted_any && all_contexts {
                    push_row(HotkeyContext::Default, cmd);
                }
            }
        }
        // Keep the same binding across filters only while its exact row remains visible.
        if let Some(selected) = self.selected_row
            && !self
                .cached_rows
                .iter()
                .any(|row| (row.context, row.command_id) == selected)
        {
            self.selected_row = None;
            self.capturing = false;
        }
        self.cache_valid = true;
    }
}

fn format_chord_list(chords: &[KeyChord], locale: Locale, empty: &str) -> String {
    if chords.is_empty() {
        return empty.to_owned();
    }
    let mut out = String::new();
    for (idx, chord) in chords.iter().enumerate() {
        if idx > 0 {
            out.push_str(", ");
        }
        let _ = write!(out, "{}", format_chord(*chord, locale));
    }
    out
}

fn apply_chord_to_fields(
    chord: KeyChord,
    mod_ctrl: &mut bool,
    mod_alt: &mut bool,
    mod_shift: &mut bool,
    key_name: &mut String,
) {
    let raw = chord.raw_code();
    let mods = raw >> 16;
    *mod_ctrl = (mods & u32::from(KeyChord::CTRL)) != 0;
    *mod_alt = (mods & u32::from(KeyChord::ALT)) != 0;
    *mod_shift = (mods & u32::from(KeyChord::SHIFT)) != 0;
    let code = raw & 0xFFFF;
    let mapped = match code {
        256 => Some("Space".to_owned()),
        257 => Some("Return".to_owned()),
        258 => Some("Escape".to_owned()),
        259 => Some("Tab".to_owned()),
        260 => Some("Backspace".to_owned()),
        261 => Some("Delete".to_owned()),
        262 => Some("Insert".to_owned()),
        263 => Some("Home".to_owned()),
        264 => Some("End".to_owned()),
        265 => Some("PageUp".to_owned()),
        266 => Some("PageDown".to_owned()),
        267 => Some("Left".to_owned()),
        268 => Some("Right".to_owned()),
        269 => Some("Up".to_owned()),
        270 => Some("Down".to_owned()),
        281..=292 => Some(format!("F{}", code - 280)),
        300..=309 => Some(format!("KP_{}", code - 300)),
        310 => Some("KP_Enter".to_owned()),
        311 => Some("KP_Add".to_owned()),
        312 => Some("KP_Subtract".to_owned()),
        313 => Some("KP_Multiply".to_owned()),
        314 => Some("KP_Divide".to_owned()),
        315 => Some("KP_Decimal".to_owned()),
        32..=126 => u8::try_from(code).ok().map(|b| char::from(b).to_string()),
        _ => None,
    };
    if let Some(name) = mapped {
        *key_name = name;
    }
}

fn poll_standalone_hotkey_capture(
    ui: &Ui,
    search_id: egui::Id,
    state: &mut StandaloneHotkeysState,
    locale: Locale,
) {
    let search_focused = ui.memory(|m| m.has_focus(search_id));
    if !state.capturing || search_focused || ui.ctx().egui_wants_keyboard_input() {
        return;
    }
    let captured: Option<(Key, Modifiers)> = ui.ctx().input(|i| {
        i.events.iter().find_map(|ev| match *ev {
            Event::Key {
                key,
                pressed: true,
                modifiers,
                ..
            } => Some((key, modifiers)),
            _ => None,
        })
    });
    if let Some((key, mods)) = captured
        && state.capture_key_event_locale(key, mods, locale)
    {
        ui.ctx().input_mut(|i| {
            let _ = i.consume_key(mods, key);
            if key == Key::Escape {
                let _ = i.consume_key(Modifiers::NONE, Key::Escape);
            }
        });
    }
}

fn show_standalone_context_sidebar(
    ui: &mut Ui,
    body_height: f32,
    state: &mut StandaloneHotkeysState,
    catalog: &Catalog,
) {
    ui.vertical(|ui| {
        ui.set_min_width(156.0);
        ui.set_max_width(156.0);
        ui.strong(
            catalog
                .get("dlg-hotkeys-contexts-heading")
                .unwrap_or("Contexts"),
        );
        ui.add_space(4.0);
        ScrollArea::vertical()
            .id_salt("standalone_hotkeys_contexts")
            .auto_shrink([false, false])
            .min_scrolled_height(44.0)
            .max_height((body_height - 28.0).clamp(44.0, 380.0))
            .show(ui, |ui| {
                let all_lbl = catalog.get("dlg-hotkeys-ctx-all").unwrap_or("All Contexts");
                if ui
                    .selectable_label(state.selected_context.is_none(), all_lbl)
                    .clicked()
                {
                    state.selected_context = None;
                    state.invalidate_cache();
                }
                for &(ctx, _) in EDITABLE_CONTEXTS {
                    let selected = state.selected_context == Some(ctx);
                    if ui
                        .selectable_label(selected, context_label(ctx, catalog))
                        .clicked()
                    {
                        state.selected_context = Some(ctx);
                        state.invalidate_cache();
                    }
                }
            });
    });
}

fn show_standalone_filter_bar(
    ui: &mut Ui,
    search_id: egui::Id,
    state: &mut StandaloneHotkeysState,
    catalog: &Catalog,
) {
    ui.horizontal_wrapped(|ui| {
        let search_resp = ui.add(
            egui::TextEdit::singleline(&mut state.search)
                .id(search_id)
                .hint_text(
                    catalog
                        .get("prefs-hotkeys-search-hint")
                        .unwrap_or("Search command..."),
                )
                .desired_width(185.0),
        );
        if search_resp.gained_focus() || search_resp.has_focus() {
            state.capturing = false;
        }
        if search_resp.changed() {
            state.invalidate_cache();
        }
        for (kind, key, fb) in [
            (HotkeyFilterKind::All, "dlg-hotkeys-filter-all", "All"),
            (
                HotkeyFilterKind::Assigned,
                "dlg-hotkeys-filter-assigned",
                "Assigned",
            ),
            (
                HotkeyFilterKind::Customized,
                "dlg-hotkeys-filter-customized",
                "Customized",
            ),
            (
                HotkeyFilterKind::Conflicts,
                "dlg-hotkeys-filter-conflicts",
                "Conflicts",
            ),
        ] {
            let lbl = catalog.get(key).unwrap_or(fb);
            if ui
                .selectable_label(state.filter_kind == kind, lbl)
                .clicked()
            {
                state.filter_kind = kind;
                state.invalidate_cache();
            }
        }
    });
}

#[allow(clippy::too_many_lines)]
fn show_standalone_command_table(
    ui: &mut Ui,
    body_bottom: f32,
    state: &mut StandaloneHotkeysState,
    commands: &CommandRegistry,
    catalog: &Catalog,
) {
    let avail_w = ui.available_width().max(320.0);
    let cmd_w = (avail_w * 0.36).max(150.0);
    let ctx_w = (avail_w * 0.22).max(95.0);
    let def_w = (avail_w * 0.20).max(85.0);
    let cur_w = (avail_w - cmd_w - ctx_w - def_w - 8.0).max(85.0);

    // Fixed column header bar
    let header_h = 22.0;
    let (hdr_rect, _) = ui.allocate_exact_size(Vec2::new(avail_w, header_h), Sense::hover());
    if ui.is_rect_visible(hdr_rect) {
        let painter = ui.painter();
        painter.rect_filled(hdr_rect, 2.0, ui.visuals().faint_bg_color);
        let font = TextStyle::Small.resolve(ui.style());
        let col = ui.visuals().strong_text_color();
        let headers = [
            (
                0.0,
                catalog.get("dlg-hotkeys-col-command").unwrap_or("Command"),
            ),
            (
                cmd_w,
                catalog.get("dlg-hotkeys-col-context").unwrap_or("Context"),
            ),
            (
                cmd_w + ctx_w,
                catalog.get("dlg-hotkeys-col-default").unwrap_or("Default"),
            ),
            (
                cmd_w + ctx_w + def_w,
                catalog
                    .get("dlg-hotkeys-col-shortcut")
                    .unwrap_or("Shortcut"),
            ),
        ];
        for (x_off, text) in headers {
            painter.text(
                egui::pos2(hdr_rect.min.x + x_off + 6.0, hdr_rect.center().y),
                egui::Align2::LEFT_CENTER,
                text,
                font.clone(),
                col,
            );
        }
    }

    let row_h = 22.0;
    let mut clicked_row: Option<(HotkeyContext, &'static str)> = None;
    let body_font = TextStyle::Body.resolve(ui.style());
    let small_font = TextStyle::Small.resolve(ui.style());
    let accent_col = ui.visuals().hyperlink_color;
    let err_col = ui.visuals().error_fg_color;
    let weak_col = ui.visuals().weak_text_color();

    // Reserve the editor card, including one wrapped row of buttons.
    let table_height = (body_bottom - ui.cursor().top() - 155.0).clamp(row_h, 245.0);
    ScrollArea::vertical()
        .id_salt("standalone_hotkeys_rows")
        .auto_shrink([false, false])
        .min_scrolled_height(row_h)
        .max_height(table_height)
        .show_rows(ui, row_h, state.cached_rows.len(), |ui, range| {
            let row_w = ui.available_width().max(avail_w);
            for row in &state.cached_rows[range] {
                let is_sel = state.selected_row == Some((row.context, row.command_id));
                let (rect, resp) = ui.allocate_exact_size(Vec2::new(row_w, row_h), Sense::click());
                resp.widget_info(|| {
                    egui::WidgetInfo::selected(egui::Role::Button, true, is_sel, &row.command_label)
                });
                if ui.is_rect_visible(rect) {
                    let visuals = ui.style().interact_selectable(&resp, is_sel);
                    let painter = ui.painter();
                    if is_sel || resp.hovered() || resp.has_focus() {
                        painter.rect(
                            rect,
                            visuals.corner_radius,
                            visuals.bg_fill,
                            visuals.bg_stroke,
                            egui::StrokeKind::Inside,
                        );
                    }
                    let txt_col = if is_sel {
                        visuals.text_color()
                    } else {
                        ui.visuals().text_color()
                    };
                    let shortcut_col = if row.has_conflict {
                        err_col
                    } else if row.is_customized {
                        accent_col
                    } else {
                        txt_col
                    };
                    let cols: [(f32, f32, &str, &egui::FontId, Color32); 4] = [
                        (0.0, cmd_w, &row.command_label, &body_font, txt_col),
                        (cmd_w, ctx_w, &row.context_label, &small_font, weak_col),
                        (
                            cmd_w + ctx_w,
                            def_w,
                            &row.default_text,
                            &small_font,
                            weak_col,
                        ),
                        (
                            cmd_w + ctx_w + def_w,
                            cur_w,
                            &row.current_text,
                            &body_font,
                            shortcut_col,
                        ),
                    ];
                    for (x_off, col_width, txt, font, col) in cols {
                        let cell_rect = egui::Rect::from_min_size(
                            egui::pos2(rect.min.x + x_off, rect.min.y),
                            Vec2::new(col_width - 4.0, row_h),
                        );
                        painter.with_clip_rect(cell_rect).text(
                            egui::pos2(cell_rect.min.x + 6.0, cell_rect.center().y),
                            egui::Align2::LEFT_CENTER,
                            txt,
                            font.clone(),
                            col,
                        );
                    }
                }
                if resp.clicked() {
                    clicked_row = Some((row.context, row.command_id));
                }
                let _ = if let Some(cmd_meta) = commands.get(row.command_id) {
                    let help = resolve_command_help(cmd_meta, catalog);
                    resp.on_hover_ui(|ui| {
                        ui.monospace(row.command_id);
                        if !help.is_empty() {
                            ui.label(help);
                        }
                    })
                } else {
                    resp.on_hover_text(row.command_id)
                };
            }
        });

    if let Some((ctx, cmd_id)) = clicked_row {
        state.select_row(ctx, cmd_id, commands);
    }
}

#[allow(clippy::too_many_lines)]
fn show_standalone_personalization_card(
    ui: &mut Ui,
    state: &mut StandaloneHotkeysState,
    commands: &mut CommandRegistry,
    catalog: &Catalog,
) -> bool {
    let mut import_clicked = false;
    let loc = catalog.locale();
    let (target_ctx, target_cmd) = state.effective_target();
    let has_cmd = target_cmd.is_some();
    let is_custom = target_cmd.is_some_and(|id| commands.is_command_customized(target_ctx, id));
    let has_active = target_cmd.is_some_and(|id| {
        !commands
            .current_chords_for_command(target_ctx, id)
            .is_empty()
    });

    let target_meta = target_cmd.and_then(|id| commands.get(id));

    ui.group(|ui| {
        let sp = ui.spacing_mut();
        sp.button_padding = Vec2::new(7.0, 3.0);
        sp.item_spacing = Vec2::new(5.0, 4.0);
        ui.horizontal_wrapped(|ui| {
            let cmd_disp = target_meta.map_or_else(
                || {
                    target_cmd.unwrap_or_else(|| {
                        catalog
                            .get("prefs-hotkeys-click-above")
                            .unwrap_or("(click a command above)")
                    })
                },
                |meta| resolve_command_label(meta, catalog),
            );
            let mut hdr = String::new();
            if !catalog.format_into("prefs-hotkeys-edit-for", &[("cmd", cmd_disp)], &mut hdr) {
                hdr = format!("Edit binding for: {cmd_disp}");
            }
            ui.strong(hdr);
            if let Some(cmd_id) = target_cmd {
                ui.label(
                    egui::RichText::new(cmd_id)
                        .monospace()
                        .small()
                        .color(ui.visuals().weak_text_color()),
                );
            }
            if is_custom {
                ui.colored_label(
                    ui.visuals().hyperlink_color,
                    catalog.get("dlg-hotkeys-badge-custom").unwrap_or("Custom"),
                );
            }
        });

        ui.horizontal_wrapped(|ui| {
            let cap_lbl = if state.capturing {
                catalog
                    .get("prefs-hotkeys-press-combo")
                    .unwrap_or("Press a key combination (Esc to cancel)...")
            } else {
                catalog
                    .get("dlg-hotkeys-press-shortcut")
                    .unwrap_or("Press Shortcut...")
            };
            let cap_btn = egui::Button::new(cap_lbl).selected(state.capturing);
            if ui.add_enabled(has_cmd, cap_btn).clicked() {
                state.capturing = !state.capturing;
            }
            ui.checkbox(&mut state.mod_ctrl, "Ctrl");
            ui.checkbox(&mut state.mod_alt, "Alt");
            ui.checkbox(&mut state.mod_shift, "Shift");
            egui::ComboBox::from_id_salt("standalone_hotkeys_key")
                .selected_text(&state.key_name)
                .width(82.0)
                .show_ui(ui, |ui| {
                    for &k in KEY_CHOICES {
                        if ui.selectable_label(state.key_name == k, k).clicked() {
                            k.clone_into(&mut state.key_name);
                        }
                    }
                });
        });

        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(
                    has_cmd,
                    egui::Button::new(catalog.get("dlg-hotkeys-assign").unwrap_or("Assign")),
                )
                .clicked()
            {
                let _ = state.assign_selected(commands, catalog);
            }
            if ui
                .add_enabled(
                    has_active,
                    egui::Button::new(catalog.get("dlg-hotkeys-clear").unwrap_or("Clear")),
                )
                .clicked()
            {
                let _ = state.clear_selected(commands, catalog);
            }
            if ui
                .add_enabled(
                    is_custom,
                    egui::Button::new(
                        catalog
                            .get("dlg-hotkeys-reset-cmd")
                            .unwrap_or("Reset to Default"),
                    ),
                )
                .clicked()
            {
                let _ = state.reset_selected(commands, catalog);
            }
            if ui
                .button(
                    catalog
                        .get("prefs-hotkeys-reset")
                        .unwrap_or("Reset All Defaults"),
                )
                .clicked()
            {
                state.reset_all(commands, catalog);
            }
            if ui
                .button(
                    catalog
                        .get("dlg-hotkeys-import-aegisub")
                        .unwrap_or("Import Aegisub Hotkeys..."),
                )
                .clicked()
            {
                import_clicked = true;
            }
        });

        // Fixed-height reserved_status_slot prevents footer jitter when conflict/status toggles.
        let slot_w = ui.available_width().max(180.0);
        ui.allocate_ui_with_layout(
            Vec2::new(slot_w, 20.0),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.set_min_height(20.0);
                // Keep long import paths in this slot; egui shows the full label on hover.
                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
                if has_cmd
                    && let Some((conflict_ctx, conflict_cmd)) = state.conflicting_binding(target_ctx, target_cmd, commands)
                {
                    let chord_disp = state
                        .build_chord()
                        .map_or_else(String::new, |c| format_chord(c, loc));
                    let ctx_str = context_label(conflict_ctx, catalog);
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
                    ui.colored_label(ui.visuals().error_fg_color, msg);
                } else if let Some(ref msg) = state.status_message {
                    let col = if state.status_is_error {
                        ui.visuals().error_fg_color
                    } else {
                        ui.visuals().weak_text_color()
                    };
                    ui.colored_label(col, msg);
                }
            },
        );
    });
    import_clicked
}

// The standalone dialog already reserves space for its footer outside its own body scroll.
// Keep this inline so the outer modal's pinned footer cannot overlap its editor controls.
fn show_standalone_footer(ui: &mut Ui, catalog: &Catalog) -> HotkeysDialogAction {
    ui.add_space(6.0);
    ui.separator();
    ui.add_space(6.0);
    let mut action = HotkeysDialogAction::None;
    let avail = ui.available_width().max(260.0);
    ui.allocate_ui_with_layout(
        Vec2::new(avail, 27.0),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            let help_lbl = catalog.get("btn-help").unwrap_or("Help");
            if ui_theme::dialog_button_enabled(ui, true, help_lbl, false).clicked() {
                action = HotkeysDialogAction::Help;
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let apply_lbl = catalog.get("btn-apply").unwrap_or("Apply");
                let cancel_lbl = catalog.get("btn-cancel").unwrap_or("Cancel");
                let ok_lbl = catalog.get("btn-ok").unwrap_or("OK");
                if ui_theme::dialog_button_enabled(ui, true, apply_lbl, false).clicked() {
                    action = HotkeysDialogAction::Apply;
                }
                if ui_theme::dialog_button_enabled(ui, true, cancel_lbl, false).clicked() {
                    action = HotkeysDialogAction::Cancel;
                }
                if ui_theme::dialog_button_enabled(ui, true, ok_lbl, true).clicked() {
                    action = HotkeysDialogAction::Ok;
                }
            });
        },
    );
    action
}

/// Renders the standalone redesigned Hotkeys dialog (~780x540) with left Context sidebar,
/// search + filter pills, 4-column command table (`Default` vs `Shortcut`), bottom personalization
/// card (`Press Shortcut...`, `Assign`/`Clear`/`Reset to Default`), and `[Help]` + `[OK] [Cancel] [Apply]`.
pub fn show_hotkeys_dialog(
    ui: &mut Ui,
    state: &mut StandaloneHotkeysState,
    commands: &mut CommandRegistry,
    catalog: &Catalog,
) -> HotkeysDialogAction {
    state.begin_session(commands);
    let search_id = ui.make_persistent_id("standalone_hotkeys_search");
    let mut import_clicked = false;
    // Keep the footer pinned. The body itself scrolls only if wrapped controls
    // no longer fit after shrinking the two lists.
    let body_height = (ui.available_height() - 60.0).max(44.0);
    ScrollArea::vertical()
        .id_salt("standalone_hotkeys_body")
        .max_height(body_height)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            let body_bottom = ui.cursor().top() + body_height;
            ui.horizontal_top(|ui| {
                show_standalone_context_sidebar(ui, body_height, state, catalog);
                ui.allocate_ui(Vec2::new(6.0, body_height.min(380.0)), |ui| {
                    ui.separator();
                });
                ui.vertical(|ui| {
                    ui.set_min_width(480.0);
                    show_standalone_filter_bar(ui, search_id, state, catalog);
                    state.sync_rows(commands, catalog);
                    poll_standalone_hotkey_capture(ui, search_id, state, catalog.locale());
                    ui.add_space(4.0);
                    show_standalone_command_table(ui, body_bottom, state, commands, catalog);
                    ui.add_space(6.0);
                    import_clicked =
                        show_standalone_personalization_card(ui, state, commands, catalog);
                });
            });
        });

    let action = show_standalone_footer(ui, catalog);
    if import_clicked && action == HotkeysDialogAction::None {
        return HotkeysDialogAction::ImportAegisub;
    }
    match action {
        HotkeysDialogAction::Ok => state.commit_session(),
        HotkeysDialogAction::Apply => state.apply_session(commands),
        HotkeysDialogAction::Cancel => {
            let _ = state.cancel_session(commands);
        }
        HotkeysDialogAction::None
        | HotkeysDialogAction::Help
        | HotkeysDialogAction::ImportAegisub => {}
    }
    action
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

    #[test]
    fn standalone_hotkeys_warn_about_the_actual_conflicting_context() {
        use egui_kittest::{Harness, kittest::Queryable};

        let mut commands = CommandRegistry::new_default();
        let catalog = Catalog::for_locale(Locale::En);
        let mut state = StandaloneHotkeysState {
            selected_context: Some(HotkeyContext::Always),
            selected_row: Some((HotkeyContext::Always, "app/options")),
            mod_ctrl: true,
            key_name: "D".to_owned(),
            ..Default::default()
        };
        let mut harness = Harness::builder()
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                show_standalone_personalization_card(ui, &mut state, &mut commands, &catalog);
            });
        harness.run();
        harness.get_by_label_contains("'edit/line/split/before' in Subtitle Grid");
    }

    #[test]
    fn standalone_hotkeys_conflicts_show_both_live_bindings_until_unshadowed() {
        let mut commands = CommandRegistry::new_default();
        let catalog = Catalog::for_locale(Locale::En);
        let mut state = StandaloneHotkeysState {
            filter_kind: HotkeyFilterKind::Conflicts,
            ..Default::default()
        };
        let chord = KeyChord::from_parts(KeyChord::CTRL, "D").unwrap();
        let always = HotkeyContext::Always;
        let grid = HotkeyContext::SubtitleGrid;
        commands.rebind(always, chord, "app/options");
        assert_eq!(commands.lookup(grid, chord), Some("app/options"));
        for (ctx, cmd) in [(always, "app/options"), (grid, "edit/line/split/before")] {
            state.selected_context = Some(ctx);
            state.search = cmd.to_owned();
            state.sync_rows(&commands, &catalog);
            assert!(state.cached_rows.iter().any(|r| r.command_id == cmd));
        }

        commands.unbind(always, chord);
        state.sync_rows(&commands, &catalog);
        assert!(state.cached_rows.is_empty());
        assert_eq!(commands.lookup(grid, chord), Some("edit/line/split/before"));
    }

    #[test]
    fn standalone_hotkeys_compact_window_keeps_actions_in_bounds() {
        use egui_kittest::{Harness, kittest::Queryable};

        let size = Vec2::new(697.0, 391.0);
        let mut commands = CommandRegistry::new_default();
        let catalog = Catalog::for_locale(Locale::En);
        let mut state = StandaloneHotkeysState {
            selected_context: Some(HotkeyContext::Default),
            ..Default::default()
        };
        state.select_row(HotkeyContext::Default, "app/options", &commands);
        let pal = theme::palette(theme::ThemeSpec::Light);
        let mut harness = Harness::builder()
            .with_size(size)
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                ui_theme::show_modal_dialog_window_with_min(
                    ui.ctx(),
                    egui::Id::unique("compact_hotkeys_modal"),
                    "Hotkeys",
                    "Close",
                    Vec2::new(780.0, 540.0),
                    Vec2::new(720.0, 500.0),
                    true,
                    &pal,
                    |ui| show_hotkeys_dialog(ui, &mut state, &mut commands, &catalog),
                );
            });
        harness.run();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, size);
        for label in [
            "Press Shortcut...",
            "Assign",
            "Clear",
            "Reset to Default",
            "Help",
            "OK",
            "Cancel",
            "Apply",
        ] {
            let rect = harness.get_by_label(label).rect();
            assert!(
                screen.contains_rect(rect),
                "{label}: {rect:?} outside {screen:?}"
            );
        }
        harness.get_by_label("Clear").click();
        harness.run();
        harness.get_by_label_contains("Cleared shortcut for 'app/options'");
    }

    #[test]
    fn standalone_hotkeys_drop_hidden_target_and_capture_without_rebinding() {
        let mut commands = CommandRegistry::new_default();
        let catalog = Catalog::for_locale(Locale::En);
        let global = HotkeyContext::Default;
        let chord = KeyChord::from_parts(KeyChord::ALT, "O").unwrap();
        let mut state = StandaloneHotkeysState {
            selected_context: Some(global),
            ..Default::default()
        };
        state.select_row(global, "app/options", &commands);
        state.capturing = true;

        state.sync_rows(&commands, &catalog);
        // A visible row keeps its real context in All Contexts.
        state.selected_context = None;
        state.sync_rows(&commands, &catalog);
        assert_eq!(state.effective_target(), (global, Some("app/options")));

        // The Always row has the same ID but isn't the selected binding.
        state.selected_context = Some(HotkeyContext::Always);
        state.sync_rows(&commands, &catalog);
        assert!(!state.clear_selected(&mut commands, &catalog));
        assert!(!state.assign_selected(&mut commands, &catalog));
        assert!(!state.reset_selected(&mut commands, &catalog));
        assert!(!state.capture_chord(chord, Locale::En));
        assert_eq!(
            commands.lookup_in_context(global, chord),
            Some("app/options")
        );

        state.selected_context = Some(global);
        state.select_row(global, "app/options", &commands);
        state.search = "subtitle/save".to_owned();
        state.sync_rows(&commands, &catalog);
        assert_eq!(state.selected_row, None);
    }

    #[test]
    fn standalone_hotkeys_dialog_shows_defaults_customizes_resets_and_cancels() {
        use egui_kittest::Harness;
        use egui_kittest::kittest::Queryable;
        use std::cell::RefCell;
        use std::rc::Rc;

        let cmds = Rc::new(RefCell::new(CommandRegistry::new_default()));
        let state = Rc::new(RefCell::new(StandaloneHotkeysState::default()));
        let last_action = Rc::new(RefCell::new(HotkeysDialogAction::None));
        let cat = Catalog::for_locale(Locale::En);
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());

        let c_ui = Rc::clone(&cmds);
        let s_ui = Rc::clone(&state);
        let a_ui = Rc::clone(&last_action);
        let mut inited = false;
        let mut harness = Harness::builder()
            .with_size(Vec2::new(780.0, 540.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                if !inited {
                    ui.ctx().set_fonts(fonts.clone());
                    inited = true;
                }
                let act =
                    show_hotkeys_dialog(ui, &mut s_ui.borrow_mut(), &mut c_ui.borrow_mut(), &cat);
                if act != HotkeysDialogAction::None {
                    *a_ui.borrow_mut() = act;
                }
            });
        harness.run();

        assert!(harness.query_by_label("All Contexts").is_some());
        assert!(harness.query_by_label("Customized").is_some());
        assert!(harness.query_by_label("Conflicts").is_some());

        // Assign a custom shortcut to subtitle/save and verify Customized filter shows it.
        {
            let mut st = state.borrow_mut();
            st.selected_row = Some((HotkeyContext::Always, "subtitle/save"));
            st.mod_ctrl = true;
            st.mod_alt = true;
            st.mod_shift = false;
            "F8".clone_into(&mut st.key_name);
        }
        harness.get_by_label("Assign").click();
        harness.run();

        let custom_chord =
            KeyChord::from_parts(KeyChord::CTRL | KeyChord::ALT, "F8").expect("Ctrl+Alt+F8");
        assert_eq!(
            cmds.borrow()
                .lookup_in_context(HotkeyContext::Always, custom_chord),
            Some("subtitle/save")
        );
        assert!(
            cmds.borrow()
                .is_command_customized(HotkeyContext::Always, "subtitle/save")
        );

        // Cancel rolls back uncommitted customization cleanly.
        harness.get_by_label("Cancel").click();
        harness.run();
        assert_eq!(*last_action.borrow(), HotkeysDialogAction::Cancel);
        assert!(
            !cmds
                .borrow()
                .is_command_customized(HotkeyContext::Always, "subtitle/save")
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn regression_standalone_hotkeys_height_contexts_localized_names_and_zero_overlap() {
        use egui_kittest::Harness;
        use egui_kittest::kittest::Queryable;
        use std::cell::{Cell, RefCell};
        use std::rc::Rc;

        let cmds = Rc::new(RefCell::new(CommandRegistry::new_default()));
        let state = Rc::new(RefCell::new(StandaloneHotkeysState::default()));
        let cat = Rc::new(RefCell::new(Catalog::for_locale(Locale::En)));
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
        let dialog_rect = Rc::new(Cell::new(egui::Rect::NOTHING));
        let content_rect = Rc::new(Cell::new(egui::Rect::NOTHING));
        let pal = theme::palette(theme::ThemeSpec::Light);

        let c_ui = Rc::clone(&cmds);
        let s_ui = Rc::clone(&state);
        let cat_ui = Rc::clone(&cat);
        let r_ui = Rc::clone(&dialog_rect);
        let u_ui = Rc::clone(&content_rect);
        let mut inited = false;
        let mut harness = Harness::builder()
            .with_size(Vec2::new(900.0, 660.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                if !inited {
                    ui.ctx().set_fonts(fonts.clone());
                    inited = true;
                }
                ui_theme::show_modal_dialog_window_with_min(
                    ui.ctx(),
                    egui::Id::unique("regression_hotkeys_modal"),
                    "Hotkeys",
                    "Close",
                    Vec2::new(780.0, 540.0),
                    Vec2::new(720.0, 500.0),
                    true,
                    &pal,
                    |ui| {
                        r_ui.set(ui.max_rect());
                        let _ = show_hotkeys_dialog(
                            ui,
                            &mut s_ui.borrow_mut(),
                            &mut c_ui.borrow_mut(),
                            &cat_ui.borrow(),
                        );
                        u_ui.set(ui.min_rect());
                    },
                );
            });
        harness.run();

        let body_rect = dialog_rect.get();
        let used_rect = content_rect.get();
        assert!(
            body_rect.height() >= 480.0,
            "standalone Hotkeys modal inner height must be >= 480.0, got {}",
            body_rect.height()
        );
        assert!(
            used_rect.height() >= 440.0,
            "standalone Hotkeys content min height must not collapse, got {}",
            used_rect.height()
        );

        let context_labels = [
            "All Contexts",
            "Default (Global)",
            "Always",
            "Main Frame",
            "Audio",
            "Video",
            "Subtitle Grid",
            "Edit Box",
            "Timing",
            "Karaoke",
            "Styling Assistant",
        ];
        let mut visible_contexts = 0usize;
        let mut max_ctx_bottom = 0.0_f32;
        for lbl in context_labels {
            if let Some(node) = harness.query_by_label(lbl) {
                let r = node.rect();
                if r.height() > 0.0 {
                    visible_contexts += 1;
                    max_ctx_bottom = max_ctx_bottom.max(r.bottom());
                }
            }
        }
        assert!(
            visible_contexts >= 8,
            "expected >= 8 context entries visible without scrolling, got {visible_contexts}"
        );
        assert_eq!(visible_contexts, 11, "all 11 contexts should fit cleanly");

        let help_top = harness.get_by_label("Help").rect().top();
        assert!(
            max_ctx_bottom <= help_top,
            "context sidebar bottom ({max_ctx_bottom}) overlapped footer Help ({help_top})"
        );

        assert!(harness.query_by_label("Reset All Defaults").is_some());
        assert!(harness.query_by_label("Reset to Default").is_some());
        assert!(harness.query_by_label("Reset Defaults").is_none());

        // Search for Save Subtitles and verify human-readable localized name & 0 px overlap.
        state.borrow_mut().search = "save subtitles".to_owned();
        state.borrow_mut().invalidate_cache();
        harness.run();

        let save_row = harness
            .query_by_label("Save Subtitles")
            .expect("Save Subtitles row must display localized command name");
        let save_rect = save_row.rect();
        assert!(
            harness.query_by_label("subtitle/save").is_none(),
            "raw command ID must not replace localized command name in table"
        );
        save_row.click();
        harness.run();

        let personalize_top = harness.get_by_label("Press Shortcut...").rect().top();
        let save_bottom = harness.get_by_label("Save Subtitles").rect().bottom();
        assert!(
            save_bottom <= personalize_top,
            "table row bottom ({save_bottom}) must not overlap Personalize card top ({personalize_top})"
        );
        assert!(save_rect.height() > 0.0);
        assert!(harness.query_by_label("subtitle/save").is_some());

        // Vietnamese UTF-8 case-insensitive search + localized command name.
        *cat.borrow_mut() = Catalog::for_locale(Locale::Vi);
        {
            let mut st = state.borrow_mut();
            st.search = "LƯU PHỤ ĐỀ".to_owned();
            st.invalidate_cache();
        }
        harness.run();
        assert!(
            harness.query_by_label("Lưu phụ đề").is_some(),
            "Vietnamese UTF-8 CI search must match Lưu phụ đề"
        );
    }

    #[test]
    fn numpad_chords_300_to_315_populate_fields_and_standalone_search_resets_on_cancel() {
        for (code, expected) in [
            (300, "KP_0"),
            (305, "KP_5"),
            (309, "KP_9"),
            (310, "KP_Enter"),
            (311, "KP_Add"),
            (312, "KP_Subtract"),
            (313, "KP_Multiply"),
            (314, "KP_Divide"),
            (315, "KP_Decimal"),
        ] {
            assert!(KEY_CHOICES.contains(&expected), "missing {expected}");
            let chord = KeyChord::from_parts(KeyChord::CTRL, expected).expect("valid numpad chord");
            assert_eq!(chord.raw_code() & 0xFFFF, code);
            let mut ctrl = false;
            let mut alt = false;
            let mut shift = false;
            let mut key_name = String::from("Space");
            apply_chord_to_fields(chord, &mut ctrl, &mut alt, &mut shift, &mut key_name);
            assert!(ctrl);
            assert_eq!(key_name, expected);
        }

        let mut reg = CommandRegistry::new_default();
        let mut st = StandaloneHotkeysState::default();
        st.begin_session(&reg);
        st.search = "sticky query".to_owned();
        st.status_message = Some("old msg".to_owned());
        assert!(st.cancel_session(&mut reg));
        assert_eq!(st.search, "");
        assert!(st.status_message.is_none());

        // Also clear stale search/status left across OK -> reopen.
        st.begin_session(&reg);
        st.search = "old filter".to_owned();
        st.commit_session();
        st.begin_session(&reg);
        assert_eq!(st.search, "");

        let mut cap = HotkeyEditorState {
            capturing: true,
            ..Default::default()
        };
        assert!(cap.capture_chord(KeyChord::from_parts(0, "KP_5").expect("KP_5"), Locale::En,));
        assert!(!cap.capturing);
        assert_eq!(cap.key_name, "KP_5");
        assert_eq!(cap.build_chord(), KeyChord::from_parts(0, "KP_5"));

        st.capturing = true;
        assert!(st.capture_chord(
            KeyChord::from_parts(0, "KP_Enter").expect("KP_Enter"),
            Locale::En,
        ));
        assert!(!st.capturing);
        assert_eq!(st.key_name, "KP_Enter");
    }
}

#[cfg(test)]
mod w19_n24_hotkeys_tests {
    use super::*;

    #[test]
    fn w19_n24_hotkeys_editor_preview_conflict_detects_always_vs_specific_context() {
        let reg = CommandRegistry::new_default();
        let mut dlg = StandaloneHotkeysState {
            mod_ctrl: true,
            key_name: "D".to_owned(),
            ..Default::default()
        };
        // Binding Ctrl+D in Always must preview conflict with SubtitleGrid's edit/line/split/before
        let conflict = dlg.preview_conflict(HotkeyContext::Always, Some("file/save"), &reg);
        assert_eq!(
            conflict.as_deref(),
            Some("edit/line/split/before"),
            "preview_conflict in Always must detect shadowed SubtitleGrid Ctrl+D"
        );

        let mut editor = HotkeyEditorState {
            context: HotkeyContext::Always,
            selected_command: Some("file/save".to_owned()),
            mod_ctrl: true,
            key_name: "D".to_owned(),
            ..Default::default()
        };
        assert_eq!(
            editor.preview_conflict(&reg).as_deref(),
            Some("edit/line/split/before"),
            "HotkeyEditorState::preview_conflict in Always must detect shadowed SubtitleGrid Ctrl+D"
        );
        // Also reverse: if Always binds a chord, preview_conflict in SubtitleGrid must detect it
        let mut reg2 = CommandRegistry::new_default();
        let ctrl_alt_k =
            KeyChord::from_parts(KeyChord::CTRL | KeyChord::ALT, "K").expect("Ctrl+Alt+K");
        assert_eq!(
            reg2.lookup_in_context(HotkeyContext::SubtitleGrid, ctrl_alt_k),
            None
        );
        reg2.rebind(HotkeyContext::Always, ctrl_alt_k, "file/save");
        dlg.mod_alt = true;
        dlg.key_name = "K".to_owned();
        assert_eq!(
            dlg.preview_conflict(HotkeyContext::SubtitleGrid, Some("edit/copy"), &reg2)
                .as_deref(),
            Some("file/save"),
            "preview_conflict in SubtitleGrid must detect shadowing Always binding"
        );
        editor.context = HotkeyContext::SubtitleGrid;
        editor.selected_command = Some("edit/copy".to_owned());
        editor.mod_alt = true;
        editor.key_name = "K".to_owned();
        assert_eq!(editor.preview_conflict(&reg2).as_deref(), Some("file/save"));
    }
}
