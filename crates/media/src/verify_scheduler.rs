//! Pure-Rust scheduling policy, 1-byte helper pipe protocol, and thread-count sizing
//! for isolated background video verification.
//!
//! Win32 priority / `EcoQoS` transitions live on the Windows side and consume
//! [`VerifyMode`] emitted by [`VerifyScheduler::evaluate`].

#![forbid(unsafe_code)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

struct WakeHook {
    queued: Arc<AtomicBool>,
    signal: Arc<dyn Fn() + Send + Sync>,
}

impl std::fmt::Debug for WakeHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WakeHook")
            .field("queued", &self.queued.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl WakeHook {
    fn claim(&self) -> Option<Arc<dyn Fn() + Send + Sync>> {
        (!self.queued.swap(true, Ordering::AcqRel)).then(|| Arc::clone(&self.signal))
    }
}

#[derive(Debug, Default)]
struct ActivityState {
    latest: Option<Instant>,
    playing: bool,
    playback_marker: Option<std::os::windows::io::OwnedHandle>,
    wake: Option<WakeHook>,
}

/// Foreground signals shared with the verification monitor.
#[derive(Default)]
pub struct VerifyActivity {
    state: Mutex<ActivityState>,
    scene_tap: Arc<crate::scene_feed::SceneTap>,
}

impl std::fmt::Debug for VerifyActivity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VerifyActivity")
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

impl VerifyActivity {
    pub fn note(&self) {
        let now = Instant::now();
        let wake = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.latest = Some(now);
            state.wake.as_ref().and_then(WakeHook::claim)
        };
        if let Some(signal) = wake {
            signal();
        }
    }

    /// Returns the shared [`crate::SceneTap`] associated with this verifier activity handle.
    #[must_use]
    pub fn scene_tap(&self) -> &Arc<crate::scene_feed::SceneTap> {
        &self.scene_tap
    }

    pub fn set_playing(&self, playing: bool) {
        let wake = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if state.playing == playing {
                return;
            }
            state.playing = playing;
            if playing {
                match crate::ffi::win::open_playback_marker() {
                    Ok(marker) => state.playback_marker = Some(marker),
                    Err(err) => eprintln!("cannot coordinate verifier with editor playback: {err}"),
                }
            } else {
                state.playback_marker = None;
            }
            state.wake.as_ref().and_then(WakeHook::claim)
        };
        if let Some(signal) = wake {
            signal();
        }
    }

    pub(crate) fn install_wake_hook(
        &self,
        queued: Arc<AtomicBool>,
        signal: Arc<dyn Fn() + Send + Sync>,
    ) {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .wake = Some(WakeHook { queued, signal });
    }

    pub(crate) fn clear_wake_hook(&self) {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .wake = None;
    }

    pub(crate) fn other_editors_playing(&self) -> bool {
        // Keep our playback marker stable during the session query.
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        !state.playing && crate::ffi::win::any_editor_playing()
    }

    pub(crate) fn snapshot(&self) -> (Option<Instant>, bool) {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        (state.latest, state.playing)
    }
}

/// System power source reported by the host platform.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PowerSource {
    /// Connected to AC power: idle boost is permitted.
    #[default]
    Ac,
    /// Running on battery: stay in [`VerifyMode::Active`] (eco) even when idle.
    Battery,
}

/// Operating mode of the background verification helper process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VerifyMode {
    /// Foreground user activity or battery power: eco / background priority.
    #[default]
    Active,
    /// User idle on AC power: full-speed verification across P+E cores.
    Idle,
    /// Explicitly paused (e.g. during heavy 4K playback or user pause).
    Paused,
}

impl VerifyMode {
    /// Encodes this mode as a single ASCII byte for the helper's `stdin` pipe.
    #[must_use]
    pub const fn to_wire_byte(self) -> u8 {
        match self {
            Self::Active => b'A',
            Self::Idle => b'I',
            Self::Paused => b'P',
        }
    }

    /// Decodes a single mode byte received on the helper's `stdin` pipe.
    #[must_use]
    pub const fn from_wire_byte(byte: u8) -> Option<Self> {
        match byte {
            b'A' => Some(Self::Active),
            b'I' => Some(Self::Idle),
            b'P' => Some(Self::Paused),
            _ => None,
        }
    }
}

/// Coarse codec family used for decoder thread-count sizing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VideoCodecClass {
    H264,
    Hevc,
    Av1,
    Vp9,
    #[default]
    Other,
}

impl VideoCodecClass {
    /// Classifies an `FFmpeg` codec name (case-insensitive).
    #[must_use]
    pub fn from_codec_name(name: &str) -> Self {
        if name.eq_ignore_ascii_case("h264") || name.eq_ignore_ascii_case("avc") {
            Self::H264
        } else if name.eq_ignore_ascii_case("hevc") || name.eq_ignore_ascii_case("h265") {
            Self::Hevc
        } else if name.eq_ignore_ascii_case("av1") || name.eq_ignore_ascii_case("libdav1d") {
            Self::Av1
        } else if name.eq_ignore_ascii_case("vp9") {
            Self::Vp9
        } else {
            Self::Other
        }
    }
}

/// Computes the idle-optimal `FFmpeg` decoder thread count for a video stream.
///
/// `FFmpeg`'s `AVCodecContext::thread_count` is fixed at open time, so the helper opens
/// with this count and relies on `EcoQoS` / priority throttling when [`VerifyMode::Active`].
#[must_use]
pub fn recommended_verify_threads(
    width: u32,
    height: u32,
    codec: VideoCodecClass,
    logical_cpus: usize,
) -> i32 {
    let logical = i32::try_from(logical_cpus.clamp(1, 64)).unwrap_or(1);
    let pixels = u64::from(width).saturating_mul(u64::from(height));
    let cap = if pixels > 1_920 * 1_080 {
        12
    } else if matches!(codec, VideoCodecClass::H264) {
        6
    } else {
        8
    };
    logical.min(cap).max(1)
}

/// Tuning parameters for [`VerifyScheduler`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VerifySchedulerConfig {
    /// Quiet period (no input and not playing) required before entering [`VerifyMode::Idle`].
    pub idle_after: Duration,
    /// Extra quiet hysteresis after leaving `Idle` before re-entering `Idle`.
    pub reboost_hysteresis: Duration,
}

impl Default for VerifySchedulerConfig {
    fn default() -> Self {
        Self {
            idle_after: Duration::from_millis(2_500),
            reboost_hysteresis: Duration::from_millis(1_500),
        }
    }
}

/// Deterministic `Active` / `Idle` / `Paused` state machine for background verification.
#[derive(Debug, Clone)]
pub struct VerifyScheduler {
    config: VerifySchedulerConfig,
    mode: VerifyMode,
    power: PowerSource,
    playing: bool,
    paused: bool,
    last_activity_ns: Option<u64>,
    last_demotion_ns: Option<u64>,
}

impl VerifyScheduler {
    /// Creates a new scheduler starting in [`VerifyMode::Active`].
    #[must_use]
    pub fn new(config: VerifySchedulerConfig) -> Self {
        Self {
            config,
            mode: VerifyMode::Active,
            power: PowerSource::Ac,
            playing: false,
            paused: false,
            last_activity_ns: None,
            last_demotion_ns: None,
        }
    }

    /// Current operating mode.
    #[must_use]
    pub const fn mode(&self) -> VerifyMode {
        self.mode
    }

    /// Current power source.
    #[must_use]
    pub const fn power_source(&self) -> PowerSource {
        self.power
    }

    /// Records foreground user input (pointer, key, text, wheel, scrub) at `now_ns`.
    pub fn note_activity(&mut self, now_ns: u64) {
        self.last_activity_ns = Some(now_ns);
    }

    /// Updates playback state. Stopping playback starts a fresh idle countdown from `now_ns`.
    pub fn set_playing(&mut self, playing: bool, now_ns: u64) {
        if self.playing != playing {
            self.playing = playing;
            if !playing {
                self.last_activity_ns = Some(now_ns);
            }
        }
    }

    /// Updates host AC/battery power state.
    pub fn set_power_source(&mut self, power: PowerSource) {
        self.power = power;
    }

    /// Requests or clears an explicit pause of the verification helper.
    pub fn set_paused(&mut self, paused: bool) {
        self.paused = paused;
    }

    /// Evaluates the target mode at monotonic timestamp `now_ns`.
    ///
    /// Returns `Some(new_mode)` only when the mode changed (caller should write
    /// `new_mode.to_wire_byte()` to the helper's `stdin` pipe).
    pub fn evaluate(&mut self, now_ns: u64) -> Option<VerifyMode> {
        let last_activity = *self.last_activity_ns.get_or_insert(now_ns);
        let target = if self.paused {
            VerifyMode::Paused
        } else if self.playing || self.power == PowerSource::Battery {
            VerifyMode::Active
        } else {
            let idle_ns = duration_to_ns(self.config.idle_after);
            let hyst_ns = duration_to_ns(self.config.reboost_hysteresis);
            let quiet_since_activity = now_ns.saturating_sub(last_activity) >= idle_ns;
            let past_hysteresis = self
                .last_demotion_ns
                .is_none_or(|t| now_ns.saturating_sub(t) >= idle_ns.saturating_add(hyst_ns));
            if quiet_since_activity && past_hysteresis {
                VerifyMode::Idle
            } else {
                VerifyMode::Active
            }
        };

        if target == self.mode {
            return None;
        }
        if self.mode == VerifyMode::Idle {
            self.last_demotion_ns = Some(now_ns);
        }
        self.mode = target;
        Some(target)
    }
}

impl Default for VerifyScheduler {
    fn default() -> Self {
        Self::new(VerifySchedulerConfig::default())
    }
}

fn duration_to_ns(d: Duration) -> u64 {
    u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: u64 = 1_000_000;

    #[test]
    fn wire_byte_round_trip_and_invalid_rejected() {
        for mode in [VerifyMode::Active, VerifyMode::Idle, VerifyMode::Paused] {
            let b = mode.to_wire_byte();
            assert_eq!(VerifyMode::from_wire_byte(b), Some(mode));
        }
        assert_eq!(VerifyMode::from_wire_byte(0), None);
        assert_eq!(VerifyMode::from_wire_byte(1), None);
        assert_eq!(VerifyMode::from_wire_byte(b'X'), None);
    }

    #[test]
    fn enters_idle_after_2500ms_on_ac_and_demotes_immediately_with_hysteresis() {
        let mut s = VerifyScheduler::default();
        s.note_activity(1_000 * MS);
        assert_eq!(s.evaluate(1_000 * MS), None);
        assert_eq!(s.mode(), VerifyMode::Active);

        // 2,499 ms later: still Active.
        assert_eq!(s.evaluate(3_499 * MS), None);
        assert_eq!(s.mode(), VerifyMode::Active);

        // 2,500 ms later: boosts to Idle.
        assert_eq!(s.evaluate(3_500 * MS), Some(VerifyMode::Idle));
        assert_eq!(s.evaluate(3_600 * MS), None);

        // User types: drops to Active immediately.
        s.note_activity(4_000 * MS);
        assert_eq!(s.evaluate(4_000 * MS), Some(VerifyMode::Active));

        // 2,500 ms after demotion is still inside idle_after + reboost_hysteresis (4,000 ms).
        assert_eq!(s.evaluate(6_500 * MS), None);
        assert_eq!(s.mode(), VerifyMode::Active);

        // After 4,000 ms total quiet since demotion: boosts again.
        assert_eq!(s.evaluate(8_000 * MS), Some(VerifyMode::Idle));
    }

    #[test]
    fn fresh_scheduler_waits_for_idle_window() {
        let mut s = VerifyScheduler::default();
        assert_eq!(s.evaluate(30_000 * MS), None);
        assert_eq!(s.evaluate(32_499 * MS), None);
        assert_eq!(s.evaluate(32_500 * MS), Some(VerifyMode::Idle));
    }

    #[test]
    fn battery_never_boosts_even_when_idle() {
        let mut s = VerifyScheduler::default();
        s.set_power_source(PowerSource::Battery);
        s.note_activity(0);
        assert_eq!(s.evaluate(60_000 * MS), None);
        assert_eq!(s.mode(), VerifyMode::Active);

        // Plugging AC in while already idle boosts immediately.
        s.set_power_source(PowerSource::Ac);
        assert_eq!(s.evaluate(60_000 * MS), Some(VerifyMode::Idle));

        // Unplugging AC drops back to Active immediately.
        s.set_power_source(PowerSource::Battery);
        assert_eq!(s.evaluate(60_100 * MS), Some(VerifyMode::Active));
    }

    #[test]
    fn playing_and_paused_transitions() {
        let mut s = VerifyScheduler::default();
        s.set_playing(true, 0);
        assert_eq!(s.evaluate(10_000 * MS), None);
        assert_eq!(s.mode(), VerifyMode::Active);

        // Stopping playback starts a fresh 2.5 s quiet window.
        s.set_playing(false, 10_000 * MS);
        assert_eq!(s.evaluate(12_000 * MS), None);
        assert_eq!(s.evaluate(12_500 * MS), Some(VerifyMode::Idle));

        // Pause overrides Idle and Active.
        s.set_paused(true);
        assert_eq!(s.evaluate(12_600 * MS), Some(VerifyMode::Paused));
        s.set_paused(false);
        assert_eq!(s.evaluate(12_700 * MS), Some(VerifyMode::Active));
        assert_eq!(s.evaluate(16_599 * MS), None);
        assert_eq!(s.evaluate(16_600 * MS), Some(VerifyMode::Idle));
    }

    #[test]
    fn thread_count_policy_matches_resolution_and_codec() {
        assert_eq!(
            recommended_verify_threads(3840, 2160, VideoCodecClass::Hevc, 16),
            12
        );
        assert_eq!(
            recommended_verify_threads(3840, 2160, VideoCodecClass::Hevc, 8),
            8
        );
        assert_eq!(
            recommended_verify_threads(1920, 1080, VideoCodecClass::H264, 16),
            6
        );
        assert_eq!(
            recommended_verify_threads(1920, 1080, VideoCodecClass::Av1, 16),
            8
        );
        assert_eq!(
            recommended_verify_threads(1920, 1080, VideoCodecClass::Hevc, 4),
            4
        );
        assert_eq!(
            recommended_verify_threads(1280, 720, VideoCodecClass::Other, 0),
            1
        );
    }

    #[test]
    fn activity_wake_hook_fires_and_coalesces_immediately() {
        use std::sync::atomic::AtomicUsize;

        let activity = VerifyActivity::default();
        let queued = Arc::new(AtomicBool::new(false));
        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_cb = Arc::clone(&wakes);
        activity.install_wake_hook(
            Arc::clone(&queued),
            Arc::new(move || {
                wakes_cb.fetch_add(1, Ordering::Relaxed);
            }),
        );

        // Rapid burst coalesces into a single wake until the consumer clears `queued`.
        activity.note();
        activity.note();
        activity.note();
        assert_eq!(wakes.load(Ordering::Relaxed), 1);

        queued.store(false, Ordering::Release);
        activity.set_playing(true);
        activity.set_playing(true); // Duplicate state must not wake again.
        assert_eq!(wakes.load(Ordering::Relaxed), 2);

        queued.store(false, Ordering::Release);
        activity.set_playing(false);
        assert_eq!(wakes.load(Ordering::Relaxed), 3);

        activity.clear_wake_hook();
        queued.store(false, Ordering::Release);
        activity.note();
        assert_eq!(wakes.load(Ordering::Relaxed), 3);
    }
}
