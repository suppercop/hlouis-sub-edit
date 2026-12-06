//! Pure-Rust audio waveform peak pyramid and STFT spectrogram DSP (zero audio I/O).
//!
//! Reference behaviour (Aegisub 3.5.1 `src/audio_renderer_waveform.cpp` &
//! `src/audio_renderer_spectrum.cpp`):
//! - Incremental multi-resolution min/max/RMS waveform peak pyramid (< 2.5 MB for 24 min 48 kHz),
//!   including Aegisub 3.5.1 / ITU-R BS.775 layout-aware multichannel downmix and per-channel
//!   peak extraction.
//! - Incremental Hann-windowed STFT spectrum (`rustfft`, optional `rayon` parallelism) with
//!   dB quantization to `u8`, log-frequency mapping, and Aegisub-style color palettes.

#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

mod ffi;
pub mod spectrum;
pub mod waveform;

use thiserror::Error;

pub use spectrum::{ColorScheme, SpectrumBuilder, SpectrumConfig, bin_to_rgba};
pub use waveform::{
    ChannelLayout, DownmixMode, MultiChannelWaveformPyramid, PYRAMID_BLOCK_FRAMES, PeakBucket,
    QUARTER_BLOCK_FRAMES, WaveformPyramid,
};

/// Minimum supported audio sample rate in Hz.
pub const MIN_SAMPLE_RATE: u32 = 8_000;
/// Maximum supported audio sample rate in Hz (DXD 352.8 kHz and 384 kHz PCM).
pub const MAX_SAMPLE_RATE: u32 = 384_000;

/// Errors returned by `audio-peaks`.
#[derive(Debug, Error)]
pub enum AudioPeaksError {
    #[error("invalid channel count {0} (must be >= 1)")]
    InvalidChannels(u16),
    #[error("invalid channel index {channel} for {channels}-channel audio")]
    InvalidChannelIndex { channel: u16, channels: u16 },
    #[error("channel layout expects {layout_channels} channels, got {channels}")]
    LayoutChannelMismatch { layout_channels: u16, channels: u16 },
    #[error("invalid sample rate {0} Hz (must be in 8000..=384000)")]
    InvalidSampleRate(u32),
    #[error("invalid FFT size {0} (must be a power of two in 256..=4096)")]
    InvalidFftSize(usize),
    #[error("invalid hop size {0} (must be in 1..=fft_size)")]
    InvalidHopSize(usize),
    #[error("invalid dB range [{0}, {1}] (must be finite with min_db < max_db)")]
    InvalidDbRange(f32, f32),
}
