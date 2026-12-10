//! Audio output through `cpal` (WASAPI shared mode on Windows) and Windows Spatial Audio
//! (`ISpatialAudioClient` for Windows Sonic / Dolby Atmos).
//!
//! [`AudioOutput`] pulls interleaved PCM from a [`PcmSource`] (implemented for
//! [`audio_cache::AudioCache`]) on the device's real-time callback, converts the sample rate with
//! `rubato` when the device rate differs, applies pitch-preserving WSOLA time-stretching when
//! `playback_speed != 1.0`, applies layout-aware channel downmix or WASAPI
//! `WAVEFORMATEXTENSIBLE` pass-through mapping, applies the 10-band graphic EQ when enabled,
//! scales volume and plays a range `[start, end)` of source frames. Its playback clock
//! ([`AudioOutput::position`]) reports the source frame that is audible *now*, compensating for
//! playback speed and the device latency reported by WASAPI, so the playback controller can use
//! it as the master clock.
//!
//! Control calls are lock-free on the audio thread (atomics/seqlocks); the callback never
//! allocates or locks except inside the source read (`AudioCache` takes a shared read lock).

#![deny(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

mod engine;
#[allow(unsafe_code)]
mod ffi;
pub mod hlouis_spatial;
mod layout;
mod source;

pub use audio_eq::BAND_COUNT as EQ_BAND_COUNT;
#[doc(hidden)]
pub use ffi::{assert_current_thread_accepts_mta_for_test, enter_sta_apartment_for_test};
pub use ffi::{cycles_per_second, process_cpu_cycles, process_cpu_time};
pub use hlouis_spatial::HLouisSpatialSource;
pub use layout::{
    CH_BACK_CENTER, CH_BACK_LEFT, CH_BACK_RIGHT, CH_BOTTOM_FRONT_CENTER, CH_BOTTOM_FRONT_LEFT,
    CH_BOTTOM_FRONT_RIGHT, CH_FRONT_CENTER, CH_FRONT_LEFT, CH_FRONT_LEFT_OF_CENTER, CH_FRONT_RIGHT,
    CH_FRONT_RIGHT_OF_CENTER, CH_LOW_FREQUENCY, CH_LOW_FREQUENCY_2, CH_SIDE_LEFT, CH_SIDE_RIGHT,
    CH_STEREO_LEFT, CH_STEREO_RIGHT, CH_SURROUND_DIRECT_LEFT, CH_SURROUND_DIRECT_RIGHT,
    CH_TOP_BACK_CENTER, CH_TOP_BACK_LEFT, CH_TOP_BACK_RIGHT, CH_TOP_CENTER, CH_TOP_FRONT_CENTER,
    CH_TOP_FRONT_LEFT, CH_TOP_FRONT_RIGHT, CH_TOP_SIDE_LEFT, CH_TOP_SIDE_RIGHT, CH_WIDE_LEFT,
    CH_WIDE_RIGHT, ChannelLayout, ChannelMixer, DownmixLevels, MASK_2POINT1, MASK_3POINT0,
    MASK_3POINT1, MASK_4POINT0, MASK_4POINT1, MASK_5POINT0_BACK, MASK_5POINT0_SIDE,
    MASK_5POINT1_BACK, MASK_5POINT1_SIDE, MASK_5POINT1POINT2, MASK_6POINT0, MASK_6POINT1,
    MASK_6POINT1_BACK, MASK_7POINT0, MASK_7POINT1, MASK_7POINT1_WIDE, MASK_7POINT1POINT2,
    MASK_7POINT1POINT4, MASK_MONO, MASK_QUAD, MASK_QUAD_SIDE, MASK_STEREO,
    SPATIAL_BED_6POINT1_BACK, SPATIAL_BED_7POINT1POINT4, SpatialAudioDecision,
    negotiate_endpoint_layout, select_spatial_bed, select_spatial_bed_with_dynamic_count,
    soft_limit, spatial_bed_candidates, spatial_bed_gain, spatial_bed_gain_for_client,
    stereo_downmix_norm,
};
pub use source::{LayoutPcmSource, PcmSource, PrefetchingPcmSource};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use engine::{Engine, Shared, position_at};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use thiserror::Error;

/// Errors returned by `audio-out`.
#[derive(Debug, Error)]
pub enum AudioOutError {
    /// No output device is available (e.g. headless CI runner).
    #[error("no audio output device available")]
    NoDevice,
    /// The device configuration could not be queried.
    #[error("audio device configuration error: {0}")]
    Config(String),
    /// The device uses a sample format this crate does not render.
    #[error("unsupported device sample format: {0}")]
    UnsupportedFormat(String),
    /// Resampler setup failed.
    #[error("resampler error: {0}")]
    Resampler(String),
    /// Building or starting the output stream failed.
    #[error("audio stream error: {0}")]
    Stream(String),
}

/// Spatial audio rendering engine mode for [`AudioOutput`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum SpatialMode {
    /// Automatically uses Windows Spatial Audio (`ISpatialAudioClient`: Dolby Atmos / Windows Sonic)
    /// when active in Windows Sound settings, and transparently engages pure-Rust 6-stage
    /// `HLouis` Spatial Sound when Windows Spatial Sound is off or unavailable.
    #[default]
    Auto = 0,
    /// Forces Windows OS Spatial Audio (`ISpatialAudioClient`), falling back to standard
    /// calibrated WASAPI stereo/surround downmix when unavailable.
    System = 1,
    /// Always renders `>= 2` channel audio through pure-Rust 6-stage [`HLouisSpatialSource`]
    /// over standard WASAPI/CPAL.
    HLouis = 2,
    /// Disables spatial audio rendering (`CalibratedSurroundDownmixSource` for `> 2` channels,
    /// `1.0` unity pass-through for `<= 2` channels).
    Off = 3,
}

impl SpatialMode {
    /// Encodes the mode into its stable `u8` representation for atomic storage.
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// Decodes a `u8` produced by [`Self::as_u8`], clamping unknown values to [`Self::Off`].
    #[must_use]
    pub const fn from_u8(value: u8) -> Self {
        match value {
            0 => Self::Auto,
            1 => Self::System,
            2 => Self::HLouis,
            _ => Self::Off,
        }
    }
}

/// Options controlling how [`AudioOutput`] opens the output device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputOptions {
    /// Legacy boolean flag kept for compatibility (`false` overrides `spatial_mode` to [`SpatialMode::Off`]).
    pub spatial_audio: bool,
    /// Selected spatial audio engine mode.
    pub spatial_mode: SpatialMode,
}

impl Default for OutputOptions {
    fn default() -> Self {
        Self::from_mode(SpatialMode::Auto)
    }
}

impl OutputOptions {
    /// Constructs [`OutputOptions`] configured for `mode`.
    #[must_use]
    pub const fn from_mode(mode: SpatialMode) -> Self {
        Self {
            spatial_audio: !matches!(mode, SpatialMode::Off),
            spatial_mode: mode,
        }
    }

    /// Effective [`SpatialMode`], treating legacy `spatial_audio: false` as [`SpatialMode::Off`].
    #[must_use]
    pub const fn effective_spatial_mode(self) -> SpatialMode {
        if self.spatial_audio {
            self.spatial_mode
        } else {
            SpatialMode::Off
        }
    }
}

/// Description of the opened device stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputInfo {
    /// Device friendly name.
    pub device_name: String,
    /// Device (mix format) sample rate in Hz.
    pub device_rate: u32,
    /// Device channel count.
    pub device_channels: u16,
    /// Device sample format (e.g. `f32`).
    pub sample_format: String,
    /// Source sample rate in Hz.
    pub source_rate: u32,
    /// `true` when `rubato` converts the source rate to the device rate.
    pub resampling: bool,
    /// `true` when rendering through Windows Spatial Audio (`ISpatialAudioClient`) or `HLouis` Spatial Sound.
    pub spatial_audio: bool,
}

/// Callback statistics, for latency / CPU reporting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PlaybackStats {
    /// Number of device callbacks so far.
    pub callbacks: u64,
    /// Device frames rendered so far (including silence).
    pub frames: u64,
    /// Total time spent inside the render callback.
    pub busy: Duration,
    /// Longest single callback.
    pub max_callback: Duration,
    /// Output latency reported for the latest callback (callback → audible).
    pub latency: Duration,
}

impl PlaybackStats {
    /// Average device frames per callback (the WASAPI period).
    #[must_use]
    pub fn frames_per_callback(&self) -> u64 {
        self.frames.checked_div(self.callbacks).unwrap_or(0)
    }
}

enum OutputBackend {
    // Held only to keep the audio stream alive; dropping it stops playback.
    Cpal(#[allow(dead_code)] cpal::Stream),
    // Held only to keep the low-latency WASAPI render thread alive; dropping it stops the stream.
    LowLatency(#[allow(dead_code)] ffi::WasapiLowLatencyStream),
    // Held only to keep the spatial render thread alive; dropping it stops the stream.
    Spatial(#[allow(dead_code)] ffi::SpatialAudioStream),
}

/// Lock-free handle allowing a background audio seek decoder to trigger playback
/// immediately when a target block enters cache without waiting for a UI repaint tick.
#[derive(Clone)]
pub struct PlaybackTrigger {
    shared: Arc<Shared>,
    source: Arc<dyn PcmSource>,
    stopped_at: Arc<std::sync::atomic::AtomicU64>,
    src_rate: u32,
    dev_rate: u32,
}

impl std::fmt::Debug for PlaybackTrigger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PlaybackTrigger").finish_non_exhaustive()
    }
}

/// Bounded control-thread prime wait before `shared.play(start, end)` so a seek miss into
/// [`PrefetchingPcmSource`] warms cached frames before the first RT callback (preventing
/// 10–20 ms onset silence drop without stalling the UI thread on uncached/slow disk reads).
const PLAY_PRIME_TIMEOUT: Duration = Duration::from_millis(10);

impl PlaybackTrigger {
    /// Starts playback of source frames `[start, end)` immediately.
    pub fn play(&self, start: u64, end: u64) {
        if self.shared.play_requested() {
            self.shared.stop();
        }
        let _ = self.source.prime_for_play(start, PLAY_PRIME_TIMEOUT);
        self.stopped_at.store(start, Ordering::Relaxed);
        self.shared.play(start, end);
    }

    /// Stops playback.
    pub fn stop(&self) {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let pos = position_f64_from_shared(
            &self.shared,
            &self.stopped_at,
            self.src_rate,
            self.shared.live_dev_rate(self.dev_rate),
        )
        .max(0.0) as u64;
        self.stopped_at.store(pos, Ordering::Relaxed);
        self.shared.stop();
    }

    /// Moves the end of the current play range without restarting playback.
    pub fn set_end(&self, end: u64) {
        self.shared.set_end(end);
    }
}

/// An open output stream playing from a [`PcmSource`].
///
/// The stream runs continuously while this value lives (silence when stopped) so that `play`
/// starts with no device start-up delay; drop it to release the device.
pub struct AudioOutput {
    #[allow(dead_code)]
    backend: OutputBackend,
    shared: Arc<Shared>,
    source: Arc<dyn PcmSource>,
    info: OutputInfo,
    src_rate: u32,
    dev_rate: u32,
    stopped_at: Arc<std::sync::atomic::AtomicU64>,
}

impl std::fmt::Debug for AudioOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AudioOutput")
            .field("info", &self.info)
            .finish_non_exhaustive()
    }
}

/// Chooses the lowest-latency shared-mode buffer size supported by the endpoint (~5 ms target,
/// clamped to the endpoint's reported `[min, max]` range).
fn select_low_latency_buffer_size(
    supported: cpal::SupportedBufferSize,
    dev_rate: u32,
) -> cpal::BufferSize {
    match supported {
        cpal::SupportedBufferSize::Range { min, max } if max >= min => {
            let target = (dev_rate / 200).max(1);
            cpal::BufferSize::Fixed(target.clamp(min, max))
        }
        _ => cpal::BufferSize::Default,
    }
}

fn build_stream_for_format(
    device: &cpal::Device,
    format: cpal::SampleFormat,
    config: &cpal::StreamConfig,
    engine: Engine,
    shared: Arc<Shared>,
    error_flag: Option<Arc<AtomicBool>>,
) -> Result<cpal::Stream, AudioOutError> {
    match format {
        cpal::SampleFormat::F32 => build_f32(device, config, engine, shared, error_flag),
        cpal::SampleFormat::I16 => {
            build_converted::<i16>(device, config, engine, shared, error_flag)
        }
        cpal::SampleFormat::I32 => {
            build_converted::<i32>(device, config, engine, shared, error_flag)
        }
        cpal::SampleFormat::U16 => {
            build_converted::<u16>(device, config, engine, shared, error_flag)
        }
        other => Err(AudioOutError::UnsupportedFormat(other.to_string())),
    }
}

/// Stack buffer capacity (in `f32` samples) for lock-free, allocation-free `>2ch -> Stereo`
/// downmixing inside standard WASAPI `read_f32` (`160 * 24 = 3840` floats = 15 KiB).
const DOWNMIX_STACK_SAMPLES: usize = 160 * layout::MAX_MIX_CHANNELS;

/// Speaker-endpoint side-channel crossfeed coefficient (`mid + 0.15 * side`) for live
/// multichannel (`> 2` ch) calibration against Windows speaker wideners & HRTFs.
const SURROUND_SIDE_CROSSFEED: f32 = 0.15;
/// Trim applied to live surround downmix when routing through standard WASAPI (`Spatial Off`)
/// to match Aegisub/Spatial-renderer loudness (`-1.21 dB`, targeting `-28.2 LUFS`).
const SURROUND_WASAPI_TRIM: f32 = 0.87;
/// Gain applied to calibrated surround downmix feeding Windows Spatial Audio static beds (`+1.90 dB`).
const SURROUND_SPATIAL_BED_GAIN: f32 = 1.245;
/// Mid/Side width scaling applied to 2-ch stereo routed via WASAPI while Windows Spatial Sound
/// (Dolby Atmos for Speakers / Windows Sonic) is active (`Side * 0.60`), taming stereo widener
/// edge boost without altering centered mono content.
const WASAPI_SPATIAL_STEREO_SIDE_SCALE: f32 = 0.60;
/// Linear loudness trim (`-1.60 dB`) applied to 2-ch stereo routed via WASAPI while Windows Spatial
/// Sound is active so perceived loudness stays within `+/- 1.0 LU` of Spatial Off / Aegisub.
const WASAPI_SPATIAL_STEREO_TRIM: f32 = 0.832;
/// Pre-compensation scaling on stereo `Side = 0.5 * (L - R)` for Windows Spatial Audio static
/// beds (`ISpatialAudioClient` Atmos/Sonic speaker virtualizer).
const SPATIAL_STEREO_SIDE_GAIN: f32 = 0.25;
/// Spatial audio static bed gain for native `2`-ch stereo (`+1.73 dB` parity under Spatial Audio).
const SPATIAL_STEREO_BED_GAIN: f32 = 1.22;

#[inline]
const fn should_use_spatial_audio(options: OutputOptions, channels: u16) -> bool {
    channels >= 2
        && matches!(
            options.effective_spatial_mode(),
            SpatialMode::Auto | SpatialMode::System
        )
}

#[inline]
fn apply_mid_side_shaping(interleaved_stereo: &mut [f32], side_scale: f32, trim: f32) {
    for frame in interleaved_stereo.as_chunks_mut::<2>().0 {
        let left = frame[0];
        let right = frame[1];
        let mid = f32::midpoint(left, right);
        let side = side_scale * 0.5 * (left - right);
        frame[0] = (mid + side) * trim;
        frame[1] = (mid - side) * trim;
    }
}

fn build_stereo_downmix_mixer(source: &dyn PcmSource) -> (ChannelMixer, usize) {
    let ch = usize::from(source.channels());
    let src_layout = source.channel_layout();
    let layout_ch = usize::from(src_layout.channels());
    let effective_layout = if layout_ch == ch {
        src_layout
    } else {
        // Preserve exact frame stride when a custom source reports non-matching layout metadata.
        ChannelLayout::from_channel_count(source.channels())
    };
    let mixer = ChannelMixer::new_with_downmix(
        effective_layout,
        ChannelLayout::Stereo,
        source.downmix_levels(),
    );
    (mixer, ch)
}

fn read_chunked_stereo_downmix(
    inner: &dyn PcmSource,
    mixer: &ChannelMixer,
    src_ch: usize,
    start_frame: u64,
    out: &mut [f32],
) -> usize {
    let out_frames = out.len() / 2;
    if out_frames == 0 || src_ch == 0 || src_ch > DOWNMIX_STACK_SAMPLES {
        return 0;
    }
    let mut scratch = [0.0f32; DOWNMIX_STACK_SAMPLES];
    let chunk_frames = DOWNMIX_STACK_SAMPLES / src_ch;
    let mut done = 0usize;
    while done < out_frames {
        let want = (out_frames - done).min(chunk_frames);
        let got = inner
            .read_f32(start_frame + done as u64, &mut scratch[..want * src_ch])
            .min(want);
        if got == 0 {
            break;
        }
        let mut gain = 1.0f32;
        mixer.mix_frames(
            &scratch[..got * src_ch],
            &mut out[done * 2..(done + got) * 2],
            &mut gain,
            0.0,
        );
        done += got;
        if got < want {
            break;
        }
    }
    done
}

/// Adapts a multichannel (`> 2` ch) [`PcmSource`] to balanced `FFmpeg` `libswresample`-normalized
/// [`ChannelLayout::Stereo`] using a stack scratch buffer (zero heap allocations on the audio
/// thread). When routed to a `> 2` ch WASAPI virtual bed (e.g. Dolby Atmos for Speakers 7.1 bed),
/// `Engine` places `[L, R]` directly on `FL/FR` and zeros channels `2..dev_ch` identically to stereo
/// playback.
struct StereoDownmixSource {
    inner: Arc<dyn PcmSource>,
    mixer: ChannelMixer,
    src_ch: usize,
}

impl StereoDownmixSource {
    fn wrap_if_multichannel(source: Arc<dyn PcmSource>) -> Arc<dyn PcmSource> {
        let ch = usize::from(source.channels());
        if ch <= 2 || ch > DOWNMIX_STACK_SAMPLES {
            return source;
        }
        let (mixer, src_ch) = build_stereo_downmix_mixer(source.as_ref());
        Arc::new(Self {
            inner: source,
            mixer,
            src_ch,
        })
    }
}

impl PcmSource for StereoDownmixSource {
    fn sample_rate(&self) -> u32 {
        self.inner.sample_rate()
    }

    fn channels(&self) -> u16 {
        2
    }

    fn total_frames(&self) -> u64 {
        self.inner.total_frames()
    }

    fn read_f32(&self, start_frame: u64, out: &mut [f32]) -> usize {
        read_chunked_stereo_downmix(
            self.inner.as_ref(),
            &self.mixer,
            self.src_ch,
            start_frame,
            out,
        )
    }

    fn channel_layout(&self) -> ChannelLayout {
        ChannelLayout::Stereo
    }

    fn downmix_levels(&self) -> DownmixLevels {
        DownmixLevels::default()
    }

    fn prefetch_hint(&self, start_frame: u64) {
        self.inner.prefetch_hint(start_frame);
    }

    fn prime_for_play(&self, start_frame: u64, max_wait: Duration) -> bool {
        self.inner.prime_for_play(start_frame, max_wait)
    }
}

/// Live-device multichannel (`> 2` ch) stereo downmix adapter applying Mid/Side speaker-monitoring
/// crossfeed and calibrated gain `trim` with stack scratch storage (zero heap allocations).
struct CalibratedSurroundDownmixSource {
    inner: Arc<dyn PcmSource>,
    mixer: ChannelMixer,
    src_ch: usize,
    trim: f32,
}

impl CalibratedSurroundDownmixSource {
    fn wrap(source: Arc<dyn PcmSource>, trim: f32) -> Arc<dyn PcmSource> {
        let ch = usize::from(source.channels());
        if ch <= 2 || ch > DOWNMIX_STACK_SAMPLES {
            return source;
        }
        let (mixer, src_ch) = build_stereo_downmix_mixer(source.as_ref());
        Arc::new(Self {
            inner: source,
            mixer,
            src_ch,
            trim,
        })
    }
}

impl PcmSource for CalibratedSurroundDownmixSource {
    fn sample_rate(&self) -> u32 {
        self.inner.sample_rate()
    }

    fn channels(&self) -> u16 {
        2
    }

    fn total_frames(&self) -> u64 {
        self.inner.total_frames()
    }

    fn read_f32(&self, start_frame: u64, out: &mut [f32]) -> usize {
        let done = read_chunked_stereo_downmix(
            self.inner.as_ref(),
            &self.mixer,
            self.src_ch,
            start_frame,
            out,
        );
        apply_mid_side_shaping(&mut out[..done * 2], SURROUND_SIDE_CROSSFEED, self.trim);
        done
    }

    fn channel_layout(&self) -> ChannelLayout {
        ChannelLayout::Stereo
    }

    fn downmix_levels(&self) -> DownmixLevels {
        DownmixLevels::default()
    }

    fn prefetch_hint(&self, start_frame: u64) {
        self.inner.prefetch_hint(start_frame);
    }

    fn prime_for_play(&self, start_frame: u64, max_wait: Duration) -> bool {
        self.inner.prime_for_play(start_frame, max_wait)
    }
}

/// Wraps a `2`-ch stereo [`PcmSource`] for standard WASAPI when Windows Spatial Sound is enabled
/// on the default endpoint, applying calibrated Mid/Side shaping and gain trim with zero
/// allocations on the audio callback thread.
struct WasapiSpatialStereoSource {
    inner: Arc<dyn PcmSource>,
}

impl WasapiSpatialStereoSource {
    fn wrap(source: Arc<dyn PcmSource>) -> Arc<dyn PcmSource> {
        if source.channels() == 2 {
            Arc::new(Self { inner: source })
        } else {
            source
        }
    }
}

impl PcmSource for WasapiSpatialStereoSource {
    fn sample_rate(&self) -> u32 {
        self.inner.sample_rate()
    }

    fn channels(&self) -> u16 {
        2
    }

    fn total_frames(&self) -> u64 {
        self.inner.total_frames()
    }

    fn read_f32(&self, start_frame: u64, out: &mut [f32]) -> usize {
        let max_frames = out.len() / 2;
        let got = self.inner.read_f32(start_frame, out).min(max_frames);
        apply_mid_side_shaping(
            &mut out[..got * 2],
            WASAPI_SPATIAL_STEREO_SIDE_SCALE,
            WASAPI_SPATIAL_STEREO_TRIM,
        );
        got
    }

    fn channel_layout(&self) -> ChannelLayout {
        self.inner.channel_layout()
    }

    fn downmix_levels(&self) -> DownmixLevels {
        self.inner.downmix_levels()
    }

    fn prefetch_hint(&self, start_frame: u64) {
        self.inner.prefetch_hint(start_frame);
    }

    fn prime_for_play(&self, start_frame: u64, max_wait: Duration) -> bool {
        self.inner.prime_for_play(start_frame, max_wait)
    }
}

/// Adapts a `2`-ch stereo [`PcmSource`] for Windows Spatial Audio (`ISpatialAudioClient`) static
/// beds, pre-compensating stereo `Side = 0.5 * (L - R)` width with zero heap allocations.
struct SpatialStereoSource {
    inner: Arc<dyn PcmSource>,
}

impl SpatialStereoSource {
    fn wrap(source: Arc<dyn PcmSource>) -> Arc<dyn PcmSource> {
        if source.channels() == 2 {
            Arc::new(Self { inner: source })
        } else {
            source
        }
    }
}

impl PcmSource for SpatialStereoSource {
    fn sample_rate(&self) -> u32 {
        self.inner.sample_rate()
    }

    fn channels(&self) -> u16 {
        2
    }

    fn total_frames(&self) -> u64 {
        self.inner.total_frames()
    }

    fn read_f32(&self, start_frame: u64, out: &mut [f32]) -> usize {
        let max_frames = out.len() / 2;
        let got = self.inner.read_f32(start_frame, out).min(max_frames);
        apply_mid_side_shaping(&mut out[..got * 2], SPATIAL_STEREO_SIDE_GAIN, 1.0);
        got
    }

    fn channel_layout(&self) -> ChannelLayout {
        self.inner.channel_layout()
    }

    fn downmix_levels(&self) -> DownmixLevels {
        self.inner.downmix_levels()
    }

    fn prefetch_hint(&self, start_frame: u64) {
        self.inner.prefetch_hint(start_frame);
    }

    fn prime_for_play(&self, start_frame: u64, max_wait: Duration) -> bool {
        self.inner.prime_for_play(start_frame, max_wait)
    }
}

pub(crate) fn select_wasapi_fallback_source_with_kind(
    source: Arc<dyn PcmSource>,
    options: OutputOptions,
    spatial_enabled: impl FnOnce() -> bool,
) -> (Arc<dyn PcmSource>, bool) {
    let ch = source.channels();
    if ch < 2 {
        return (source, false);
    }
    match options.effective_spatial_mode() {
        SpatialMode::Off => {
            let wrapped = if ch > 2 {
                CalibratedSurroundDownmixSource::wrap(source, SURROUND_WASAPI_TRIM)
            } else {
                source
            };
            (wrapped, false)
        }
        SpatialMode::System => {
            let wrapped = if ch > 2 {
                CalibratedSurroundDownmixSource::wrap(source, SURROUND_WASAPI_TRIM)
            } else if spatial_enabled() {
                WasapiSpatialStereoSource::wrap(source)
            } else {
                source
            };
            (wrapped, false)
        }
        SpatialMode::HLouis => (
            HLouisSpatialSource::wrap_with_endpoint_spatial(source, spatial_enabled()),
            true,
        ),
        SpatialMode::Auto => {
            if spatial_enabled() {
                let wrapped = if ch > 2 {
                    CalibratedSurroundDownmixSource::wrap(source, SURROUND_WASAPI_TRIM)
                } else {
                    WasapiSpatialStereoSource::wrap(source)
                };
                (wrapped, false)
            } else {
                (HLouisSpatialSource::wrap(source), true)
            }
        }
    }
}

pub(crate) fn wrap_calibrated_surround_downmix(
    source: Arc<dyn PcmSource>,
    trim: f32,
) -> Arc<dyn PcmSource> {
    CalibratedSurroundDownmixSource::wrap(source, trim)
}

#[cfg(test)]
pub(crate) fn select_wasapi_fallback_source(
    source: Arc<dyn PcmSource>,
    options: OutputOptions,
    spatial_enabled: impl FnOnce() -> bool,
) -> Arc<dyn PcmSource> {
    select_wasapi_fallback_source_with_kind(source, options, spatial_enabled).0
}

impl AudioOutput {
    /// Opens the default output device of the default host (WASAPI on Windows) in shared mode
    /// with its mix format and the smallest shared-mode buffer (with default [`OutputOptions`]).
    ///
    /// # Errors
    /// [`AudioOutError::NoDevice`] if there is no output device; other variants if the stream
    /// cannot be created.
    pub fn open_default(source: Arc<dyn PcmSource>) -> Result<Self, AudioOutError> {
        Self::open_default_with_options(source, OutputOptions::default())
    }

    /// Opens the default output device on a COM-MTA apartment (suitable for off-UI-thread
    /// initialization / hotswap workers).
    ///
    /// # Errors
    /// See [`AudioOutput::open_default`].
    pub fn open_default_with_options_mta(
        source: Arc<dyn PcmSource>,
        options: OutputOptions,
    ) -> Result<Self, AudioOutError> {
        let _com = ffi::init_mta_guard();
        Self::open_default_with_options(source, options)
    }

    /// Opens the default output device with explicit [`OutputOptions`].
    ///
    /// - [`SpatialMode::Auto`]: attempts Windows Spatial Audio (`ISpatialAudioClient`) when
    ///   available, transparently upgrading fallback rendering to pure-Rust 6-stage
    ///   [`HLouisSpatialSource`] when Windows Spatial Sound is off or unsupported.
    /// - [`SpatialMode::System`]: forces Windows Spatial Audio (`ISpatialAudioClient`) with
    ///   calibrated WASAPI downmix / stereo fallback.
    /// - [`SpatialMode::HLouis`]: routes `>= 2` channel audio directly through
    ///   [`HLouisSpatialSource`] over standard WASAPI/CPAL.
    /// - [`SpatialMode::Off`]: disables spatialization (`CalibratedSurroundDownmixSource` for
    ///   surround, `1.0` unity pass-through for stereo/mono).
    ///
    /// # Errors
    /// See [`AudioOutput::open_default`].
    pub fn open_default_with_options(
        source: Arc<dyn PcmSource>,
        options: OutputOptions,
    ) -> Result<Self, AudioOutError> {
        let shared = Arc::new(Shared::new());
        let src_rate = source.sample_rate().max(1);
        let is_surround = source.channels() > 2;

        if should_use_spatial_audio(options, source.channels()) {
            let (spatial_source, bed_gain) = if is_surround {
                (Arc::clone(&source), SURROUND_SPATIAL_BED_GAIN)
            } else {
                (
                    SpatialStereoSource::wrap(Arc::clone(&source)),
                    SPATIAL_STEREO_BED_GAIN,
                )
            };
            if let Some((spatial, sinfo)) = ffi::SpatialAudioStream::try_open(
                spatial_source,
                Arc::clone(&source),
                options,
                Arc::clone(&shared),
                bed_gain,
            ) {
                let info = OutputInfo {
                    device_name: sinfo.device_name,
                    device_rate: sinfo.device_rate,
                    device_channels: sinfo.device_channels,
                    sample_format: "f32".to_owned(),
                    source_rate: src_rate,
                    resampling: src_rate != sinfo.device_rate,
                    spatial_audio: sinfo.spatial_audio,
                };
                shared.set_live_output_info(info.clone());
                return Ok(Self {
                    backend: OutputBackend::Spatial(spatial),
                    shared,
                    source,
                    info,
                    src_rate,
                    dev_rate: sinfo.device_rate,
                    stopped_at: Arc::new(std::sync::atomic::AtomicU64::new(0)),
                });
            }
        }

        if let Some((low_lat, linfo)) = ffi::WasapiLowLatencyStream::try_open_with_options(
            Arc::clone(&source),
            options,
            Arc::clone(&shared),
        ) {
            let info = OutputInfo {
                device_name: "Windows WASAPI Low-Latency".to_owned(),
                device_rate: linfo.device_rate,
                device_channels: linfo.device_channels,
                sample_format: "f32".to_owned(),
                source_rate: src_rate,
                resampling: src_rate != linfo.device_rate,
                spatial_audio: linfo.hlouis_spatial,
            };
            shared.set_live_output_info(info.clone());
            return Ok(Self {
                backend: OutputBackend::LowLatency(low_lat),
                shared,
                source,
                info,
                src_rate,
                dev_rate: linfo.device_rate,
                stopped_at: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            });
        }

        let (wasapi_source, hlouis_spatial) = select_wasapi_fallback_source_with_kind(
            Arc::clone(&source),
            options,
            ffi::is_spatial_audio_enabled,
        );
        let host = cpal::default_host();
        let device = host
            .default_output_device()
            .ok_or(AudioOutError::NoDevice)?;
        let dev_mask = ffi::default_device_channel_mask();
        let (stream, mut info) =
            open_cpal_stream_with_shared(&device, wasapi_source, dev_mask, Arc::clone(&shared))?;
        info.spatial_audio = hlouis_spatial;
        shared.set_live_output_info(info.clone());
        let dev_rate = info.device_rate;
        Ok(Self {
            backend: OutputBackend::Cpal(stream),
            shared,
            source,
            info,
            src_rate,
            dev_rate,
            stopped_at: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        })
    }

    /// Opens `device` (see [`AudioOutput::open_default`]).
    ///
    /// # Errors
    /// See [`AudioOutput::open_default`].
    pub fn open_device(
        device: &cpal::Device,
        source: Arc<dyn PcmSource>,
    ) -> Result<Self, AudioOutError> {
        Self::open_device_inner(device, source, None)
    }

    fn open_device_inner(
        device: &cpal::Device,
        source: Arc<dyn PcmSource>,
        dev_channel_mask: Option<u32>,
    ) -> Result<Self, AudioOutError> {
        let shared = Arc::new(Shared::new());
        let src_rate = source.sample_rate().max(1);
        let wrapped = StereoDownmixSource::wrap_if_multichannel(Arc::clone(&source));
        let (stream, info) =
            open_cpal_stream_with_shared(device, wrapped, dev_channel_mask, Arc::clone(&shared))?;
        shared.set_live_output_info(info.clone());
        let dev_rate = info.device_rate;
        Ok(Self {
            backend: OutputBackend::Cpal(stream),
            shared,
            source,
            info,
            src_rate,
            dev_rate,
            stopped_at: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        })
    }

    /// Returns a thread-safe [`PlaybackTrigger`] bound to this output stream.
    #[must_use]
    pub fn trigger(&self) -> PlaybackTrigger {
        PlaybackTrigger {
            shared: Arc::clone(&self.shared),
            source: Arc::clone(&self.source),
            stopped_at: Arc::clone(&self.stopped_at),
            src_rate: self.src_rate,
            dev_rate: self.shared.live_dev_rate(self.dev_rate),
        }
    }

    /// Description of the opened stream (dynamically updated across device recovery/fallback).
    #[must_use]
    pub fn info(&self) -> OutputInfo {
        self.shared
            .live_output_info()
            .unwrap_or_else(|| self.info.clone())
    }

    /// Plays source frames `[start, end)` (clamped to the source length), replacing any
    /// current playback.
    pub fn play(&self, start: u64, end: u64) {
        if self.shared.play_requested() {
            self.shared.stop();
        }
        let _ = self.source.prime_for_play(start, PLAY_PRIME_TIMEOUT);
        self.stopped_at.store(start, Ordering::Relaxed);
        self.shared.play(start, end);
    }

    /// Stops playback; [`AudioOutput::position`] freezes at the frame audible now.
    pub fn stop(&self) {
        let pos = self.position();
        self.stopped_at.store(pos, Ordering::Relaxed);
        self.shared.stop();
    }

    /// Moves the end of the current play range without restarting.
    pub fn set_end(&self, end: u64) {
        self.shared.set_end(end);
    }

    /// Sets linear volume (`1.0` = unity, clamped to `0.0..=4.0`); ramped over one buffer.
    pub fn set_volume(&self, volume: f32) {
        self.shared.set_volume(volume);
    }

    /// Current linear volume.
    #[must_use]
    pub fn volume(&self) -> f32 {
        self.shared.volume()
    }

    /// Sets the playback speed multiplier (snapped to `0.5, 0.75, 1.0, 1.25, 1.5, 2.0`).
    ///
    /// At `1.0x`, the WSOLA stretcher is bypassed with zero extra latency.
    pub fn set_playback_speed(&self, speed: f64) {
        self.shared.set_playback_speed(speed);
    }

    /// Current playback speed multiplier.
    #[must_use]
    pub fn playback_speed(&self) -> f64 {
        self.shared.playback_speed()
    }

    /// Updates the 10-band playback graphic equalizer (monitoring output only; click-free).
    pub fn set_eq(&self, enabled: bool, bands_db: [f32; EQ_BAND_COUNT]) {
        self.shared.set_eq(enabled, bands_db);
    }

    /// Enables or disables automatic EQ headroom pre-gain (default: enabled).
    pub fn set_eq_auto_headroom(&self, enabled: bool) {
        self.shared.set_eq_auto_headroom(enabled);
    }

    /// Current algorithmic stretcher latency in device frames (`0` at `1.0x` bypass).
    #[must_use]
    pub fn stretcher_latency_frames(&self) -> u64 {
        self.shared.snapshot().stretcher_latency_frames
    }

    /// Source frame audible right now (fractional), latency and speed compensated.
    #[must_use]
    pub fn position_f64(&self) -> f64 {
        position_f64_from_shared(
            &self.shared,
            &self.stopped_at,
            self.src_rate,
            self.shared.live_dev_rate(self.dev_rate),
        )
    }

    /// Source frame audible right now, latency compensated (the master playback clock).
    #[must_use]
    pub fn position(&self) -> u64 {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        {
            self.position_f64().max(0.0) as u64
        }
    }

    /// `true` while a play range is active and its last frame has not been heard yet.
    #[must_use]
    pub fn is_playing(&self) -> bool {
        is_playing_from_shared(
            &self.shared,
            &self.stopped_at,
            self.src_rate,
            self.shared.live_dev_rate(self.dev_rate),
        )
    }

    /// Output latency of the latest callback (time from writing a frame until it is audible).
    #[must_use]
    pub fn latency(&self) -> Duration {
        Duration::from_nanos(self.shared.snapshot().latency_ns)
    }

    /// Callback statistics so far.
    #[must_use]
    pub fn stats(&self) -> PlaybackStats {
        let s = &self.shared;
        PlaybackStats {
            callbacks: s.cb_count.load(Ordering::Relaxed),
            frames: s.cb_frames.load(Ordering::Relaxed),
            busy: Duration::from_nanos(s.cb_busy_ns.load(Ordering::Relaxed)),
            max_callback: Duration::from_nanos(s.cb_max_ns.load(Ordering::Relaxed)),
            latency: self.latency(),
        }
    }
}

/// The [`AudioOutput`] render engine without a device: renders into caller buffers (offline
/// rendering, tests, benchmarks). Same play-range, resampling, time-stretching, channel-mapping,
/// EQ and volume path.
pub struct OfflineRenderer {
    engine: Engine,
    shared: Shared,
}

impl std::fmt::Debug for OfflineRenderer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OfflineRenderer").finish_non_exhaustive()
    }
}

impl OfflineRenderer {
    /// Renderer producing `device_channels` interleaved `f32` at `device_rate`.
    ///
    /// # Errors
    /// [`AudioOutError::Resampler`] if the rate pair is unsupported.
    pub fn new(
        source: Arc<dyn PcmSource>,
        device_rate: u32,
        device_channels: u16,
    ) -> Result<Self, AudioOutError> {
        Ok(Self {
            engine: Engine::new(source, device_rate.max(1), device_channels)?,
            shared: Shared::new(),
        })
    }

    /// Renderer with explicit source and destination [`ChannelLayout`]s (for testing and offline
    /// downmix/pass-through rendering).
    ///
    /// # Errors
    /// [`AudioOutError::Config`] or [`AudioOutError::Resampler`] if channel counts or the rate pair
    /// are unsupported.
    pub fn new_with_layouts(
        source: Arc<dyn PcmSource>,
        device_rate: u32,
        device_channels: u16,
        src_layout: ChannelLayout,
        dev_layout: ChannelLayout,
    ) -> Result<Self, AudioOutError> {
        Ok(Self {
            engine: Engine::new_with_layouts(
                source,
                device_rate.max(1),
                device_channels,
                src_layout,
                dev_layout,
            )?,
            shared: Shared::new(),
        })
    }

    /// See [`AudioOutput::play`].
    pub fn play(&self, start: u64, end: u64) {
        self.shared.play(start, end);
    }

    /// See [`AudioOutput::stop`].
    pub fn stop(&self) {
        self.shared.stop();
    }

    /// See [`AudioOutput::set_end`].
    pub fn set_end(&self, end: u64) {
        self.shared.set_end(end);
    }

    /// See [`AudioOutput::set_volume`].
    pub fn set_volume(&self, volume: f32) {
        self.shared.set_volume(volume);
    }

    /// See [`AudioOutput::set_playback_speed`].
    pub fn set_playback_speed(&self, speed: f64) {
        self.shared.set_playback_speed(speed);
    }

    /// See [`AudioOutput::set_eq`].
    pub fn set_eq(&self, enabled: bool, bands_db: [f32; EQ_BAND_COUNT]) {
        self.shared.set_eq(enabled, bands_db);
    }

    /// See [`AudioOutput::set_eq_auto_headroom`].
    pub fn set_eq_auto_headroom(&self, enabled: bool) {
        self.shared.set_eq_auto_headroom(enabled);
    }

    /// Renders the next interleaved buffer (silence when stopped or past the range end).
    pub fn render(&mut self, out: &mut [f32]) {
        self.engine.render(&self.shared, out, 0, 0);
    }
}

fn position_f64_from_shared(
    shared: &Shared,
    stopped_at: &std::sync::atomic::AtomicU64,
    src_rate: u32,
    dev_rate: u32,
) -> f64 {
    let dev_rate = shared.live_dev_rate(dev_rate);
    let snap = shared.snapshot();
    let (requested, start, _, play_req) = shared.command_state();
    if snap.seq != requested {
        // The callback has not picked up the latest command yet.
        return if play_req {
            start as f64
        } else {
            stopped_at.load(Ordering::Relaxed) as f64
        };
    }
    if !snap.playing {
        // Distinguish natural EOF (`play_req && !snap.playing` -> return `snap.end`) from
        // manual stop (`!play_req` -> frozen `stopped_at`).
        return if play_req {
            snap.end as f64
        } else {
            stopped_at.load(Ordering::Relaxed) as f64
        };
    }
    position_at(&snap, shared.now_ns(), src_rate, dev_rate)
}

fn is_playing_from_shared(
    shared: &Shared,
    _stopped_at: &std::sync::atomic::AtomicU64,
    src_rate: u32,
    dev_rate: u32,
) -> bool {
    if shared.is_offline() {
        return false;
    }
    let (requested, end_seq, _, end, play_req) = shared.command_state_with_end_seq();
    if !play_req {
        return false;
    }
    let snap = shared.snapshot();
    if snap.seq != requested {
        return true;
    }
    let dev_rate = shared.live_dev_rate(dev_rate);
    let effective_end = if snap.end_seq == end_seq {
        snap.end
    } else {
        // Before `Engine` applies a `set_end()` command, evaluate against the requested `end`
        // clamped to `snap.total_frames` so extending `end` near the boundary does not drop
        // `is_playing()` to `false` for one frame (item #100).
        end.min(snap.total_frames)
    };
    let pos = if snap.playing {
        position_at(&snap, shared.now_ns(), src_rate, dev_rate)
    } else {
        snap.end as f64
    };
    snap.playing && pos < (effective_end as f64 - 0.5).max(0.0)
}

fn latency_ns(info: &cpal::OutputCallbackInfo) -> u64 {
    let ts = info.timestamp();
    u64::try_from(
        ts.playback
            .saturating_duration_since(ts.callback)
            .as_nanos(),
    )
    .unwrap_or(0)
}

fn open_cpal_stream_with_shared(
    device: &cpal::Device,
    source: Arc<dyn PcmSource>,
    dev_channel_mask: Option<u32>,
    shared: Arc<Shared>,
) -> Result<(cpal::Stream, OutputInfo), AudioOutError> {
    open_cpal_stream_with_shared_err(device, source, dev_channel_mask, shared, None)
}

fn open_cpal_stream_with_shared_err(
    device: &cpal::Device,
    source: Arc<dyn PcmSource>,
    dev_channel_mask: Option<u32>,
    shared: Arc<Shared>,
    error_flag: Option<Arc<AtomicBool>>,
) -> Result<(cpal::Stream, OutputInfo), AudioOutError> {
    let supported = device
        .default_output_config()
        .map_err(|e| AudioOutError::Config(e.to_string()))?;
    let device_name = device
        .description()
        .map_or_else(|_| "(unknown device)".to_owned(), |d| d.name().to_owned());
    let format = supported.sample_format();
    let supported_buf = *supported.buffer_size();
    let mut config = supported.config();

    let dev_rate = config.sample_rate;
    let src_layout = source.channel_layout();
    let dev_layout = negotiate_endpoint_layout(config.channels, dev_channel_mask);
    let mut engine = Engine::new_with_layouts(
        Arc::clone(&source),
        dev_rate,
        config.channels,
        src_layout,
        dev_layout,
    )?;
    engine.set_end_fade_enabled(true);
    let info = OutputInfo {
        device_name,
        device_rate: dev_rate,
        device_channels: config.channels,
        sample_format: format.to_string(),
        source_rate: engine.source_rate(),
        resampling: engine.source_rate() != engine.device_rate(),
        spatial_audio: false,
    };

    // Request the minimum low-latency shared-mode buffer (~5 ms) and fall back to WASAPI's
    // default buffer if the driver rejects the fixed size.
    config.buffer_size = select_low_latency_buffer_size(supported_buf, dev_rate);
    let stream = match build_stream_for_format(
        device,
        format,
        &config,
        engine,
        Arc::clone(&shared),
        error_flag.clone(),
    ) {
        Ok(s) => s,
        Err(_) if !matches!(config.buffer_size, cpal::BufferSize::Default) => {
            config.buffer_size = cpal::BufferSize::Default;
            let mut fallback_engine = Engine::new_with_layouts(
                source,
                dev_rate,
                config.channels,
                src_layout,
                dev_layout,
            )?;
            fallback_engine.set_end_fade_enabled(true);
            build_stream_for_format(device, format, &config, fallback_engine, shared, error_flag)?
        }
        Err(err) => return Err(err),
    };
    stream
        .play()
        .map_err(|e| AudioOutError::Stream(e.to_string()))?;
    Ok((stream, info))
}

pub(crate) fn open_default_cpal_with_error_flag(
    source: Arc<dyn PcmSource>,
    hlouis_spatial: bool,
    shared: &Arc<Shared>,
    error_flag: Arc<AtomicBool>,
) -> Result<(cpal::Stream, OutputInfo), AudioOutError> {
    let host = cpal::default_host();
    let device = host
        .default_output_device()
        .ok_or(AudioOutError::NoDevice)?;
    let dev_mask = ffi::default_device_channel_mask();
    let source = StereoDownmixSource::wrap_if_multichannel(source);
    let (stream, mut info) = open_cpal_stream_with_shared_err(
        &device,
        source,
        dev_mask,
        Arc::clone(shared),
        Some(error_flag),
    )?;
    info.spatial_audio = hlouis_spatial;
    shared.set_live_output_info(info.clone());
    Ok((stream, info))
}

fn on_error(err: &cpal::Error) {
    // The control side observes failures through the clock stopping; log for diagnostics.
    eprintln!("audio-out: stream error: {err}");
}

fn build_f32(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    mut engine: Engine,
    shared: Arc<Shared>,
    error_flag: Option<Arc<AtomicBool>>,
) -> Result<cpal::Stream, AudioOutError> {
    let channels = u64::from(config.channels.max(1));
    device
        .build_output_stream(
            *config,
            move |data: &mut [f32], info: &cpal::OutputCallbackInfo| {
                let t0 = Instant::now();
                let now = shared.now_ns();
                engine.render(&shared, data, now, latency_ns(info));
                let busy = u64::try_from(t0.elapsed().as_nanos()).unwrap_or(u64::MAX);
                shared.record_callback(busy, data.len() as u64 / channels);
            },
            move |e| {
                if let Some(ref flag) = error_flag {
                    flag.store(true, Ordering::Release);
                }
                on_error(&e);
            },
            None,
        )
        .map_err(|e| AudioOutError::Stream(e.to_string()))
}

fn render_converted_buffer<T>(
    engine: &mut Engine,
    shared: &Shared,
    scratch: &mut Vec<f32>,
    ch_usize: usize,
    now: u64,
    lat: u64,
    data: &mut [T],
) where
    T: cpal::Sample + cpal::FromSample<f32>,
{
    let aligned_len = data.len() - (data.len() % ch_usize);
    if aligned_len == 0 {
        return;
    }
    if scratch.len() < aligned_len {
        scratch.resize(aligned_len, 0.0);
    }
    let buf = &mut scratch[..aligned_len];
    engine.render(shared, buf, now, lat);
    for (d, s) in data[..aligned_len].iter_mut().zip(buf.iter()) {
        *d = <T as cpal::Sample>::from_sample(*s);
    }
}

fn build_converted<T>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    mut engine: Engine,
    shared: Arc<Shared>,
    error_flag: Option<Arc<AtomicBool>>,
) -> Result<cpal::Stream, AudioOutError>
where
    T: cpal::SizedSample + cpal::FromSample<f32>,
{
    let channels = u64::from(config.channels.max(1));
    let ch_usize = usize::from(config.channels.max(1));
    let rate_usize = usize::try_from(config.sample_rate.max(48_000)).unwrap_or(48_000);
    // Pre-sized for 200 ms at device sample rate & channel count (minimum 8 ch); avoids heap
    // allocation on normal callbacks and preserves single-render ClockSnapshot coherence.
    let mut scratch = vec![0.0f32; (rate_usize / 5) * ch_usize.max(8)];
    device
        .build_output_stream(
            *config,
            move |data: &mut [T], info: &cpal::OutputCallbackInfo| {
                let t0 = Instant::now();
                let now = shared.now_ns();
                let lat = latency_ns(info);
                render_converted_buffer(
                    &mut engine,
                    &shared,
                    &mut scratch,
                    ch_usize,
                    now,
                    lat,
                    data,
                );
                let busy = u64::try_from(t0.elapsed().as_nanos()).unwrap_or(u64::MAX);
                shared.record_callback(busy, data.len() as u64 / channels);
            },
            move |e| {
                if let Some(ref flag) = error_flag {
                    flag.store(true, Ordering::Release);
                }
                on_error(&e);
            },
            None,
        )
        .map_err(|e| AudioOutError::Stream(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use audio_cache::{AudioCache, AudioCacheConfig};

    fn make_surround_source(
        sr: u32,
        frames: usize,
        layout: ChannelLayout,
        levels: DownmixLevels,
    ) -> Arc<dyn PcmSource> {
        let ch = layout.channels();
        let ch_usize = usize::from(ch);
        let cache =
            AudioCache::<i16>::new(AudioCacheConfig::new(sr, ch, frames as u64, 16 << 20)).unwrap();
        let mut block = Vec::with_capacity(frames * ch_usize);
        for f in 0..frames {
            let t = f as f64 / f64::from(sr);
            let tau = 2.0 * std::f64::consts::PI;
            #[allow(clippy::cast_possible_truncation)]
            {
                // Identical harmonic beds on paired L/R channels so L/R balance must be 0.000 dB,
                // strong center dialogue on FC (ch 2), and hot LFE (ch 3) that must stay excluded.
                let fl = (0.30 * (tau * 220.0 * t).sin() * 32_767.0) as i16;
                let fr = (0.30 * (tau * 220.0 * t).sin() * 32_767.0) as i16;
                let fc = (0.45 * (tau * 440.0 * t).sin() * 32_767.0) as i16;
                let lfe = (0.80 * (tau * 50.0 * t).sin() * 32_767.0) as i16;
                let sl = (0.20 * (tau * 660.0 * t).sin() * 32_767.0) as i16;
                let sr_s = (0.20 * (tau * 660.0 * t).sin() * 32_767.0) as i16;
                block.extend_from_slice(&[fl, fr, fc, lfe, sl, sr_s]);
                if ch_usize == 8 {
                    let bl = (0.15 * (tau * 550.0 * t).sin() * 32_767.0) as i16;
                    let br = (0.15 * (tau * 550.0 * t).sin() * 32_767.0) as i16;
                    block.extend_from_slice(&[bl, br]);
                }
            }
        }
        cache.put_block(0, block.into_boxed_slice()).unwrap();
        Arc::new(LayoutPcmSource::with_downmix(
            Arc::new(cache),
            layout,
            levels,
        ))
    }

    #[test]
    fn stereo_downmix_source_renders_identical_balanced_fl_fr_across_2ch_and_8ch_endpoints() {
        const SR: u32 = 48_000;
        const FRAMES: usize = 4_800;
        let eac3 = DownmixLevels {
            center_mix_level: 10.0f32.powf(-4.5 / 20.0),
            surround_mix_level: 0.5,
            lfe_mix_level: 0.0,
        };

        for layout in [
            ChannelLayout::Layout5Point1Side,
            ChannelLayout::Layout5Point1,
            ChannelLayout::Layout7Point1,
        ] {
            for levels in [DownmixLevels::default(), eac3] {
                let raw_src = make_surround_source(SR, FRAMES, layout, levels);
                let wrapped = StereoDownmixSource::wrap_if_multichannel(Arc::clone(&raw_src));
                assert_eq!(wrapped.channels(), 2);
                assert_eq!(wrapped.channel_layout(), ChannelLayout::Stereo);

                // Direct 2ch endpoint (Spatial Off on 2ch speaker) vs 8ch 7.1 virtual bed
                // (Dolby Atmos for Speakers exposing 8ch shared-mode WASAPI format).
                let mut dev2 = OfflineRenderer::new_with_layouts(
                    Arc::clone(&raw_src),
                    SR,
                    2,
                    layout,
                    ChannelLayout::Stereo,
                )
                .unwrap();
                let mut dev8 = OfflineRenderer::new_with_layouts(
                    Arc::clone(&wrapped),
                    SR,
                    8,
                    wrapped.channel_layout(),
                    ChannelLayout::Layout7Point1,
                )
                .unwrap();
                dev2.play(0, FRAMES as u64);
                dev8.play(0, FRAMES as u64);

                let mut out2 = vec![0.0f32; FRAMES * 2];
                let mut out8 = vec![0.0f32; FRAMES * 8];
                dev2.render(&mut out2);
                dev8.render(&mut out8);

                let (mut l2_sq, mut r2_sq, mut l8_sq, mut r8_sq) = (0.0f64, 0.0f64, 0.0f64, 0.0f64);
                for f in 0..FRAMES {
                    let l2 = out2[f * 2];
                    let r2 = out2[f * 2 + 1];
                    let l8 = out8[f * 8];
                    let r8 = out8[f * 8 + 1];
                    assert!(
                        (l8 - l2).abs() < 1e-6 && (r8 - r2).abs() < 1e-6,
                        "{layout:?} frame {f} diverged: 2ch=({l2},{r2}) vs 8ch=({l8},{r8})"
                    );
                    assert_eq!(&out8[f * 8 + 2..f * 8 + 8], &[0.0; 6]);
                    l2_sq += f64::from(l2) * f64::from(l2);
                    r2_sq += f64::from(r2) * f64::from(r2);
                    l8_sq += f64::from(l8) * f64::from(l8);
                    r8_sq += f64::from(r8) * f64::from(r8);
                }

                let rms2 = (f64::midpoint(l2_sq, r2_sq) / FRAMES as f64).sqrt();
                let rms8 = (f64::midpoint(l8_sq, r8_sq) / FRAMES as f64).sqrt();
                let diff_db = 20.0 * (rms8 / rms2).log10().abs();
                let lr8_db = 20.0 * (l8_sq.sqrt() / r8_sq.sqrt()).log10().abs();
                assert!(
                    diff_db < 1e-4,
                    "{layout:?} 2ch vs 8ch loudness diff {diff_db} dB"
                );
                assert!(lr8_db < 1e-4, "{layout:?} L/R imbalance {lr8_db} dB");
            }
        }

        // Stereo and Mono sources must pass through unwrapped with 0 overhead.
        let mono_src = Arc::new(
            AudioCache::<i16>::new(AudioCacheConfig::new(SR, 1, FRAMES as u64, 1 << 20)).unwrap(),
        ) as Arc<dyn PcmSource>;
        assert_eq!(
            StereoDownmixSource::wrap_if_multichannel(Arc::clone(&mono_src)).channels(),
            1
        );
        let stereo_src = Arc::new(
            AudioCache::<i16>::new(AudioCacheConfig::new(SR, 2, FRAMES as u64, 1 << 20)).unwrap(),
        ) as Arc<dyn PcmSource>;
        assert_eq!(
            StereoDownmixSource::wrap_if_multichannel(Arc::clone(&stereo_src)).channels(),
            2
        );
    }

    #[test]
    fn stereo_downmix_source_chunks_exceeding_stack_window_and_handles_short_reads() {
        const SR: u32 = 48_000;
        const FRAMES: usize = 1_500;
        let src = make_surround_source(
            SR,
            FRAMES,
            ChannelLayout::Layout5Point1Side,
            DownmixLevels::default(),
        );
        let wrapped = StereoDownmixSource::wrap_if_multichannel(Arc::clone(&src));
        let mut out = vec![0.0f32; 2_000 * 2];
        let got = wrapped.read_f32(0, &mut out);
        assert_eq!(got, 1_500);
        assert!(out[..1_500 * 2].iter().any(|&v| v.abs() > 0.01));
    }

    fn build_symmetric_51_source(sr: u32, frames: usize) -> Arc<dyn PcmSource> {
        let cache =
            AudioCache::<i16>::new(AudioCacheConfig::new(sr, 6, frames as u64, 1 << 20)).unwrap();
        let mut block = vec![0i16; 65_536 * 6];
        for f in 0..frames {
            let phase = (2.0 * std::f32::consts::PI * 440.0 * f as f32 / sr as f32).sin();
            #[allow(clippy::cast_possible_truncation)]
            let center = (phase * 12_000.0).round() as i16;
            block[f * 6] = center / 2;
            block[f * 6 + 1] = center / 2;
            block[f * 6 + 2] = center;
        }
        cache.put_block(0, block.into_boxed_slice()).unwrap();
        Arc::new(LayoutPcmSource::new(
            cache,
            ChannelLayout::Layout5Point1Side,
        ))
    }

    fn build_asymmetric_51_source(sr: u32, frames: usize) -> Arc<dyn PcmSource> {
        let cache =
            AudioCache::<i16>::new(AudioCacheConfig::new(sr, 6, frames as u64, 1 << 20)).unwrap();
        let mut block = vec![0i16; 65_536 * 6];
        let max_s = f32::from(i16::MAX);
        for f in 0..frames {
            let phase = (2.0 * std::f32::consts::PI * 330.0 * f as f32 / sr as f32).sin();
            #[allow(clippy::cast_possible_truncation)]
            {
                block[f * 6] = (phase * max_s) as i16;
                block[f * 6 + 1] = (phase * 0.2 * max_s) as i16;
                block[f * 6 + 2] = (phase * max_s) as i16;
                block[f * 6 + 4] = (phase * max_s) as i16;
                block[f * 6 + 5] = (phase * 0.2 * max_s) as i16;
            }
        }
        cache.put_block(0, block.into_boxed_slice()).unwrap();
        Arc::new(LayoutPcmSource::new(
            cache,
            ChannelLayout::Layout5Point1Side,
        ))
    }

    #[test]
    fn calibrated_surround_downmix_preserves_mid_compresses_asymmetry_and_never_clips() {
        const SR: u32 = 48_000;
        const FRAMES: usize = 2_048;

        let sym_src = build_symmetric_51_source(SR, FRAMES);
        let raw_stereo = StereoDownmixSource::wrap_if_multichannel(Arc::clone(&sym_src));
        let cal_unity = CalibratedSurroundDownmixSource::wrap(Arc::clone(&sym_src), 1.0);
        let cal_trim = CalibratedSurroundDownmixSource::wrap(sym_src, SURROUND_WASAPI_TRIM);

        let mut buf_raw = vec![0.0f32; FRAMES * 2];
        let mut buf_unity = vec![0.0f32; FRAMES * 2];
        let mut buf_trim = vec![0.0f32; FRAMES * 2];
        assert_eq!(raw_stereo.read_f32(0, &mut buf_raw), FRAMES);
        assert_eq!(cal_unity.read_f32(0, &mut buf_unity), FRAMES);
        assert_eq!(cal_trim.read_f32(0, &mut buf_trim), FRAMES);

        for f in 0..FRAMES {
            assert!((buf_unity[f * 2] - buf_raw[f * 2]).abs() < 1e-6);
            assert!((buf_unity[f * 2 + 1] - buf_raw[f * 2 + 1]).abs() < 1e-6);
            assert!((buf_trim[f * 2] - buf_raw[f * 2] * SURROUND_WASAPI_TRIM).abs() < 1e-6);
            assert!((buf_trim[f * 2] - buf_trim[f * 2 + 1]).abs() < 1e-6);
        }

        let asym_src = build_asymmetric_51_source(SR, FRAMES);
        let cal_asym =
            CalibratedSurroundDownmixSource::wrap(Arc::clone(&asym_src), SURROUND_WASAPI_TRIM);
        let raw_asym = StereoDownmixSource::wrap_if_multichannel(asym_src);
        assert_eq!(raw_asym.read_f32(0, &mut buf_raw), FRAMES);
        assert_eq!(cal_asym.read_f32(0, &mut buf_trim), FRAMES);

        let raw_diff: f32 = buf_raw
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| (c[0] - c[1]).abs())
            .sum();
        let cal_diff: f32 = buf_trim
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| (c[0] - c[1]).abs())
            .sum();
        assert!(cal_diff < raw_diff * 0.20, "expected compressed L/R delta");
        assert!(
            buf_trim
                .iter()
                .all(|v| v.abs() <= SURROUND_WASAPI_TRIM + 1e-6)
        );

        let mono = Arc::new(
            AudioCache::<i16>::new(AudioCacheConfig::new(SR, 1, FRAMES as u64, 1 << 20)).unwrap(),
        ) as Arc<dyn PcmSource>;
        assert_eq!(
            CalibratedSurroundDownmixSource::wrap(mono, SURROUND_WASAPI_TRIM).channels(),
            1
        );
        let stereo = Arc::new(
            AudioCache::<i16>::new(AudioCacheConfig::new(SR, 2, FRAMES as u64, 1 << 20)).unwrap(),
        ) as Arc<dyn PcmSource>;
        assert_eq!(
            CalibratedSurroundDownmixSource::wrap(stereo, SURROUND_WASAPI_TRIM).channels(),
            2
        );
    }

    #[test]
    fn spatial_stereo_source_preserves_mid_scales_side_and_never_clips() {
        const SR: u32 = 48_000;
        const FRAMES: usize = 1_024;

        let cache =
            AudioCache::<i16>::new(AudioCacheConfig::new(SR, 2, FRAMES as u64, 1 << 20)).unwrap();
        let mut block = vec![0i16; 65_536 * 2];
        let max_s = f32::from(i16::MAX);
        for f in 0..FRAMES {
            let s = (2.0 * std::f32::consts::PI * 440.0 * f as f32 / SR as f32).sin();
            #[allow(clippy::cast_possible_truncation)]
            if f < FRAMES / 2 {
                // First half: pure centered mono (`L == R`), mid must stay 1.000x exact.
                let v = (s * 12_000.0).round() as i16;
                block[f * 2] = v;
                block[f * 2 + 1] = v;
            } else {
                // Second half: extreme asymmetric full-scale `L != R`.
                block[f * 2] = (s * max_s) as i16;
                block[f * 2 + 1] = -(s * max_s * 0.5) as i16;
            }
        }
        cache.put_block(0, block.into_boxed_slice()).unwrap();
        let raw: Arc<dyn PcmSource> = Arc::new(LayoutPcmSource::new(cache, ChannelLayout::Stereo));
        let shaped = SpatialStereoSource::wrap(Arc::clone(&raw));

        let mut buf_raw = vec![0.0f32; FRAMES * 2];
        let mut buf_shaped = vec![0.0f32; FRAMES * 2];
        assert_eq!(raw.read_f32(0, &mut buf_raw), FRAMES);
        assert_eq!(shaped.read_f32(0, &mut buf_shaped), FRAMES);

        // Mono/Mid exact preservation.
        for f in 0..(FRAMES / 2) {
            assert!((buf_shaped[f * 2] - buf_raw[f * 2]).abs() < 1e-6);
            assert!((buf_shaped[f * 2 + 1] - buf_raw[f * 2 + 1]).abs() < 1e-6);
        }
        // Asymmetric region: Mid preserved cleanly, Side scaled by `SPATIAL_STEREO_SIDE_GAIN` (0.25), zero clipping.
        for f in (FRAMES / 2)..FRAMES {
            let mid_raw = f32::midpoint(buf_raw[f * 2], buf_raw[f * 2 + 1]);
            let mid_shaped = f32::midpoint(buf_shaped[f * 2], buf_shaped[f * 2 + 1]);
            let side_raw = 0.5 * (buf_raw[f * 2] - buf_raw[f * 2 + 1]);
            let side_shaped = 0.5 * (buf_shaped[f * 2] - buf_shaped[f * 2 + 1]);
            assert!((mid_shaped - mid_raw).abs() < 1e-6);
            assert!((side_shaped - side_raw * SPATIAL_STEREO_SIDE_GAIN).abs() < 1e-6);
            assert!(buf_shaped[f * 2].abs() <= 1.0 && buf_shaped[f * 2 + 1].abs() <= 1.0);
        }

        // Mono is left unwrapped.
        let mono = Arc::new(
            AudioCache::<i16>::new(AudioCacheConfig::new(SR, 1, FRAMES as u64, 1 << 20)).unwrap(),
        ) as Arc<dyn PcmSource>;
        assert_eq!(SpatialStereoSource::wrap(mono).channels(), 1);
    }

    #[test]
    fn audio_out_fix3_calibration_constants_keep_headroom_and_side_attenuation() {
        assert!((SURROUND_WASAPI_TRIM - 0.87).abs() < 1e-6);
        assert!((SURROUND_SPATIAL_BED_GAIN - 1.245).abs() < 1e-6);
        assert!((SURROUND_SIDE_CROSSFEED - 0.15).abs() < 1e-6);
        assert!((SPATIAL_STEREO_SIDE_GAIN - 0.25).abs() < 1e-6);
        assert!((SPATIAL_STEREO_BED_GAIN - 1.22).abs() < 1e-6);

        // Full-scale opposite polarity input stays strictly unclipped under spatial side gain.
        let mut lr = [-1.0f32, 1.0, 1.0, -1.0];
        apply_mid_side_shaping(&mut lr, SPATIAL_STEREO_SIDE_GAIN, 1.0);
        assert!((lr[0] + SPATIAL_STEREO_SIDE_GAIN).abs() < 1e-6);
        assert!((lr[1] - SPATIAL_STEREO_SIDE_GAIN).abs() < 1e-6);
        assert!(lr.iter().all(|v| v.abs() <= 1.0));
    }

    #[test]
    fn spatial_audio_routing_applies_to_stereo_and_surround_and_skips_mono() {
        let auto = OutputOptions::from_mode(SpatialMode::Auto);
        let system = OutputOptions::from_mode(SpatialMode::System);
        let hlouis = OutputOptions::from_mode(SpatialMode::HLouis);
        let off = OutputOptions::from_mode(SpatialMode::Off);
        let legacy_off = OutputOptions {
            spatial_audio: false,
            spatial_mode: SpatialMode::Auto,
        };

        for mode in [auto, system] {
            assert!(!should_use_spatial_audio(mode, 0));
            assert!(!should_use_spatial_audio(mode, 1));
            assert!(should_use_spatial_audio(mode, 2));
            assert!(should_use_spatial_audio(mode, 6));
            assert!(should_use_spatial_audio(mode, 8));
        }

        // HLouis skips OS ISpatialAudioClient (uses pure-Rust HLouisSpatialSource on WASAPI/CPAL).
        for mode in [hlouis, off, legacy_off] {
            assert!(!should_use_spatial_audio(mode, 1));
            assert!(!should_use_spatial_audio(mode, 2));
            assert!(!should_use_spatial_audio(mode, 6));
        }
    }

    #[test]
    fn wasapi_fallback_source_calibrates_stereo_only_when_spatial_enabled() {
        const SR: u32 = 48_000;
        const FRAMES: usize = 64;

        let make_stereo = || -> Arc<dyn PcmSource> {
            let cache =
                AudioCache::<i16>::new(AudioCacheConfig::new(SR, 2, FRAMES as u64, 1 << 20))
                    .unwrap();
            let mut block = vec![0i16; 65_536 * 2];
            block[0] = 10_000;
            block[1] = 10_000;
            cache.put_block(0, block.into_boxed_slice()).unwrap();
            Arc::new(LayoutPcmSource::new(cache, ChannelLayout::Stereo))
        };

        let system = OutputOptions::from_mode(SpatialMode::System);
        let off = OutputOptions::from_mode(SpatialMode::Off);
        let legacy_off = OutputOptions {
            spatial_audio: false,
            spatial_mode: SpatialMode::HLouis,
        };

        // Spatial Sound ON -> 2-ch WASAPI fallback uses WasapiSpatialStereoSource (0.832 trim).
        let fb_on = select_wasapi_fallback_source(make_stereo(), system, || true);
        let mut out_on = [0.0f32; 2];
        assert_eq!(fb_on.read_f32(0, &mut out_on), 1);
        assert!((out_on[0] - (10_000.0 / 32_768.0) * WASAPI_SPATIAL_STEREO_TRIM).abs() < 1e-6);

        // System mode + Spatial Sound OFF -> 2-ch WASAPI passes through at 1.0 unity.
        let fb_off = select_wasapi_fallback_source(make_stereo(), system, || false);
        let mut out_off = [0.0f32; 2];
        assert_eq!(fb_off.read_f32(0, &mut out_off), 1);
        assert!((out_off[0] - (10_000.0 / 32_768.0)).abs() < 1e-6);

        // Option Off or spatial_audio=false -> never invokes spatial probe, stays at 1.0 unity.
        for opt in [off, legacy_off] {
            let fb_opt_off = select_wasapi_fallback_source(make_stereo(), opt, || {
                panic!("spatial probe must not run when spatial audio is disabled")
            });
            let mut out_opt_off = [0.0f32; 2];
            assert_eq!(fb_opt_off.read_f32(0, &mut out_opt_off), 1);
            assert!((out_opt_off[0] - (10_000.0 / 32_768.0)).abs() < 1e-6);
        }
    }

    #[test]
    fn spatial_mode_routing_covers_all_four_modes_across_mono_stereo_surround() {
        const SR: u32 = 48_000;
        const FRAMES: usize = 64;

        let make_mono = || -> Arc<dyn PcmSource> {
            let cache =
                AudioCache::<i16>::new(AudioCacheConfig::new(SR, 1, FRAMES as u64, 1 << 20))
                    .unwrap();
            let mut block = vec![0i16; 65_536];
            block[0] = 12_000;
            cache.put_block(0, block.into_boxed_slice()).unwrap();
            Arc::new(LayoutPcmSource::new(cache, ChannelLayout::Mono))
        };
        let make_stereo = || -> Arc<dyn PcmSource> {
            let cache =
                AudioCache::<i16>::new(AudioCacheConfig::new(SR, 2, FRAMES as u64, 1 << 20))
                    .unwrap();
            let mut block = vec![0i16; 65_536 * 2];
            block[0] = 12_000;
            block[1] = 8_000;
            cache.put_block(0, block.into_boxed_slice()).unwrap();
            Arc::new(LayoutPcmSource::new(cache, ChannelLayout::Stereo))
        };
        let make_51 = || -> Arc<dyn PcmSource> {
            let cache =
                AudioCache::<i16>::new(AudioCacheConfig::new(SR, 6, FRAMES as u64, 1 << 20))
                    .unwrap();
            let mut block = vec![0i16; 65_536 * 6];
            block[4] = 12_000; // SL
            cache.put_block(0, block.into_boxed_slice()).unwrap();
            Arc::new(LayoutPcmSource::new(
                cache,
                ChannelLayout::Layout5Point1Side,
            ))
        };

        // Mono always stays raw 1-channel regardless of mode.
        for mode in [
            SpatialMode::Auto,
            SpatialMode::System,
            SpatialMode::HLouis,
            SpatialMode::Off,
        ] {
            let raw = make_mono();
            let (chosen, hlouis_active) = select_wasapi_fallback_source_with_kind(
                Arc::clone(&raw),
                OutputOptions::from_mode(mode),
                || false,
            );
            assert!(!hlouis_active);
            assert_eq!(chosen.channels(), 1);
            assert!(Arc::ptr_eq(&chosen, &raw));
        }

        // Auto + OS off -> activates HLouisSpatialSource for stereo and surround.
        let (auto_st, auto_st_hl) = select_wasapi_fallback_source_with_kind(
            make_stereo(),
            OutputOptions::from_mode(SpatialMode::Auto),
            || false,
        );
        assert!(auto_st_hl);
        assert_eq!(auto_st.channels(), 2);

        let (auto_51, auto_51_hl) = select_wasapi_fallback_source_with_kind(
            make_51(),
            OutputOptions::from_mode(SpatialMode::Auto),
            || false,
        );
        assert!(auto_51_hl);
        assert_eq!(auto_51.channels(), 2);

        // Auto + OS on -> avoids double HRTF by using OS calibration / downmix.
        let (_auto_on_st, auto_on_hl) = select_wasapi_fallback_source_with_kind(
            make_stereo(),
            OutputOptions::from_mode(SpatialMode::Auto),
            || true,
        );
        assert!(!auto_on_hl);

        // HLouis always wraps >= 2 ch and applies -1 dB guard when OS spatial endpoint is active.
        let (hl_no_os, hl1) = select_wasapi_fallback_source_with_kind(
            make_stereo(),
            OutputOptions::from_mode(SpatialMode::HLouis),
            || false,
        );
        let (hl_with_os, hl2) = select_wasapi_fallback_source_with_kind(
            make_stereo(),
            OutputOptions::from_mode(SpatialMode::HLouis),
            || true,
        );
        assert!(hl1 && hl2);
        let mut buf_no_os = [0.0f32; 2];
        let mut buf_with_os = [0.0f32; 2];
        assert_eq!(hl_no_os.read_f32(0, &mut buf_no_os), 1);
        assert_eq!(hl_with_os.read_f32(0, &mut buf_with_os), 1);
        assert!(buf_with_os[0].abs() < buf_no_os[0].abs());

        // Off on 5.1 produces CalibratedSurroundDownmixSource without HLouis.
        let (off_51, off_51_hl) = select_wasapi_fallback_source_with_kind(
            make_51(),
            OutputOptions::from_mode(SpatialMode::Off),
            || panic!("probe must not run in SpatialMode::Off"),
        );
        assert!(!off_51_hl);
        assert_eq!(off_51.channels(), 2);
    }

    #[test]
    fn wasapi_spatial_stereo_source_applies_mid_side_shaping_and_trim_without_wrapping_mono() {
        const SR: u32 = 48_000;
        const FRAMES: usize = 1_024;

        assert!((WASAPI_SPATIAL_STEREO_SIDE_SCALE - 0.60).abs() < 1e-6);
        assert!((WASAPI_SPATIAL_STEREO_TRIM - 0.832).abs() < 1e-6);

        let cache =
            AudioCache::<i16>::new(AudioCacheConfig::new(SR, 2, FRAMES as u64, 1 << 20)).unwrap();
        let mut block = vec![0i16; 65_536 * 2];
        let max_s = f32::from(i16::MAX);
        for f in 0..FRAMES {
            let s = (2.0 * std::f32::consts::PI * 440.0 * f as f32 / SR as f32).sin();
            #[allow(clippy::cast_possible_truncation)]
            if f < FRAMES / 2 {
                let v = (s * 12_000.0).round() as i16;
                block[f * 2] = v;
                block[f * 2 + 1] = v;
            } else {
                block[f * 2] = (s * max_s) as i16;
                block[f * 2 + 1] = -(s * max_s * 0.5) as i16;
            }
        }
        cache.put_block(0, block.into_boxed_slice()).unwrap();
        let raw: Arc<dyn PcmSource> = Arc::new(LayoutPcmSource::new(cache, ChannelLayout::Stereo));
        let shaped = WasapiSpatialStereoSource::wrap(Arc::clone(&raw));

        let mut buf_raw = vec![0.0f32; FRAMES * 2];
        let mut buf_shaped = vec![0.0f32; FRAMES * 2];
        assert_eq!(raw.read_f32(0, &mut buf_raw), FRAMES);
        assert_eq!(shaped.read_f32(0, &mut buf_shaped), FRAMES);

        // Centered mono content (`L == R`) keeps exact `WASAPI_SPATIAL_STEREO_TRIM` ratio.
        for f in 0..(FRAMES / 2) {
            let want = buf_raw[f * 2] * WASAPI_SPATIAL_STEREO_TRIM;
            assert!((buf_shaped[f * 2] - want).abs() < 1e-6);
            assert!((buf_shaped[f * 2 + 1] - want).abs() < 1e-6);
        }
        // Asymmetric stereo compresses Side by `0.60` while trimming overall loudness by `0.832`.
        for f in (FRAMES / 2)..FRAMES {
            let mid_raw = f32::midpoint(buf_raw[f * 2], buf_raw[f * 2 + 1]);
            let mid_shaped = f32::midpoint(buf_shaped[f * 2], buf_shaped[f * 2 + 1]);
            let side_raw = 0.5 * (buf_raw[f * 2] - buf_raw[f * 2 + 1]);
            let side_shaped = 0.5 * (buf_shaped[f * 2] - buf_shaped[f * 2 + 1]);
            assert!((mid_shaped - mid_raw * WASAPI_SPATIAL_STEREO_TRIM).abs() < 1e-6);
            assert!(
                (side_shaped
                    - side_raw * WASAPI_SPATIAL_STEREO_SIDE_SCALE * WASAPI_SPATIAL_STEREO_TRIM)
                    .abs()
                    < 1e-6
            );
            assert!(buf_shaped[f * 2].abs() <= WASAPI_SPATIAL_STEREO_TRIM + 1e-6);
            assert!(buf_shaped[f * 2 + 1].abs() <= WASAPI_SPATIAL_STEREO_TRIM + 1e-6);
        }

        // Mono source passes through completely unwrapped (`channels() == 1`, unity gain).
        let mono_cache =
            AudioCache::<i16>::new(AudioCacheConfig::new(SR, 1, FRAMES as u64, 1 << 20)).unwrap();
        let mut mono_blk = vec![0i16; 65_536];
        mono_blk[0] = 10_000;
        mono_blk[1] = -20_000;
        mono_cache
            .put_block(0, mono_blk.into_boxed_slice())
            .unwrap();
        let mono: Arc<dyn PcmSource> =
            Arc::new(LayoutPcmSource::new(mono_cache, ChannelLayout::Mono));
        let wrapped_mono = WasapiSpatialStereoSource::wrap(Arc::clone(&mono));
        assert_eq!(wrapped_mono.channels(), 1);
        let mut mono_out = [0.0f32; 4];
        assert_eq!(wrapped_mono.read_f32(0, &mut mono_out), 4);
        assert!((mono_out[0] - 10_000.0 / 32_768.0).abs() < 1e-6);
        assert!((mono_out[1] + 20_000.0 / 32_768.0).abs() < 1e-6);

        // Endpoint probe never panics on headless or live hosts.
        let _ = ffi::is_spatial_audio_enabled();
    }

    #[test]
    fn build_converted_192khz_i16_single_render_preserves_snapshot_and_resizes_if_needed() {
        let rate = 192_000u32;
        let ch = 2u16;
        let ch_usize = usize::from(ch);
        let frames = u64::from(rate);
        let cache =
            AudioCache::<i16>::new(AudioCacheConfig::new(rate, ch, frames, 16 << 20)).unwrap();
        let bf = cache.config().block_frames;
        for b in 0..usize::try_from(frames).unwrap().div_ceil(bf) {
            let n = bf.min(usize::try_from(frames).unwrap() - b * bf);
            let mut blk = vec![0i16; n * ch_usize];
            for i in 0..n {
                blk[i * 2] = 16_000;
                blk[i * 2 + 1] = -16_000;
            }
            cache.put_block(b, blk.into_boxed_slice()).unwrap();
        }
        let src: Arc<dyn PcmSource> = Arc::new(LayoutPcmSource::new(cache, ChannelLayout::Stereo));
        let mut engine = Engine::new(src, rate, ch).unwrap();
        let shared = Shared::new();
        shared.play(0, frames);

        // Callback buffer >200 ms at 192 kHz (0.25 s = 48_000 frames) with initial 200 ms scratch:
        // must resize once and invoke engine.render ONCE so ClockSnapshot.buffer equals 48_000.
        let mut scratch = vec![0.0f32; (rate as usize / 5) * ch_usize.max(8)];
        let cb_frames = (rate as usize) / 4;
        let mut out_i16 = vec![0i16; cb_frames * ch_usize];
        render_converted_buffer(
            &mut engine,
            &shared,
            &mut scratch,
            ch_usize,
            1_000_000,
            5_000_000,
            &mut out_i16,
        );
        let snap = shared.snapshot();
        assert_eq!(snap.buffer, cb_frames as u64);
        assert_eq!(snap.emitted, 0);
        assert!(out_i16[0] > 10_000 && out_i16[1] < -10_000);
        assert!(out_i16[out_i16.len() - 2] > 10_000);

        render_converted_buffer(
            &mut engine,
            &shared,
            &mut scratch,
            ch_usize,
            1_250_000_000,
            5_000_000,
            &mut out_i16,
        );
        let snap2 = shared.snapshot();
        assert_eq!(snap2.emitted, cb_frames as u64);
        assert_eq!(snap2.buffer, cb_frames as u64);
    }

    #[test]
    fn position_and_is_playing_read_consistent_command_state() {
        let shared = Arc::new(Shared::new());
        let stopped_at = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let done = Arc::new(AtomicBool::new(false));
        let w_shared = Arc::clone(&shared);
        let w_done = Arc::clone(&done);
        let writer = std::thread::spawn(move || {
            for i in 1u64..8_000 {
                let start = i * 1_000;
                w_shared.play(start, start + 500);
            }
            w_done.store(true, Ordering::Release);
        });
        while !done.load(Ordering::Acquire) {
            let pos = position_f64_from_shared(&shared, &stopped_at, 48_000, 48_000);
            assert!(pos.is_finite() && pos >= 0.0);
            let _playing = is_playing_from_shared(&shared, &stopped_at, 48_000, 48_000);
        }
        writer.join().unwrap();
    }

    #[test]
    fn w14_p2_playback_trigger_stop_updates_stopped_at_to_current_position() {
        let shared = Arc::new(Shared::new());
        let stopped_at = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let source = make_surround_source(
            48_000,
            64,
            ChannelLayout::Layout5Point1Side,
            DownmixLevels::default(),
        );
        let trigger = PlaybackTrigger {
            shared: Arc::clone(&shared),
            source,
            stopped_at: Arc::clone(&stopped_at),
            src_rate: 48_000,
            dev_rate: 48_000,
        };
        trigger.play(1_000, 50_000);
        let (seq, _, _, _) = shared.command_state();
        shared.publish(&engine::ClockSnapshot {
            seq,
            end_seq: 0,
            start: 1_000,
            end: 50_000,
            total_frames: 50_000,
            emitted: 4_800,
            buffer: 480,
            target: 49_000,
            src_pos_at_cb: 4_800.0,
            buffer_src_frames: 480.0,
            speed: 1.0,
            prev_speed: 1.0,
            speed_change_audible_ns: 0,
            speed_change_src_pos: 0.0,
            stretcher_latency_frames: 0,
            cb_ns: shared.now_ns(),
            latency_ns: 0,
            playing: true,
        });
        trigger.stop();
        let pos = position_f64_from_shared(&shared, &stopped_at, 48_000, 48_000);
        assert!(
            (4_000.0..=4_900.0).contains(&pos),
            "PlaybackTrigger::stop must freeze stopped_at near active playback pos (got {pos})"
        );
    }

    #[test]
    fn offline_shared_clears_is_playing_and_respects_dynamic_output_info() {
        let shared = Arc::new(Shared::new());
        let stopped_at = Arc::new(std::sync::atomic::AtomicU64::new(0));
        shared.play(0, 48_000);
        assert!(is_playing_from_shared(&shared, &stopped_at, 48_000, 48_000));

        // Disconnect sets offline state -> UI must stop polling is_playing().
        shared.set_offline(true);
        assert!(!is_playing_from_shared(
            &shared,
            &stopped_at,
            48_000,
            48_000
        ));

        // Reconnect updates OutputInfo + rate and clears offline flag.
        shared.set_live_output_info(OutputInfo {
            device_name: "USB DAC".to_owned(),
            device_rate: 96_000,
            device_channels: 2,
            sample_format: "f32".to_owned(),
            source_rate: 48_000,
            resampling: true,
            spatial_audio: false,
        });
        shared.set_offline(false);
        assert!(is_playing_from_shared(&shared, &stopped_at, 48_000, 48_000));
        assert_eq!(shared.live_dev_rate(48_000), 96_000);
        assert_eq!(
            shared.live_output_info().expect("live info").device_name,
            "USB DAC"
        );
    }

    #[test]
    fn set_end_extending_near_boundary_keeps_is_playing_until_total_frames() {
        let shared = Arc::new(Shared::new());
        let stopped_at = Arc::new(std::sync::atomic::AtomicU64::new(0));
        shared.play(0, 48_000);
        let (seq, end_seq, _, _, _) = shared.command_state_with_end_seq();
        // Playback is within 0.25 frames of initial `end == 48_000`.
        shared.publish(&engine::ClockSnapshot {
            seq,
            end_seq,
            start: 0,
            end: 48_000,
            total_frames: 120_000,
            emitted: 47_999,
            buffer: 480,
            target: 48_000,
            src_pos_at_cb: 47_999.75,
            buffer_src_frames: 480.0,
            speed: 1.0,
            prev_speed: 1.0,
            speed_change_audible_ns: 0,
            speed_change_src_pos: 0.0,
            stretcher_latency_frames: 0,
            cb_ns: shared.now_ns(),
            latency_ns: 0,
            playing: true,
        });
        assert!(!is_playing_from_shared(
            &shared,
            &stopped_at,
            48_000,
            48_000
        ));

        // Extending `end` before Engine runs its next callback must keep `is_playing() == true`.
        shared.set_end(96_000);
        assert!(
            is_playing_from_shared(&shared, &stopped_at, 48_000, 48_000),
            "extending end near boundary must not drop is_playing() to false before Engine syncs end_seq"
        );

        // Extending past total_frames still respects the total_frames clamp.
        let mut snap = shared.snapshot();
        snap.end = 120_000;
        snap.end_seq = shared.command_state_with_end_seq().1;
        snap.src_pos_at_cb = 119_999.8;
        shared.publish(&snap);
        shared.set_end(500_000);
        assert!(
            !is_playing_from_shared(&shared, &stopped_at, 48_000, 48_000),
            "extending past total_frames must still respect total_frames clamp"
        );
    }

    #[test]
    fn natural_eof_returns_snap_end_while_manual_stop_keeps_stopped_at() {
        let shared = Arc::new(Shared::new());
        let stopped_at = Arc::new(std::sync::atomic::AtomicU64::new(12_345));
        shared.play(1_000, 48_000);
        let (seq, end_seq, _, _, _) = shared.command_state_with_end_seq();
        // Engine finished naturally (`playing == false`, `play_req == true`).
        shared.publish(&engine::ClockSnapshot {
            seq,
            end_seq,
            start: 1_000,
            end: 48_000,
            total_frames: 100_000,
            emitted: 47_000,
            buffer: 480,
            target: 47_000,
            src_pos_at_cb: 48_000.0,
            buffer_src_frames: 0.0,
            speed: 1.0,
            prev_speed: 1.0,
            speed_change_audible_ns: 0,
            speed_change_src_pos: 0.0,
            stretcher_latency_frames: 0,
            cb_ns: shared.now_ns(),
            latency_ns: 0,
            playing: false,
        });
        assert!(!is_playing_from_shared(
            &shared,
            &stopped_at,
            48_000,
            48_000
        ));
        assert_eq!(
            position_f64_from_shared(&shared, &stopped_at, 48_000, 48_000),
            48_000.0,
            "natural EOF must return snap.end"
        );

        // Manual stop must still return frozen `stopped_at`.
        stopped_at.store(22_222, Ordering::Relaxed);
        shared.stop();
        let (stop_seq, stop_end_seq, _, _, _) = shared.command_state_with_end_seq();
        shared.publish(&engine::ClockSnapshot {
            seq: stop_seq,
            end_seq: stop_end_seq,
            start: 1_000,
            end: 48_000,
            total_frames: 100_000,
            emitted: 22_000,
            buffer: 480,
            target: 47_000,
            src_pos_at_cb: 22_222.0,
            buffer_src_frames: 0.0,
            speed: 1.0,
            prev_speed: 1.0,
            speed_change_audible_ns: 0,
            speed_change_src_pos: 0.0,
            stretcher_latency_frames: 0,
            cb_ns: shared.now_ns(),
            latency_ns: 0,
            playing: false,
        });
        assert_eq!(
            position_f64_from_shared(&shared, &stopped_at, 48_000, 48_000),
            22_222.0,
            "manual stop must keep frozen stopped_at"
        );
    }

    #[test]
    fn b29_playback_trigger_primes_prefetch_ring_on_seek_miss_without_onset_silence() {
        struct ToneSource {
            total: u64,
        }
        impl PcmSource for ToneSource {
            fn sample_rate(&self) -> u32 {
                48_000
            }
            fn channels(&self) -> u16 {
                2
            }
            fn total_frames(&self) -> u64 {
                self.total
            }
            fn read_f32(&self, start_frame: u64, out: &mut [f32]) -> usize {
                let req = out.len() / 2;
                let avail = usize::try_from(self.total.saturating_sub(start_frame))
                    .unwrap_or(req)
                    .min(req);
                for i in 0..avail {
                    out[i * 2] = 0.75;
                    out[i * 2 + 1] = -0.75;
                }
                avail
            }
        }

        let pf: Arc<dyn PcmSource> = Arc::new(PrefetchingPcmSource::new(Arc::new(ToneSource {
            total: 240_000,
        })));
        let shared = Arc::new(Shared::new());
        let stopped_at = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let trigger = PlaybackTrigger {
            shared: Arc::clone(&shared),
            source: Arc::clone(&pf),
            stopped_at,
            src_rate: 48_000,
            dev_rate: 48_000,
        };
        let mut engine = Engine::new(Arc::clone(&pf), 48_000, 2).expect("engine");

        // Jump far outside the initial [0, 36_000) prefetch ring window.
        let seek_start = 180_000u64;
        trigger.play(seek_start, seek_start + 4_800);

        // The very first real-time audio callback (480 frames = 10 ms) must render live onset PCM
        // immediately rather than dropping 10-20 ms to silence while waiting for the prefetcher.
        let mut out = vec![0.0_f32; 480 * 2];
        engine.render(&shared, &mut out, 0, 0);
        let peak = out.iter().copied().map(f32::abs).fold(0.0_f32, f32::max);
        assert!(
            peak > 0.5,
            "first callback after PlaybackTrigger::play seek must deliver non-silent onset audio, got peak={peak}"
        );
    }
}
