//! Audio Equalizer dialog model (10-band graphic EQ with built-in presets, user profiles,
//! clamping, and automatic headroom calculation).

use crate::ValidationError;
use serde::{Deserialize, Serialize};
use settings::{AUDIO_EQ_MAX_DB, AUDIO_EQ_MIN_DB, AudioEqProfile};

/// Standard 10-band ISO octave center frequencies in Hertz.
pub const AUDIO_EQ_FREQUENCIES_HZ: [u32; 10] =
    [31, 62, 125, 250, 500, 1000, 2000, 4000, 8000, 16000];

/// Logical studio role grouping for built-in 10-band Audio Equalizer presets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AudioEqCategory {
    /// Reference targets and natural Hi-Fi curves.
    StudioAudiophile,
    /// Speech intelligibility, whisper timing, and sibilance control.
    SubtitleVocal,
    /// Theatrical, anime/J-Pop, and concert stage mastering curves.
    CinemaAnime,
    /// Equal-loudness and physical driver acoustic compensation.
    AcousticCompensation,
}

impl AudioEqCategory {
    /// All preset categories in display order.
    pub const ALL: [Self; 4] = [
        Self::StudioAudiophile,
        Self::SubtitleVocal,
        Self::CinemaAnime,
        Self::AcousticCompensation,
    ];

    /// Fluent catalog key for the localized category heading.
    #[inline]
    #[must_use]
    pub const fn ftl_key(self) -> &'static str {
        match self {
            Self::StudioAudiophile => "dlg-eq-cat-studio-audiophile",
            Self::SubtitleVocal => "dlg-eq-cat-subtitle-vocal",
            Self::CinemaAnime => "dlg-eq-cat-cinema-anime",
            Self::AcousticCompensation => "dlg-eq-cat-acoustic-compensation",
        }
    }
}

/// Built-in 10-band studio-reference equalizer presets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum AudioEqPreset {
    #[default]
    Flat,
    HarmanAe,
    DiffuseField,
    HiFiWarmth,
    DialogueClarity,
    WhisperIsolation,
    DeEsser,
    ThxCinema,
    AnimeJpop,
    OrchestralStage,
    LateNightIso226,
    LaptopSpeaker,
}

impl AudioEqPreset {
    /// Deprecated alias retained for legacy tests/callers; maps to [`Self::ThxCinema`].
    #[doc(hidden)]
    #[allow(non_upper_case_globals)]
    pub const ActionDramatic: Self = Self::ThxCinema;
    /// Deprecated alias retained for legacy tests/callers; maps to [`Self::HiFiWarmth`].
    #[doc(hidden)]
    #[allow(non_upper_case_globals)]
    pub const DramaRomance: Self = Self::HiFiWarmth;
    /// Deprecated alias retained for legacy tests/callers; maps to [`Self::DeEsser`].
    #[doc(hidden)]
    #[allow(non_upper_case_globals)]
    pub const ChillSoft: Self = Self::DeEsser;

    /// All 12 built-in studio-reference presets in display order.
    pub const ALL: [Self; 12] = [
        Self::Flat,
        Self::HarmanAe,
        Self::DiffuseField,
        Self::HiFiWarmth,
        Self::DialogueClarity,
        Self::WhisperIsolation,
        Self::DeEsser,
        Self::ThxCinema,
        Self::AnimeJpop,
        Self::OrchestralStage,
        Self::LateNightIso226,
        Self::LaptopSpeaker,
    ];

    /// Category for grouped selector presentation.
    #[inline]
    #[must_use]
    pub const fn category(self) -> AudioEqCategory {
        match self {
            Self::Flat | Self::HarmanAe | Self::DiffuseField | Self::HiFiWarmth => {
                AudioEqCategory::StudioAudiophile
            }
            Self::DialogueClarity | Self::WhisperIsolation | Self::DeEsser => {
                AudioEqCategory::SubtitleVocal
            }
            Self::ThxCinema | Self::AnimeJpop | Self::OrchestralStage => {
                AudioEqCategory::CinemaAnime
            }
            Self::LateNightIso226 | Self::LaptopSpeaker => AudioEqCategory::AcousticCompensation,
        }
    }

    /// Stable serialized preset identifier.
    #[inline]
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::Flat => "flat",
            Self::HarmanAe => "harman_ae",
            Self::DiffuseField => "diffuse_field",
            Self::HiFiWarmth => "hifi_warmth",
            Self::DialogueClarity => "dialogue_clarity",
            Self::WhisperIsolation => "whisper_isolation",
            Self::DeEsser => "de_esser",
            Self::ThxCinema => "thx_cinema",
            Self::AnimeJpop => "anime_jpop",
            Self::OrchestralStage => "orchestral_stage",
            Self::LateNightIso226 => "late_night_iso226",
            Self::LaptopSpeaker => "laptop_speaker",
        }
    }

    /// Fluent catalog key for localized preset display name.
    #[inline]
    #[must_use]
    pub const fn ftl_key(self) -> &'static str {
        match self {
            Self::Flat => "dlg-eq-preset-flat",
            Self::HarmanAe => "dlg-eq-preset-harman-ae",
            Self::DiffuseField => "dlg-eq-preset-diffuse-field",
            Self::HiFiWarmth => "dlg-eq-preset-hifi-warmth",
            Self::DialogueClarity => "dlg-eq-preset-dialogue-clarity",
            Self::WhisperIsolation => "dlg-eq-preset-whisper-isolation",
            Self::DeEsser => "dlg-eq-preset-de-esser",
            Self::ThxCinema => "dlg-eq-preset-thx-cinema",
            Self::AnimeJpop => "dlg-eq-preset-anime-jpop",
            Self::OrchestralStage => "dlg-eq-preset-orchestral-stage",
            Self::LateNightIso226 => "dlg-eq-preset-late-night-iso226",
            Self::LaptopSpeaker => "dlg-eq-preset-laptop-speaker",
        }
    }

    /// Fluent catalog key for localized one-line description tooltip.
    #[inline]
    #[must_use]
    pub const fn desc_ftl_key(self) -> &'static str {
        match self {
            Self::Flat => "dlg-eq-preset-flat-desc",
            Self::HarmanAe => "dlg-eq-preset-harman-ae-desc",
            Self::DiffuseField => "dlg-eq-preset-diffuse-field-desc",
            Self::HiFiWarmth => "dlg-eq-preset-hifi-warmth-desc",
            Self::DialogueClarity => "dlg-eq-preset-dialogue-clarity-desc",
            Self::WhisperIsolation => "dlg-eq-preset-whisper-isolation-desc",
            Self::DeEsser => "dlg-eq-preset-de-esser-desc",
            Self::ThxCinema => "dlg-eq-preset-thx-cinema-desc",
            Self::AnimeJpop => "dlg-eq-preset-anime-jpop-desc",
            Self::OrchestralStage => "dlg-eq-preset-orchestral-stage-desc",
            Self::LateNightIso226 => "dlg-eq-preset-late-night-iso226-desc",
            Self::LaptopSpeaker => "dlg-eq-preset-laptop-speaker-desc",
        }
    }

    /// Alias for [`Self::desc_ftl_key`].
    #[inline]
    #[must_use]
    pub const fn description_ftl_key(self) -> &'static str {
        self.desc_ftl_key()
    }

    /// Parses a stable preset identifier, including backward-compatible legacy Wave 2 IDs.
    #[must_use]
    pub fn from_id(id: &str) -> Option<Self> {
        match id {
            "flat" => Some(Self::Flat),
            "harman_ae" => Some(Self::HarmanAe),
            "diffuse_field" => Some(Self::DiffuseField),
            "hifi_warmth" | "drama_romance" => Some(Self::HiFiWarmth),
            "dialogue_clarity" => Some(Self::DialogueClarity),
            "whisper_isolation" => Some(Self::WhisperIsolation),
            "de_esser" | "chill_soft" => Some(Self::DeEsser),
            "thx_cinema" | "action_dramatic" => Some(Self::ThxCinema),
            "anime_jpop" => Some(Self::AnimeJpop),
            "orchestral_stage" => Some(Self::OrchestralStage),
            "late_night_iso226" => Some(Self::LateNightIso226),
            "laptop_speaker" => Some(Self::LaptopSpeaker),
            _ => None,
        }
    }

    /// 10-band gain curve in dB (`[-12.0, +12.0]`) for this built-in preset.
    /// Matches `audio_eq::EqPreset::gains_db` identically.
    #[inline]
    #[must_use]
    pub const fn bands_db(self) -> [f32; 10] {
        match self {
            Self::Flat => [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            Self::HarmanAe => [3.5, 2.5, 1.0, 0.0, -0.5, 0.0, 1.5, 2.0, 0.5, -0.5],
            Self::DiffuseField => [-1.5, -1.0, -0.5, 0.0, 0.0, 0.5, 1.5, 2.0, 1.5, 1.0],
            Self::HiFiWarmth => [1.5, 2.0, 2.0, 1.5, 0.5, 1.0, 1.5, 0.5, -0.5, -1.0],
            Self::DialogueClarity => [-6.0, -5.0, -3.5, -2.0, -0.5, 2.0, 3.5, 3.0, -1.5, -3.0],
            Self::WhisperIsolation => [-9.0, -8.0, -6.5, -4.0, -1.0, 2.0, 4.0, 4.5, 2.5, -1.5],
            Self::DeEsser => [0.5, 1.0, 0.5, 0.0, 0.5, 1.0, 0.0, -3.5, -4.5, -3.0],
            Self::ThxCinema => [4.5, 4.0, 2.0, 0.0, -1.5, -0.5, 1.5, 2.5, 3.0, 2.0],
            Self::AnimeJpop => [3.0, 3.5, 1.5, 0.0, -1.0, 1.0, 2.5, 2.0, 3.0, 2.5],
            Self::OrchestralStage => [2.0, 2.5, 1.5, 0.5, 0.0, 0.5, 1.0, 1.5, 2.5, 2.0],
            Self::LateNightIso226 => [3.0, 4.0, 3.0, 1.0, 0.0, 0.5, 2.0, 2.5, 1.0, 0.0],
            Self::LaptopSpeaker => [-7.0, -4.0, 3.5, 3.0, 1.0, 1.5, 2.0, 2.5, 1.5, -1.0],
        }
    }
}

/// UI-independent dialog model for the 10-band Audio Equalizer window.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioEqDialog {
    /// Master enable toggle (default off).
    pub enabled: bool,
    /// Active built-in preset ID, user profile name, or `"custom"`.
    pub active_preset: String,
    /// Per-band gains in dB (`[-12.0, +12.0]`), corresponding to [`AUDIO_EQ_FREQUENCIES_HZ`].
    pub bands_db: [f32; 10],
    /// User-saved equalizer profiles.
    pub profiles: Vec<AudioEqProfile>,
}

impl Default for AudioEqDialog {
    fn default() -> Self {
        Self {
            enabled: false,
            active_preset: AudioEqPreset::Flat.id().to_owned(),
            bands_db: [0.0; 10],
            profiles: Vec::new(),
        }
    }
}

impl AudioEqDialog {
    /// Returns the 10 center frequencies in Hz.
    #[inline]
    #[must_use]
    pub const fn frequencies_hz() -> &'static [u32; 10] {
        &AUDIO_EQ_FREQUENCIES_HZ
    }

    /// Toggles the master equalizer bypass state (0 allocations).
    #[inline]
    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    /// Updates one band gain in dB, clamping to `[-12.0, +12.0]`, and returns the clamped gain.
    /// Marks `active_preset` as `"custom"` if it differs from the previous value.
    ///
    /// # Errors
    /// Returns [`ValidationError::InvalidEqBandIndex`] if `band_idx >= 10` or
    /// [`ValidationError::InvalidEqGain`] if `gain_db` is non-finite.
    #[inline]
    pub fn set_band_db(&mut self, band_idx: usize, gain_db: f32) -> Result<f32, ValidationError> {
        if band_idx >= self.bands_db.len() {
            return Err(ValidationError::InvalidEqBandIndex);
        }
        if !gain_db.is_finite() {
            return Err(ValidationError::InvalidEqGain);
        }
        let clamped = gain_db.clamp(AUDIO_EQ_MIN_DB, AUDIO_EQ_MAX_DB);
        if self.bands_db[band_idx].to_bits() != clamped.to_bits() {
            self.bands_db[band_idx] = clamped;
            if self.active_preset != "custom" {
                "custom".clone_into(&mut self.active_preset);
            }
        }
        Ok(clamped)
    }

    /// Applies a built-in preset curve and updates `active_preset`.
    pub fn apply_builtin_preset(&mut self, preset: AudioEqPreset) {
        self.bands_db = preset.bands_db();
        preset.id().clone_into(&mut self.active_preset);
    }

    /// Resets all 10 bands to `0.0 dB` (`Flat` preset).
    pub fn reset_to_flat(&mut self) {
        self.apply_builtin_preset(AudioEqPreset::Flat);
    }

    /// Saves the current 10-band curve as a named user profile (updating in place if it already
    /// exists) and selects it as `active_preset`.
    ///
    /// # Errors
    /// Returns [`ValidationError::EmptyEqProfileName`] if `name` is blank, or
    /// [`ValidationError::InvalidEqGain`] if any current band gain is non-finite.
    pub fn save_profile(&mut self, name: &str) -> Result<(), ValidationError> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err(ValidationError::EmptyEqProfileName);
        }
        self.validate()?;
        if let Some(existing) = self.profiles.iter_mut().find(|p| p.name == trimmed) {
            existing.bands_db = self.bands_db;
        } else {
            self.profiles.push(AudioEqProfile {
                name: trimmed.to_owned(),
                bands_db: self.bands_db,
            });
        }
        trimmed.clone_into(&mut self.active_preset);
        Ok(())
    }

    /// Loads a named user profile into the 10 bands and selects it as `active_preset`.
    ///
    /// # Errors
    /// Returns [`ValidationError::EqProfileNotFound`] if no profile matches `name`.
    pub fn load_profile(&mut self, name: &str) -> Result<(), ValidationError> {
        let trimmed = name.trim();
        let Some(profile) = self.profiles.iter().find(|p| p.name == trimmed) else {
            return Err(ValidationError::EqProfileNotFound);
        };
        for (dst, &src) in self.bands_db.iter_mut().zip(&profile.bands_db) {
            *dst = if src.is_finite() {
                src.clamp(AUDIO_EQ_MIN_DB, AUDIO_EQ_MAX_DB)
            } else {
                0.0
            };
        }
        trimmed.clone_into(&mut self.active_preset);
        Ok(())
    }

    /// Deletes a user profile by name. Returns `true` if a profile was removed.
    pub fn delete_profile(&mut self, name: &str) -> bool {
        let trimmed = name.trim();
        let before = self.profiles.len();
        self.profiles.retain(|p| p.name != trimmed);
        let removed = self.profiles.len() != before;
        if removed && self.active_preset == trimmed {
            "custom".clone_into(&mut self.active_preset);
        }
        removed
    }

    /// Computes automatic headroom compensation in dB to prevent clipping (`<= 0.0`).
    /// Returns `0.0` when the equalizer is disabled or when no band has positive gain.
    #[inline]
    #[must_use]
    pub fn headroom_db(&self) -> f32 {
        if !self.enabled {
            return 0.0;
        }
        let mut max_boost = 0.0_f32;
        for &db in &self.bands_db {
            if db.is_finite() && db > max_boost {
                max_boost = db;
            }
        }
        if max_boost > 0.0 { -max_boost } else { 0.0 }
    }

    /// Validates all 10 band gains are finite and within `[-12.0, +12.0]` dB (0 allocations).
    ///
    /// # Errors
    /// Returns [`ValidationError::InvalidEqGain`] if any band is non-finite or out of range.
    #[inline]
    pub fn validate(&self) -> Result<(), ValidationError> {
        for &db in &self.bands_db {
            if !db.is_finite() || !(AUDIO_EQ_MIN_DB..=AUDIO_EQ_MAX_DB).contains(&db) {
                return Err(ValidationError::InvalidEqGain);
            }
        }
        Ok(())
    }

    /// Renames an existing user profile from `old_name` to `new_name`, updating `active_preset`
    /// if the renamed profile was active.
    ///
    /// # Errors
    /// Returns [`ValidationError::EmptyEqProfileName`] if `new_name` is blank,
    /// [`ValidationError::EqProfileNotFound`] if `old_name` does not exist, or
    /// [`ValidationError::DuplicateEqProfileName`] if another profile already has `new_name`.
    pub fn rename_profile(
        &mut self,
        old_name: &str,
        new_name: &str,
    ) -> Result<(), ValidationError> {
        let old_trimmed = old_name.trim();
        let new_trimmed = new_name.trim();
        if new_trimmed.is_empty() {
            return Err(ValidationError::EmptyEqProfileName);
        }
        let Some(idx) = self.profiles.iter().position(|p| p.name == old_trimmed) else {
            return Err(ValidationError::EqProfileNotFound);
        };
        if new_trimmed != old_trimmed
            && self
                .profiles
                .iter()
                .enumerate()
                .any(|(i, p)| i != idx && p.name == new_trimmed)
        {
            return Err(ValidationError::DuplicateEqProfileName);
        }
        new_trimmed.clone_into(&mut self.profiles[idx].name);
        if self.active_preset == old_trimmed {
            new_trimmed.clone_into(&mut self.active_preset);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_frequencies_match_spec() {
        let eq = AudioEqDialog::default();
        assert!(!eq.enabled);
        assert_eq!(eq.active_preset, "flat");
        assert_eq!(eq.bands_db, [0.0; 10]);
        assert_eq!(eq.profiles.len(), 0);
        assert_eq!(
            *AudioEqDialog::frequencies_hz(),
            [31, 62, 125, 250, 500, 1000, 2000, 4000, 8000, 16000]
        );
        assert!(eq.validate().is_ok());
        assert!((eq.headroom_db() - 0.0).abs() < f32::EPSILON);
    }

    #[test]
    fn band_clamping_validation_and_headroom() {
        let mut eq = AudioEqDialog::default();
        assert_eq!(eq.set_band_db(0, 20.0), Ok(12.0));
        assert_eq!(eq.set_band_db(9, -18.5), Ok(-12.0));
        assert_eq!(eq.active_preset, "custom");
        assert_eq!(
            eq.set_band_db(10, 0.0),
            Err(ValidationError::InvalidEqBandIndex)
        );
        assert_eq!(
            eq.set_band_db(2, f32::NAN),
            Err(ValidationError::InvalidEqGain)
        );

        // Disabled -> headroom is 0.0 dB.
        assert!((eq.headroom_db() - 0.0).abs() < f32::EPSILON);
        // Enabled -> headroom compensates max positive boost (-12.0 dB).
        eq.set_enabled(true);
        assert!((eq.headroom_db() - (-12.0)).abs() < f32::EPSILON);

        // All negative/zero bands -> headroom is 0.0 dB.
        eq.reset_to_flat();
        assert_eq!(eq.set_band_db(1, -3.5), Ok(-3.5));
        assert!((eq.headroom_db() - 0.0).abs() < f32::EPSILON);
    }

    #[test]
    fn builtin_presets_and_reset_to_flat() {
        let mut eq = AudioEqDialog::default();
        eq.set_enabled(true);

        for preset in AudioEqPreset::ALL {
            eq.apply_builtin_preset(preset);
            assert_eq!(eq.active_preset, preset.id());
            assert_eq!(AudioEqPreset::from_id(preset.id()), Some(preset));
            assert!(eq.validate().is_ok());
            assert_ne!(preset.ftl_key(), "");
            assert_ne!(preset.desc_ftl_key(), "");
            assert_ne!(preset.category().ftl_key(), "");
        }
        assert_eq!(AudioEqPreset::ALL.len(), 12);
        assert_eq!(
            AudioEqPreset::from_id("action_dramatic"),
            Some(AudioEqPreset::ThxCinema)
        );
        assert_eq!(
            AudioEqPreset::from_id("drama_romance"),
            Some(AudioEqPreset::HiFiWarmth)
        );
        assert_eq!(
            AudioEqPreset::from_id("chill_soft"),
            Some(AudioEqPreset::DeEsser)
        );

        eq.apply_builtin_preset(AudioEqPreset::DialogueClarity);
        assert!((eq.headroom_db() - (-3.5)).abs() < f32::EPSILON);

        eq.reset_to_flat();
        assert_eq!(eq.active_preset, "flat");
        assert_eq!(eq.bands_db, [0.0; 10]);
        assert!((eq.headroom_db() - 0.0).abs() < f32::EPSILON);
    }

    #[test]
    fn save_load_overwrite_and_delete_user_profiles() {
        let mut eq = AudioEqDialog::default();
        assert_eq!(
            eq.save_profile("   "),
            Err(ValidationError::EmptyEqProfileName)
        );
        assert_eq!(
            eq.load_profile("missing"),
            Err(ValidationError::EqProfileNotFound)
        );

        eq.apply_builtin_preset(AudioEqPreset::ThxCinema);
        eq.set_band_db(5, 6.0).expect("set band");
        eq.save_profile("  Anime Night  ").expect("save");
        assert_eq!(eq.active_preset, "Anime Night");
        assert_eq!(eq.profiles.len(), 1);

        // Overwrite existing profile name.
        eq.set_band_db(5, 3.0).expect("update band");
        eq.save_profile("Anime Night").expect("overwrite");
        assert_eq!(eq.profiles.len(), 1);
        assert!((eq.profiles[0].bands_db[5] - 3.0).abs() < f32::EPSILON);

        // Reset, then reload profile.
        eq.reset_to_flat();
        assert!((eq.bands_db[5] - 0.0).abs() < f32::EPSILON);
        eq.load_profile("Anime Night").expect("load");
        assert_eq!(eq.active_preset, "Anime Night");
        assert!((eq.bands_db[5] - 3.0).abs() < f32::EPSILON);

        // Delete active profile falls back to "custom".
        assert!(eq.delete_profile("Anime Night"));
        assert!(!eq.delete_profile("Anime Night"));
        assert_eq!(eq.profiles.len(), 0);
        assert_eq!(eq.active_preset, "custom");
    }

    #[test]
    fn rename_user_profile_validates_and_updates_active() {
        let mut eq = AudioEqDialog::default();
        eq.save_profile("One").expect("save One");
        eq.save_profile("Two").expect("save Two");

        assert_eq!(
            eq.rename_profile("Two", "   "),
            Err(ValidationError::EmptyEqProfileName)
        );
        assert_eq!(
            eq.rename_profile("Missing", "Three"),
            Err(ValidationError::EqProfileNotFound)
        );
        assert_eq!(
            eq.rename_profile("Two", "One"),
            Err(ValidationError::DuplicateEqProfileName)
        );

        eq.rename_profile("Two", "  Late Night  ").expect("rename");
        assert_eq!(eq.active_preset, "Late Night");
        assert!(eq.profiles.iter().any(|p| p.name == "Late Night"));
        assert!(!eq.profiles.iter().any(|p| p.name == "Two"));
    }
}
