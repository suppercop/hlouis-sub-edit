//! Interactive context-aware Hotkey Editor page inside Preferences (`egui 0.37`),
//! featuring Aegisub-style "press the new key" live capture (Esc cancels), manual
//! modifier + key controls, and pre-save conflict detection.

use commands::{CommandRegistry, HotkeyContext, KeyChord};
use egui::{Color32, Event, Key, Modifiers, RichText, ScrollArea, Ui};
use i18n_catalog::Catalog;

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
    "A", "B", "C", "D", "E", "F", "G", "H", "I", "J", "K", "L", "M", "N", "O", "P", "Q", "R", "S",
    "T", "U", "V", "W", "X", "Y", "Z", "0", "1", "2", "3", "4", "5", "6", "7", "8", "9", "F1",
    "F2", "F3", "F4", "F5", "F6", "F7", "F8", "F9", "F10", "F11", "F12", "Space", "Return",
    "Escape", "Tab", "Delete", "Insert", "Home", "End", "PageUp", "PageDown", "Left", "Right",
    "Up", "Down",
];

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
        }
    }
}

impl HotkeyEditorState {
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
        if let Some(existing) = commands.lookup(self.context, chord) {
            if self.selected_command.as_deref() != Some(existing) {
                return Some(existing.to_owned());
            }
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
        self.status_message = Some(format!(
            "Bound {} -> {} ({:?})",
            chord.display_en(),
            cmd_id,
            self.context
        ));
        true
    }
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
        _ => None,
    }
}

fn context_label(ctx: HotkeyContext) -> &'static str {
    for &(c, label) in EDITABLE_CONTEXTS {
        if c == ctx {
            return label;
        }
    }
    "Default"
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
        ui.label("Context:");
        egui::ComboBox::from_id_salt("prefs_hotkeys_context")
            .selected_text(context_label(editor.context))
            .width(150.0)
            .show_ui(ui, |ui| {
                for &(ctx, label) in EDITABLE_CONTEXTS {
                    ui.selectable_value(&mut editor.context, ctx, label);
                }
            });

        ui.label("Filter:");
        ui.add(
            egui::TextEdit::singleline(filter)
                .hint_text("Search command...")
                .desired_width(140.0),
        );

        if ui.button("Reset Defaults").clicked() {
            commands.reset_to_defaults();
            editor.status_message = Some("Restored default hotkeys.".to_owned());
        }
    });

    let conflict_count = commands.conflicts().len();
    if conflict_count > 0 {
        ui.colored_label(
            Color32::from_rgb(220, 80, 60),
            format!("Registered conflicts: {conflict_count}"),
        );
    }

    ui.separator();

    // 2. Scrollable command + binding list for the selected context
    let bindings = commands.bindings_for_context(editor.context);
    let q = filter.to_ascii_lowercase();
    let mut unbind_chord: Option<KeyChord> = None;

    ScrollArea::vertical()
        .id_salt("prefs_hotkeys_list")
        .max_height(155.0)
        .show(ui, |ui| {
            for cmd in commands::COMMANDS {
                if !q.is_empty() && !cmd.id.to_ascii_lowercase().contains(&q) {
                    continue;
                }
                let bound_chords: Vec<KeyChord> = bindings
                    .iter()
                    .filter_map(|(chord, id)| if id == cmd.id { Some(*chord) } else { None })
                    .collect();
                let shortcut_str = if bound_chords.is_empty() {
                    "(unbound)".to_owned()
                } else {
                    bound_chords
                        .iter()
                        .map(|c| c.display_en())
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                let selected = editor.selected_command.as_deref() == Some(cmd.id);
                ui.horizontal(|ui| {
                    if ui
                        .selectable_label(selected, format!("{}  [{}]", cmd.id, shortcut_str))
                        .clicked()
                    {
                        editor.selected_command = Some(cmd.id.to_owned());
                    }
                    if let Some(&first_chord) = bound_chords.first() {
                        if ui.small_button("Unbind").clicked() {
                            unbind_chord = Some(first_chord);
                        }
                    }
                });
            }
        });

    if let Some(chord) = unbind_chord {
        commands.unbind(editor.context, chord);
        editor.status_message = Some(format!(
            "Unbound {} in {:?}",
            chord.display_en(),
            editor.context
        ));
    }

    ui.separator();

    // 3. Inline Aegisub-style "Press the new key" capture field + manual chord builder
    ui.group(|ui| {
        let sel_label = editor
            .selected_command
            .as_deref()
            .unwrap_or("(click a command above)");
        ui.label(RichText::new(format!("Edit binding for: {sel_label}")).strong());

        ui.horizontal(|ui| {
            let cap_label = if editor.capturing {
                "Press a key combination (Esc to cancel)...".to_owned()
            } else {
                let cur = editor
                    .build_chord()
                    .map_or_else(|| "None".to_owned(), KeyChord::display_en);
                format!("Press new key...  [Current: {cur}]")
            };
            let btn = if editor.capturing {
                egui::Button::new(RichText::new(cap_label).strong())
                    .fill(Color32::from_rgb(56, 108, 176))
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
                        ui.selectable_value(&mut editor.key_name, k.to_owned(), k);
                    }
                });
            if ui.button("Bind / Update").clicked() {
                let _ = editor.apply_binding(commands);
            }
        });

        // Pre-save conflict warning banner
        if let Some(conflict_cmd) = editor.preview_conflict(commands) {
            let chord_disp = editor
                .build_chord()
                .map_or_else(String::new, KeyChord::display_en);
            ui.colored_label(
                Color32::from_rgb(220, 80, 60),
                format!(
                    "Conflict: {chord_disp} is already bound to '{conflict_cmd}' in {}.",
                    context_label(editor.context)
                ),
            );
        }

        if let Some(ref msg) = editor.status_message {
            ui.small(msg);
        }
    });
}
