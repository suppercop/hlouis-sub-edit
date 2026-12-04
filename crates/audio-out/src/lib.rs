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
mod layout;
mod source;

pub use audio_eq::BAND_COUNT as EQ_BAND_COUNT;
pub use ffi::{cycles_per_second, process_cpu_cycles, process_cpu_time};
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
pub use source::{LayoutPcmSource, PcmSource};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use engine::{Engine, Shared, position_at};
use std::sync::Arc;
use std::sync::atomic::Ordering;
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

/// Options controlling how [`AudioOutput`] opens the output device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputOptions {
    /// Use Windows Spatial Audio (`ISpatialAudioClient` — Windows Sonic / Dolby Atmos) for
    /// surround sources when enabled in Windows Sound settings, falling back gracefully to
    /// standard WASAPI pass-through or layout-aware downmix when unavailable.
    pub spatial_audio: bool,
}

impl Default for OutputOptions {
    fn default() -> Self {
        Self {
            spatial_audio: true,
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
    /// `true` when rendering through Windows Spatial Audio (`ISpatialAudioClient`).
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
    Cpal(cpal::Stream),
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
    stopped_at: Arc<std::sync::atomic::AtomicU64>,
}

impl std::fmt::Debug for PlaybackTrigger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PlaybackTrigger").finish_non_exhaustive()
    }
}

impl PlaybackTrigger {
    /// Starts playback of source frames `[start, end)` immediately.
    pub fn play(&self, start: u64, end: u64) {
        self.stopped_at.store(start, Ordering::Relaxed);
        self.shared.play(start, end);
    }

    /// Stops playback.
    pub fn stop(&self) {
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
    backend: OutputBackend,
    shared: Arc<Shared>,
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
) -> Result<cpal::Stream, AudioOutError> {
    match format {
        cpal::SampleFormat::F32 => build_f32(device, config, engine, shared),
        cpal::SampleFormat::I16 => build_converted::<i16>(device, config, engine, shared),
        cpal::SampleFormat::I32 => build_converted::<i32>(device, config, engine, shared),
        cpal::SampleFormat::U16 => build_converted::<u16>(device, config, engine, shared),
        other => Err(AudioOutError::UnsupportedFormat(other.to_string())),
    }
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

    /// Opens the default output device with explicit [`OutputOptions`].
    ///
    /// When `options.spatial_audio` is `true` and `source` has a surround layout (`5.0`..`7.1`),
    /// attempts Windows Spatial Audio (`ISpatialAudioClient`) first and falls back transparently
    /// to standard WASAPI (multichannel pass-through or layout-aware stereo/mono downmix) if
    /// spatial audio is unavailable or disabled in Windows.
    ///
    /// # Errors
    /// See [`AudioOutput::open_default`].
    pub fn open_default_with_options(
        source: Arc<dyn PcmSource>,
        options: OutputOptions,
    ) -> Result<Self, AudioOutError> {
        let shared = Arc::new(Shared::new());
        let src_rate = source.sample_rate().max(1);
        if options.spatial_audio
            && source.channel_layout().is_surround()
            && let Some((spatial, sinfo)) =
                ffi::SpatialAudioStream::try_open(Arc::clone(&source), Arc::clone(&shared))
        {
            let info = OutputInfo {
                device_name: "Windows Spatial Audio".to_owned(),
                device_rate: sinfo.device_rate,
                device_channels: sinfo.device_channels,
                sample_format: "f32".to_owned(),
                source_rate: src_rate,
                resampling: src_rate != sinfo.device_rate,
                spatial_audio: true,
            };
            return Ok(Self {
                backend: OutputBackend::Spatial(spatial),
                shared,
                info,
                src_rate,
                dev_rate: sinfo.device_rate,
                stopped_at: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            });
        }

        if let Some((low_lat, linfo)) =
            ffi::WasapiLowLatencyStream::try_open(Arc::clone(&source), Arc::clone(&shared))
        {
            let info = OutputInfo {
                device_name: "Windows WASAPI Low-Latency".to_owned(),
                device_rate: linfo.device_rate,
                device_channels: linfo.device_channels,
                sample_format: "f32".to_owned(),
                source_rate: src_rate,
                resampling: src_rate != linfo.device_rate,
                spatial_audio: false,
            };
            return Ok(Self {
                backend: OutputBackend::LowLatency(low_lat),
                shared,
                info,
                src_rate,
                dev_rate: linfo.device_rate,
                stopped_at: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            });
        }

        let host = cpal::default_host();
        let device = host
            .default_output_device()
            .ok_or(AudioOutError::NoDevice)?;
        let dev_mask = ffi::default_device_channel_mask();
        let (stream, info) =
            open_cpal_stream_with_shared(&device, source, dev_mask, Arc::clone(&shared))?;
        let dev_rate = info.device_rate;
        Ok(Self {
            backend: OutputBackend::Cpal(stream),
            shared,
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
        let (stream, info) =
            open_cpal_stream_with_shared(device, source, dev_channel_mask, Arc::clone(&shared))?;
        let dev_rate = info.device_rate;
        Ok(Self {
            backend: OutputBackend::Cpal(stream),
            shared,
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
            stopped_at: Arc::clone(&self.stopped_at),
        }
    }

    /// Description of the opened stream.
    #[must_use]
    pub const fn info(&self) -> &OutputInfo {
        &self.info
    }

    /// Plays source frames `[start, end)` (clamped to the source length), replacing any
    /// current playback.
    pub fn play(&self, start: u64, end: u64) {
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
        let snap = self.shared.snapshot();
        let requested = self.shared.command_seq();
        let (start, _) = self.shared.command_range();
        if snap.seq != requested {
            // The callback has not picked up the latest command yet.
            return if self.shared_play_requested() {
                start as f64
            } else {
                self.stopped_at.load(Ordering::Relaxed) as f64
            };
        }
        if !snap.playing {
            return self.stopped_at.load(Ordering::Relaxed) as f64;
        }
        position_at(&snap, self.shared.now_ns(), self.src_rate, self.dev_rate)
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
        if !self.shared_play_requested() {
            return false;
        }
        let snap = self.shared.snapshot();
        if snap.seq != self.shared.command_seq() {
            return true;
        }
        let (_, end) = self.shared.command_range();
        let effective_end = end.min(snap.end);
        snap.playing && self.position_f64() < (effective_end as f64 - 0.5).max(0.0)
    }

    fn shared_play_requested(&self) -> bool {
        self.shared.play_requested()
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

    /// Pauses the device stream (no callbacks) without changing the play state.
    ///
    /// # Errors
    /// [`AudioOutError::Stream`] if the device refuses.
    pub fn suspend(&self) -> Result<(), AudioOutError> {
        match &self.backend {
            OutputBackend::Cpal(stream) => stream
                .pause()
                .map_err(|e| AudioOutError::Stream(e.to_string())),
            OutputBackend::LowLatency(_) | OutputBackend::Spatial(_) => {
                self.shared.stop();
                Ok(())
            }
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
            engine: Engine::new(source, device_rate.max(1), device_channels)
                .map_err(|e| AudioOutError::Resampler(e.to_string()))?,
            shared: Shared::new(),
        })
    }

    /// Renderer with explicit source and destination [`ChannelLayout`]s (for testing and offline
    /// downmix/pass-through rendering).
    ///
    /// # Errors
    /// [`AudioOutError::Resampler`] if the rate pair is unsupported.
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
            )
            .map_err(|e| AudioOutError::Resampler(e.to_string()))?,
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
    )
    .map_err(|e| AudioOutError::Resampler(e.to_string()))?;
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
    let stream = match build_stream_for_format(device, format, &config, engine, Arc::clone(&shared))
    {
        Ok(s) => s,
        Err(_) if !matches!(config.buffer_size, cpal::BufferSize::Default) => {
            config.buffer_size = cpal::BufferSize::Default;
            let mut fallback_engine =
                Engine::new_with_layouts(source, dev_rate, config.channels, src_layout, dev_layout)
                    .map_err(|e| AudioOutError::Resampler(e.to_string()))?;
            fallback_engine.set_end_fade_enabled(true);
            build_stream_for_format(device, format, &config, fallback_engine, shared)?
        }
        Err(err) => return Err(err),
    };
    stream
        .play()
        .map_err(|e| AudioOutError::Stream(e.to_string()))?;
    Ok((stream, info))
}

pub(crate) fn open_default_cpal_with_shared(
    source: Arc<dyn PcmSource>,
    shared: Arc<Shared>,
) -> Result<cpal::Stream, AudioOutError> {
    let host = cpal::default_host();
    let device = host
        .default_output_device()
        .ok_or(AudioOutError::NoDevice)?;
    let dev_mask = ffi::default_device_channel_mask();
    let (stream, _) = open_cpal_stream_with_shared(&device, source, dev_mask, shared)?;
    Ok(stream)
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
            |e| on_error(&e),
            None,
        )
        .map_err(|e| AudioOutError::Stream(e.to_string()))
}

fn build_converted<T>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    mut engine: Engine,
    shared: Arc<Shared>,
) -> Result<cpal::Stream, AudioOutError>
where
    T: cpal::SizedSample + cpal::FromSample<f32>,
{
    let channels = u64::from(config.channels.max(1));
    let ch_usize = usize::from(config.channels.max(1));
    // Pre-sized for 200 ms at output channel count (minimum 8 ch); avoids heap allocation in callback.
    let mut scratch = vec![0.0f32; (48_000 / 5) * ch_usize.max(8)];
    device
        .build_output_stream(
            *config,
            move |data: &mut [T], info: &cpal::OutputCallbackInfo| {
                let t0 = Instant::now();
                let mut offset = 0usize;
                let now = shared.now_ns();
                let lat = latency_ns(info);
                while offset < data.len() {
                    let chunk = (data.len() - offset).min(scratch.len());
                    let aligned = chunk - (chunk % ch_usize);
                    let n = if aligned > 0 { aligned } else { chunk };
                    let buf = &mut scratch[..n];
                    engine.render(&shared, buf, now, lat);
                    for (d, s) in data[offset..offset + n].iter_mut().zip(buf.iter()) {
                        *d = <T as cpal::Sample>::from_sample(*s);
                    }
                    offset += n;
                }
                let busy = u64::try_from(t0.elapsed().as_nanos()).unwrap_or(u64::MAX);
                shared.record_callback(busy, data.len() as u64 / channels);
            },
            |e| on_error(&e),
            None,
        )
        .map_err(|e| AudioOutError::Stream(e.to_string()))
}
