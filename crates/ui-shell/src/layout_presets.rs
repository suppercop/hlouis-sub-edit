//! Named workspace layout presets for the four-panel layout.

use layout::{DetachedVideoState, LayoutState, ViewMode};
use settings::SavedLayoutPreset;

#[inline]
const fn view_mode_to_str(mode: ViewMode) -> &'static str {
    match mode {
        ViewMode::Full => "Full",
        ViewMode::VideoAndSubs => "VideoAndSubs",
        ViewMode::AudioAndSubs => "AudioAndSubs",
        ViewMode::SubsOnly => "SubsOnly",
    }
}

#[inline]
fn str_to_view_mode(s: &str) -> ViewMode {
    match s {
        "VideoAndSubs" => ViewMode::VideoAndSubs,
        "AudioAndSubs" => ViewMode::AudioAndSubs,
        "SubsOnly" => ViewMode::SubsOnly,
        _ => ViewMode::Full,
    }
}

/// Canonical built-in preset name identifiers.
pub const BUILTIN_CLASSIC: &str = "Classic";
pub const BUILTIN_TIMING_FOCUS: &str = "Timing Focus";
pub const BUILTIN_TYPESETTING_FOCUS: &str = "Typesetting Focus";
pub const BUILTIN_SUBS_ONLY: &str = "Subs Only";

/// Maps legacy built-in preset names to their current canonical identifiers.
#[must_use]
pub fn canonical_preset_name(name: &str) -> &str {
    match name {
        "Classic 3.2.2 (Default)" => BUILTIN_CLASSIC,
        "Timing Focus (Wide Audio)" => BUILTIN_TIMING_FOCUS,
        "Typesetting Focus (Large Video)" => BUILTIN_TYPESETTING_FOCUS,
        "Subs Only (Full Grid)" => BUILTIN_SUBS_ONLY,
        other => other,
    }
}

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
    /// Creates the default preset catalog (`Classic`, `Timing Focus`, `Typesetting Focus`, `Subs Only`).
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
                    name: BUILTIN_CLASSIC.to_owned(),
                    builtin: true,
                    state: classic,
                },
                LayoutPreset {
                    name: BUILTIN_TIMING_FOCUS.to_owned(),
                    builtin: true,
                    state: timing_focus,
                },
                LayoutPreset {
                    name: BUILTIN_TYPESETTING_FOCUS.to_owned(),
                    builtin: true,
                    state: typesetting_focus,
                },
                LayoutPreset {
                    name: BUILTIN_SUBS_ONLY.to_owned(),
                    builtin: true,
                    state: subs_only,
                },
            ],
            active_preset: BUILTIN_CLASSIC.to_owned(),
            new_preset_name: String::new(),
        }
    }

    /// Applies the preset named `name` (or its legacy alias) onto `target`, returning `true` if
    /// found.
    pub fn apply_preset(&mut self, name: &str, target: &mut LayoutState) -> bool {
        let canonical = canonical_preset_name(name);
        if let Some(p) = self.presets.iter().find(|p| p.name == canonical) {
            let prev_dv = target.detached_video;
            *target = p.state;
            let default_dv = DetachedVideoState::default();
            let preset_has_custom_geom = (p.state.detached_video.x - default_dv.x).abs() > 1e-3
                || (p.state.detached_video.y - default_dv.y).abs() > 1e-3
                || (p.state.detached_video.w - default_dv.w).abs() > 1e-3
                || (p.state.detached_video.h - default_dv.h).abs() > 1e-3;
            if !preset_has_custom_geom {
                target.detached_video.x = prev_dv.x;
                target.detached_video.y = prev_dv.y;
                target.detached_video.w = prev_dv.w;
                target.detached_video.h = prev_dv.h;
            }
            canonical.clone_into(&mut self.active_preset);
            true
        } else {
            false
        }
    }

    /// Saves `current` as a new (or updated) user preset named `name`.
    pub fn save_preset(&mut self, name: &str, current: LayoutState) -> bool {
        let clean = canonical_preset_name(name.trim());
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
            BUILTIN_CLASSIC.clone_into(&mut self.active_preset);
        }
        removed
    }

    /// Exports all custom (non-built-in) presets into persisted [`SavedLayoutPreset`] records.
    #[must_use]
    pub fn to_saved_presets(&self) -> Vec<SavedLayoutPreset> {
        self.presets
            .iter()
            .filter(|p| !p.builtin)
            .map(|p| SavedLayoutPreset {
                name: p.name.clone(),
                mode: view_mode_to_str(p.state.mode).to_owned(),
                top_height_ratio: p.state.top_height_ratio,
                video_width_ratio: p.state.video_width_ratio,
                audio_height_ratio: p.state.audio_height_ratio,
                detached_video: p.state.detached_video.detached,
            })
            .collect()
    }

    /// Replaces custom (non-built-in) presets from persisted [`SavedLayoutPreset`] records.
    pub fn load_custom_presets(&mut self, saved: &[SavedLayoutPreset]) {
        self.presets.retain(|p| p.builtin);
        for item in saved {
            let trimmed = item.name.trim();
            if trimmed.is_empty() || self.presets.iter().any(|p| p.name == trimmed) {
                continue;
            }
            let mut st = LayoutState {
                mode: str_to_view_mode(&item.mode),
                top_height_ratio: item.top_height_ratio.clamp(0.15, 0.88),
                video_width_ratio: item.video_width_ratio.clamp(0.15, 0.88),
                audio_height_ratio: item.audio_height_ratio.clamp(0.15, 0.88),
                ..LayoutState::default()
            };
            st.detached_video.detached = item.detached_video;
            self.presets.push(LayoutPreset {
                name: trimmed.to_owned(),
                builtin: false,
                state: st,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_builtin_names_and_legacy_aliases_work() {
        let mut mgr = LayoutPresetManager::new_with_builtins();
        let names: Vec<&str> = mgr.presets.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(
            names,
            ["Classic", "Timing Focus", "Typesetting Focus", "Subs Only"]
        );

        let mut st = LayoutState::default();
        assert!(mgr.apply_preset("Typesetting Focus (Large Video)", &mut st));
        assert_eq!(mgr.active_preset, "Typesetting Focus");
        assert!((st.video_width_ratio - 0.66).abs() < 1e-4);

        assert!(mgr.apply_preset("Classic 3.2.2 (Default)", &mut st));
        assert_eq!(mgr.active_preset, "Classic");

        assert!(!mgr.save_preset("Classic", st));
        assert!(!mgr.save_preset("Classic 3.2.2 (Default)", st));
        assert!(mgr.save_preset("My Custom", st));
        assert_eq!(mgr.presets.len(), 5);
        assert_eq!(mgr.presets[4].name, "My Custom");
        assert!(!mgr.presets[4].builtin);
        assert!(mgr.delete_preset("My Custom"));
        assert_eq!(mgr.active_preset, "Classic");

        let mut st_custom = LayoutState {
            mode: ViewMode::VideoAndSubs,
            top_height_ratio: 0.71,
            video_width_ratio: 0.44,
            audio_height_ratio: 0.58,
            ..LayoutState::default()
        };
        st_custom.detached_video.detached = true;
        assert!(mgr.save_preset("Streamer", st_custom));
        let exported = mgr.to_saved_presets();
        assert_eq!(exported.len(), 1);
        assert_eq!(exported[0].name, "Streamer");
        let mut mgr2 = LayoutPresetManager::new_with_builtins();
        mgr2.load_custom_presets(&exported);
        let mut restored = LayoutState::default();
        assert!(mgr2.apply_preset("Streamer", &mut restored));
        assert_eq!(restored.mode, ViewMode::VideoAndSubs);
        assert!(restored.detached_video.detached);
        assert!((restored.top_height_ratio - 0.71).abs() < 1e-4);
    }
}
