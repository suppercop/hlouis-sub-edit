//! Shared control bridge for playback speed, 10-band graphic EQ, volume, and Windows spatial
//! audio between the app shell (`crates/app`) and the active [`crate::NativeAudio`] /
//! [`audio_out::AudioOutput`] stream.

use audio_eq::BAND_COUNT;
use playback::{DEFAULT_PLAYBACK_SPEED, snap_playback_speed};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Once, PoisonError};

static STARTUP_D3D11_PREWARM: Once = Once::new();

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct EqSnapshot {
    pub enabled: bool,
    pub bands_db: [f32; BAND_COUNT],
}

impl Default for EqSnapshot {
    fn default() -> Self {
        Self {
            enabled: false,
            bands_db: [0.0; BAND_COUNT],
        }
    }
}

struct Inner {
    speed_bits: AtomicU64,
    volume_bits: AtomicU32,
    eq_version: AtomicU64,
    eq: Mutex<EqSnapshot>,
    spatial_audio: AtomicBool,
}

/// Thread-safe handle shared between [`crate::NativeFactory`], [`crate::NativeAudio`], and the
/// application shell so live changes to playback speed, equalizer settings, volume, and spatial
/// audio preference take effect on the WASAPI output stream.
#[derive(Clone)]
pub struct NativeAudioControl {
    inner: Arc<Inner>,
}

impl Default for NativeAudioControl {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for NativeAudioControl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NativeAudioControl")
            .field("speed", &self.playback_speed())
            .field("volume", &self.volume())
            .field("spatial_audio", &self.spatial_audio())
            .finish_non_exhaustive()
    }
}

impl NativeAudioControl {
    /// Creates a control handle initialized to `1.0x` speed, unity volume, EQ off, and spatial
    /// audio enabled.
    #[must_use]
    pub fn new() -> Self {
        STARTUP_D3D11_PREWARM.call_once(|| {
            let _ = std::thread::Builder::new()
                .name("hlouis-startup-d3d11-prewarm".to_owned())
                .spawn(media::BestSourceProvider::prewarm_d3d11);
        });
        Self {
            inner: Arc::new(Inner {
                speed_bits: AtomicU64::new(DEFAULT_PLAYBACK_SPEED.to_bits()),
                volume_bits: AtomicU32::new(1.0f32.to_bits()),
                eq_version: AtomicU64::new(0),
                eq: Mutex::new(EqSnapshot::default()),
                spatial_audio: AtomicBool::new(true),
            }),
        }
    }

    /// Sets the target playback speed multiplier (snapped to `0.5..=2.0`).
    pub fn set_playback_speed(&self, speed: f64) {
        let snapped = snap_playback_speed(speed);
        self.inner
            .speed_bits
            .store(snapped.to_bits(), Ordering::Relaxed);
    }

    /// Current snapped playback speed multiplier.
    #[must_use]
    pub fn playback_speed(&self) -> f64 {
        f64::from_bits(self.inner.speed_bits.load(Ordering::Relaxed))
    }

    /// Sets linear playback volume (`0.0..=4.0`).
    pub fn set_volume(&self, volume: f32) {
        let clamped = if volume.is_finite() {
            volume.clamp(0.0, 4.0)
        } else {
            1.0
        };
        self.inner
            .volume_bits
            .store(clamped.to_bits(), Ordering::Relaxed);
    }

    /// Current linear playback volume.
    #[must_use]
    pub fn volume(&self) -> f32 {
        f32::from_bits(self.inner.volume_bits.load(Ordering::Relaxed))
    }

    /// Enables or disables Windows Spatial Audio (`ISpatialAudioClient`) for newly opened
    /// surround streams (default: `true`).
    pub fn set_spatial_audio(&self, enabled: bool) {
        self.inner.spatial_audio.store(enabled, Ordering::Relaxed);
    }

    /// Whether Windows Spatial Audio is enabled for surround playback.
    #[must_use]
    pub fn spatial_audio(&self) -> bool {
        self.inner.spatial_audio.load(Ordering::Relaxed)
    }

    /// Updates the 10-band graphic EQ state (only bumps the version when changed).
    pub fn set_eq(&self, enabled: bool, bands_db: [f32; BAND_COUNT]) {
        let clean = bands_db.map(|g| if g.is_finite() { g } else { 0.0 });
        let next = EqSnapshot {
            enabled,
            bands_db: clean,
        };
        let mut guard = self.inner.eq.lock().unwrap_or_else(PoisonError::into_inner);
        if *guard != next {
            *guard = next;
            self.inner.eq_version.fetch_add(1, Ordering::Release);
        }
    }

    pub(crate) fn eq_version(&self) -> u64 {
        self.inner.eq_version.load(Ordering::Acquire)
    }

    pub(crate) fn eq_snapshot(&self) -> EqSnapshot {
        *self.inner.eq.lock().unwrap_or_else(PoisonError::into_inner)
    }
}
