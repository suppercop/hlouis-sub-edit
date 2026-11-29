//! Named workspace layout presets for the classic Aegisub 3.2.2 four-panel layout.

use layout::{DetachedVideoState, LayoutState, ViewMode};

/// Named layout preset storing a complete [`LayoutState`].
#[derive(Debug, Clone, PartialEq)]
pub struct LayoutPreset {
    pub name: String,
    pub builtin: bool,
    pub state: LayoutState,
}

/// Manages built-in and user-saved layout presets.
#[derive(Debug, Clone)]
pub struct LayoutPresetManager {
    pub presets: Vec<LayoutPreset>,
    pub active_preset: String,
    pub new_preset_name: String,
}

impl Default for LayoutPresetManager {
    fn default() -> Self {
        Self::new_with_builtins()
    }
}

impl LayoutPresetManager {
    /// Creates the default preset catalog (Classic 3.2.2, Timing Focus, Typesetting Focus, Subs Only).
    #[must_use]
    pub fn new_with_builtins() -> Self {
        let classic = LayoutState::default();
        let timing_focus = LayoutState {
            mode: ViewMode::Full,
            top_height_ratio: 0.64,
            video_width_ratio: 0.36,
            audio_height_ratio: 0.62,
            detached_video: DetachedVideoState::default(),
            ..LayoutState::default()
        };
        let typesetting_focus = LayoutState {
            mode: ViewMode::Full,
            top_height_ratio: 0.72,
            video_width_ratio: 0.66,
            audio_height_ratio: 0.45,
            detached_video: DetachedVideoState::default(),
            ..LayoutState::default()
        };
        let subs_only = LayoutState {
            mode: ViewMode::SubsOnly,
            ..LayoutState::default()
        };

        Self {
            presets: vec![
                LayoutPreset {
                    name: "Classic 3.2.2 (Default)".to_owned(),
                    builtin: true,
                    state: classic,
                },
                LayoutPreset {
                    name: "Timing Focus (Wide Audio)".to_owned(),
                    builtin: true,
                    state: timing_focus,
                },
                LayoutPreset {
                    name: "Typesetting Focus (Large Video)".to_owned(),
                    builtin: true,
                    state: typesetting_focus,
                },
                LayoutPreset {
                    name: "Subs Only (Full Grid)".to_owned(),
                    builtin: true,
                    state: subs_only,
                },
            ],
            active_preset: "Classic 3.2.2 (Default)".to_owned(),
            new_preset_name: String::new(),
        }
    }

    /// Applies the preset named `name` onto `target`, returning `true` if found.
    pub fn apply_preset(&mut self, name: &str, target: &mut LayoutState) -> bool {
        if let Some(p) = self.presets.iter().find(|p| p.name == name) {
            *target = p.state;
            name.clone_into(&mut self.active_preset);
            true
        } else {
            false
        }
    }

    /// Saves `current` as a new (or updated) user preset named `name`.
    pub fn save_preset(&mut self, name: &str, current: LayoutState) -> bool {
        let clean = name.trim();
        if clean.is_empty() {
            return false;
        }
        if let Some(existing) = self.presets.iter_mut().find(|p| p.name == clean) {
            if existing.builtin {
                return false;
            }
            existing.state = current;
        } else {
            self.presets.push(LayoutPreset {
                name: clean.to_owned(),
                builtin: false,
                state: current,
            });
        }
        clean.clone_into(&mut self.active_preset);
        true
    }

    /// Deletes a custom (non-built-in) preset by `name`.
    pub fn delete_preset(&mut self, name: &str) -> bool {
        let before = self.presets.len();
        self.presets.retain(|p| p.builtin || p.name != name);
        let removed = self.presets.len() < before;
        if removed && self.active_preset == name {
            "Classic 3.2.2 (Default)".clone_into(&mut self.active_preset);
        }
        removed
    }
}
