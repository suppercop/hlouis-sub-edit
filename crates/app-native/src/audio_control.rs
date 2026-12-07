//! Shared control bridge for playback speed, 10-band graphic EQ, volume, and Windows spatial
//! audio between the app shell (`crates/app`) and the active [`crate::NativeAudio`] /
//! [`audio_out::AudioOutput`] stream.

use audio_eq::BAND_COUNT;
use audio_out::SpatialMode;
use playback::{DEFAULT_PLAYBACK_SPEED, snap_playback_speed};
use std::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Once, PoisonError};
use std::time::{Duration, Instant};

static STARTUP_D3D11_PREWARM: Once = Once::new();

#[inline]
#[must_use]
pub(crate) fn frames_for_ms_u64(ms: u64, sample_rate: u32) -> u64 {
    (ms.saturating_mul(u64::from(sample_rate))
        .saturating_add(500))
        / 1_000
}

#[derive(Clone)]
pub(crate) enum FastTrigger {
    Output(audio_out::PlaybackTrigger),
    #[cfg(test)]
    Spy(Arc<Mutex<Vec<(u64, u64)>>>),
}

impl FastTrigger {
    fn play(&self, start: u64, end: u64) {
        match self {
            Self::Output(trigger) => trigger.play(start, end),
            #[cfg(test)]
            Self::Spy(calls) => calls
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push((start, end)),
        }
    }
}

#[derive(Clone)]
pub(crate) struct FastPlayTarget {
    pub owner_id: u64,
    pub trigger: FastTrigger,
    pub cache: Arc<audio_cache::AudioCache<i16>>,
    pub sample_rate: u32,
    pub total_frames: u64,
    pub fully_decoded: bool,
}

#[derive(Debug, Clone, Copy)]
struct RecentFastPlay {
    start_frame: u64,
    end_frame: u64,
    at: Instant,
}

#[derive(Default)]
struct FastPlayState {
    target: Option<FastPlayTarget>,
    recent: Option<RecentFastPlay>,
}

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
    spatial_mode: AtomicU8,
    spatial_version: AtomicU64,
    fast_play: Mutex<FastPlayState>,
    next_owner_id: AtomicU64,
}

/// Converts a persisted [`settings::SpatialSoundMode`] setting to the [`audio_out::SpatialMode`]
/// engine mode (`Auto -> Auto`, `System -> System`, `HLouis -> HLouis`, `Off -> Off`).
#[inline]
#[must_use]
pub const fn spatial_mode_to_audio_out(mode: settings::SpatialSoundMode) -> SpatialMode {
    match mode {
        settings::SpatialSoundMode::Auto => SpatialMode::Auto,
        settings::SpatialSoundMode::System => SpatialMode::System,
        settings::SpatialSoundMode::HLouis => SpatialMode::HLouis,
        settings::SpatialSoundMode::Off => SpatialMode::Off,
    }
}

/// Shared control bridge for playback speed, 10-band graphic EQ, volume, and spatial
/// audio between the app shell (`crates/app`) and the active [`crate::NativeAudio`] /
/// [`audio_out::AudioOutput`] stream.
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
            .field("spatial_mode", &self.spatial_mode())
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
                spatial_mode: AtomicU8::new(SpatialMode::Auto.as_u8()),
                spatial_version: AtomicU64::new(0),
                fast_play: Mutex::new(FastPlayState::default()),
                next_owner_id: AtomicU64::new(1),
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

    /// Sets the active spatial audio rendering mode (`Auto`, `System`, `HLouis`, or `Off`),
    /// incrementing `spatial_version` only when the mode changes so live hot-swap skips no-op writes.
    pub fn set_spatial_mode(&self, mode: SpatialMode) {
        let next = mode.as_u8();
        let prev = self.inner.spatial_mode.swap(next, Ordering::AcqRel);
        if prev != next {
            self.inner.spatial_version.fetch_add(1, Ordering::Release);
        }
    }

    /// Current spatial audio rendering engine mode.
    #[must_use]
    pub fn spatial_mode(&self) -> SpatialMode {
        SpatialMode::from_u8(self.inner.spatial_mode.load(Ordering::Acquire))
    }

    pub(crate) fn spatial_version(&self) -> u64 {
        self.inner.spatial_version.load(Ordering::Acquire)
    }

    /// Legacy toggle mapping `true -> SpatialMode::Auto` and `false -> SpatialMode::Off`.
    pub fn set_spatial_audio(&self, enabled: bool) {
        self.set_spatial_mode(if enabled {
            SpatialMode::Auto
        } else {
            SpatialMode::Off
        });
    }

    /// Whether spatial audio rendering is active (`spatial_mode() != SpatialMode::Off`).
    #[must_use]
    pub fn spatial_audio(&self) -> bool {
        !matches!(self.spatial_mode(), SpatialMode::Off)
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

    pub(crate) fn alloc_fast_play_owner(&self) -> u64 {
        self.inner.next_owner_id.fetch_add(1, Ordering::Relaxed)
    }

    pub(crate) fn set_fast_play_target(&self, target: FastPlayTarget) {
        let mut guard = self
            .inner
            .fast_play
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let owner_changed = guard
            .target
            .as_ref()
            .is_some_and(|prev| prev.owner_id != target.owner_id);
        if owner_changed {
            guard.recent = None;
        }
        guard.target = Some(target);
    }

    pub(crate) fn clear_fast_play_target(&self, owner_id: u64) {
        let mut guard = self
            .inner
            .fast_play
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if guard
            .target
            .as_ref()
            .is_some_and(|cur| cur.owner_id == owner_id)
        {
            guard.target = None;
            guard.recent = None;
        }
    }

    pub(crate) fn clear_recent_fast_play(&self) {
        let mut guard = self
            .inner
            .fast_play
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        guard.recent = None;
    }

    /// Triggers lock-free playback from Win32 `WM_LBUTTONDOWN` when audio output is ready,
    /// speed is `1.0x`, `start_ms < end_ms`, and the start frame is already cached.
    #[must_use]
    pub fn try_fast_play_ms(&self, start_ms: u64, end_ms: u64) -> bool {
        if start_ms >= end_ms
            || (self.playback_speed() - DEFAULT_PLAYBACK_SPEED).abs() > f64::EPSILON
        {
            return false;
        }
        let Ok(mut guard) = self.inner.fast_play.try_lock() else {
            return false;
        };
        let Some(target) = guard.target.as_ref() else {
            return false;
        };
        if target.sample_rate == 0 {
            return false;
        }
        let total_frames = target.total_frames.max(target.cache.total_frames());
        if total_frames == 0 {
            return false;
        }
        let s = frames_for_ms_u64(start_ms, target.sample_rate);
        if s >= total_frames {
            return false;
        }
        let raw_e = frames_for_ms_u64(end_ms, target.sample_rate).max(s + 1);
        let e = if target.fully_decoded {
            raw_e.min(total_frames)
        } else {
            raw_e
        };
        if s >= e {
            return false;
        }
        let probe_end = e
            .min(total_frames)
            .min(s.saturating_add(audio_peaks::QUARTER_BLOCK_FRAMES as u64));
        let probe_len = usize::try_from(probe_end.saturating_sub(s))
            .unwrap_or(1)
            .max(1);
        let cached = target.fully_decoded
            || probe_end <= target.cache.sequential_frontier()
            || target.cache.try_has_range(s, probe_len);
        if !cached {
            return false;
        }
        target.trigger.play(s, e);
        guard.recent = Some(RecentFastPlay {
            start_frame: s,
            end_frame: e,
            at: Instant::now(),
        });
        true
    }

    /// Consumes a matching recent fast-play event so `NativeAudio::play` avoids restarting the
    /// stream when the forwarded Win32 click reaches egui a few milliseconds later.
    pub(crate) fn take_recent_fast_play(
        &self,
        start_frame: u64,
        end_frame: u64,
        window: Duration,
    ) -> bool {
        let mut guard = self
            .inner
            .fast_play
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let Some(recent) = guard.recent.take() else {
            return false;
        };
        recent.start_frame == start_frame
            && recent.end_frame == end_frame
            && recent.at.elapsed() <= window
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use audio_cache::{AudioCache, AudioCacheConfig};

    #[test]
    fn fast_play_checks_bounds_cache_readiness_speed_and_dedups_recent_click() {
        const SR: u32 = 48_000;
        const BLOCK: usize = audio_peaks::QUARTER_BLOCK_FRAMES;
        let total = (BLOCK * 3) as u64;
        let mut cfg = AudioCacheConfig::new(SR, 2, total, 4 * 1024 * 1024);
        cfg.block_frames = BLOCK;
        let cache = Arc::new(AudioCache::<i16>::new(cfg).expect("cache"));
        cache
            .put_block(0, vec![0i16; BLOCK * 2].into_boxed_slice())
            .expect("block 0");

        let ctrl = NativeAudioControl::new();
        // No armed target yet.
        assert!(!ctrl.try_fast_play_ms(0, 500));

        let spy = Arc::new(Mutex::new(Vec::new()));
        let owner1 = ctrl.alloc_fast_play_owner();
        ctrl.set_fast_play_target(FastPlayTarget {
            owner_id: owner1,
            trigger: FastTrigger::Spy(Arc::clone(&spy)),
            cache: Arc::clone(&cache),
            sample_rate: SR,
            total_frames: total,
            fully_decoded: false,
        });

        // Empty/inverted range or out-of-bounds start rejected.
        assert!(!ctrl.try_fast_play_ms(500, 500));
        assert!(!ctrl.try_fast_play_ms(800, 400));
        assert!(!ctrl.try_fast_play_ms(2_000, 2_500));

        // Uncached block (block 1 = 341..682 ms while only block 0 cached) rejected so PriorityDecode handles it.
        assert!(!ctrl.try_fast_play_ms(450, 650));

        // Cross-block range starting inside cached block 0 (300 ms) and extending into uncached block 1 (450 ms)
        // must also be rejected rather than triggering fast-play into a cache gap.
        assert!(!ctrl.try_fast_play_ms(300, 450));

        // Non-1.0x speed disabled for fast-play.
        ctrl.set_playback_speed(1.5);
        assert!(!ctrl.try_fast_play_ms(100, 300));
        ctrl.set_playback_speed(1.0);

        // Cached range (inside block 0) succeeds and arms dedup window.
        assert!(ctrl.try_fast_play_ms(100, 300));
        let s = frames_for_ms_u64(100, SR);
        let e = frames_for_ms_u64(300, SR);
        assert_eq!(
            *spy.lock().unwrap_or_else(PoisonError::into_inner),
            vec![(s, e)]
        );
        assert!(ctrl.take_recent_fast_play(s, e, Duration::from_millis(60)));
        // Consumed once; second check does not swallow repeat triggers.
        assert!(!ctrl.take_recent_fast_play(s, e, Duration::from_millis(60)));

        // Non-blocking behavior if fast_play mutex is held elsewhere.
        let held = ctrl
            .inner
            .fast_play
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        assert!(!ctrl.try_fast_play_ms(100, 300));
        drop(held);

        // Newer owner is never cleared by stale owner's Drop.
        let owner2 = ctrl.alloc_fast_play_owner();
        assert_ne!(owner1, owner2);
        ctrl.set_fast_play_target(FastPlayTarget {
            owner_id: owner2,
            trigger: FastTrigger::Spy(Arc::clone(&spy)),
            cache,
            sample_rate: SR,
            total_frames: total,
            fully_decoded: true,
        });
        ctrl.clear_fast_play_target(owner1);
        assert!(ctrl.try_fast_play_ms(450, 650));
        ctrl.clear_fast_play_target(owner2);
        assert!(!ctrl.try_fast_play_ms(100, 300));
    }

    #[test]
    fn spatial_mode_updates_bump_version_only_on_change_and_preserve_legacy_bool() {
        let ctrl = NativeAudioControl::new();
        assert_eq!(ctrl.spatial_mode(), SpatialMode::Auto);
        assert!(ctrl.spatial_audio());
        assert_eq!(ctrl.spatial_version(), 0);

        // No-op store keeps version unchanged.
        ctrl.set_spatial_mode(SpatialMode::Auto);
        assert_eq!(ctrl.spatial_version(), 0);

        ctrl.set_spatial_mode(SpatialMode::HLouis);
        assert_eq!(ctrl.spatial_mode(), SpatialMode::HLouis);
        assert!(ctrl.spatial_audio());
        assert_eq!(ctrl.spatial_version(), 1);

        // Idempotent repeat stays at version 1.
        ctrl.set_spatial_mode(SpatialMode::HLouis);
        assert_eq!(ctrl.spatial_version(), 1);

        ctrl.set_spatial_audio(false);
        assert_eq!(ctrl.spatial_mode(), SpatialMode::Off);
        assert!(!ctrl.spatial_audio());
        assert_eq!(ctrl.spatial_version(), 2);

        ctrl.set_spatial_audio(true);
        assert_eq!(ctrl.spatial_mode(), SpatialMode::Auto);
        assert!(ctrl.spatial_audio());
        assert_eq!(ctrl.spatial_version(), 3);
    }
}
