//! PCM sources the output engine pulls from.

use crate::layout::{ChannelLayout, DownmixLevels};
use audio_cache::AudioCache;

/// Interleaved PCM the audio callback pulls from.
///
/// Implementations are called on the real-time audio thread: `read_f32` must not block for long
/// or allocate.
pub trait PcmSource: Send + Sync + 'static {
    /// Source sample rate in Hz.
    fn sample_rate(&self) -> u32;
    /// Number of interleaved channels.
    fn channels(&self) -> u16;
    /// Total length in frames.
    fn total_frames(&self) -> u64;
    /// Reads interleaved frames starting at `start_frame` into `out` as `f32` in `[-1, 1]`.
    ///
    /// `out.len()` is a multiple of [`PcmSource::channels`]. Returns the number of frames
    /// written; frames past the end (or not available) are left to the caller to zero.
    fn read_f32(&self, start_frame: u64, out: &mut [f32]) -> usize;

    /// Source channel layout (defaults to inferring a standard layout from [`Self::channels`]).
    fn channel_layout(&self) -> ChannelLayout {
        ChannelLayout::from_channel_count(self.channels())
    }

    /// Stream downmix levels (`AV_FRAME_DATA_DOWNMIX_INFO` or ITU `-3 dB` defaults).
    fn downmix_levels(&self) -> DownmixLevels {
        DownmixLevels::default()
    }
}

/// Wraps any [`PcmSource`] (or `Arc<S>`) with an explicit [`ChannelLayout`] and optional
/// [`DownmixLevels`] such as those reported by `BestSource` / `StreamingAudio`.
pub struct LayoutPcmSource<S> {
    inner: S,
    layout: ChannelLayout,
    downmix: DownmixLevels,
}

impl<S> LayoutPcmSource<S> {
    /// Attaches `layout` (with default `-3 dB` mix levels) to `inner` without copying PCM data.
    #[must_use]
    pub fn new(inner: S, layout: ChannelLayout) -> Self {
        Self::with_downmix(inner, layout, DownmixLevels::default())
    }

    /// Attaches `layout` and stream-supplied `downmix` coefficients to `inner`.
    #[must_use]
    pub const fn with_downmix(inner: S, layout: ChannelLayout, downmix: DownmixLevels) -> Self {
        Self {
            inner,
            layout,
            downmix,
        }
    }
}

impl<S: PcmSource> PcmSource for LayoutPcmSource<S> {
    fn sample_rate(&self) -> u32 {
        self.inner.sample_rate()
    }

    fn channels(&self) -> u16 {
        self.inner.channels()
    }

    fn total_frames(&self) -> u64 {
        self.inner.total_frames()
    }

    fn read_f32(&self, start_frame: u64, out: &mut [f32]) -> usize {
        self.inner.read_f32(start_frame, out)
    }

    fn channel_layout(&self) -> ChannelLayout {
        self.layout
    }

    fn downmix_levels(&self) -> DownmixLevels {
        self.downmix
    }
}

impl<S: PcmSource> PcmSource for std::sync::Arc<S> {
    fn sample_rate(&self) -> u32 {
        (**self).sample_rate()
    }

    fn channels(&self) -> u16 {
        (**self).channels()
    }

    fn total_frames(&self) -> u64 {
        (**self).total_frames()
    }

    fn read_f32(&self, start_frame: u64, out: &mut [f32]) -> usize {
        (**self).read_f32(start_frame, out)
    }

    fn channel_layout(&self) -> ChannelLayout {
        (**self).channel_layout()
    }

    fn downmix_levels(&self) -> DownmixLevels {
        (**self).downmix_levels()
    }
}

impl PcmSource for AudioCache<f32> {
    fn sample_rate(&self) -> u32 {
        self.config().sample_rate
    }

    fn channels(&self) -> u16 {
        self.config().channels
    }

    fn total_frames(&self) -> u64 {
        self.total_frames()
    }

    fn read_f32(&self, start_frame: u64, out: &mut [f32]) -> usize {
        self.read_frames(start_frame, out).unwrap_or(0)
    }
}

/// Stack scratch size (samples) used to convert `i16` blocks without heap allocation.
/// Sized to `RESAMPLER_CHUNK * 2` (1024 stereo frames = 4 KiB) to stay L1-friendly and halve
/// per-call stack zeroing.
const I16_SCRATCH: usize = 2048;

/// Reciprocal of `32768.0` for `i16 -> f32` conversion.
const INV_I16_SCALE: f32 = 1.0 / 32_768.0;

#[inline]
fn convert_i16_to_f32(src: &[i16], dst: &mut [f32]) {
    let (s_chunks, s_rem) = src.as_chunks::<8>();
    let (d_chunks, d_rem) = dst.as_chunks_mut::<8>();
    for (sc, dc) in s_chunks.iter().zip(d_chunks.iter_mut()) {
        dc[0] = f32::from(sc[0]) * INV_I16_SCALE;
        dc[1] = f32::from(sc[1]) * INV_I16_SCALE;
        dc[2] = f32::from(sc[2]) * INV_I16_SCALE;
        dc[3] = f32::from(sc[3]) * INV_I16_SCALE;
        dc[4] = f32::from(sc[4]) * INV_I16_SCALE;
        dc[5] = f32::from(sc[5]) * INV_I16_SCALE;
        dc[6] = f32::from(sc[6]) * INV_I16_SCALE;
        dc[7] = f32::from(sc[7]) * INV_I16_SCALE;
    }
    for (d, &s) in d_rem.iter_mut().zip(s_rem) {
        *d = f32::from(s) * INV_I16_SCALE;
    }
}

#[cold]
fn read_f32_large_channels(
    cache: &AudioCache<i16>,
    start_frame: u64,
    ch: usize,
    total: usize,
    out: &mut [f32],
) -> usize {
    let step_frames = (16_384 / ch).max(1);
    let mut scratch = vec![0i16; step_frames * ch];
    let mut done = 0usize;
    while done < total {
        let want = step_frames.min(total - done);
        let n = cache
            .read_frames(start_frame + done as u64, &mut scratch[..want * ch])
            .unwrap_or(0);
        if n == 0 {
            break;
        }
        convert_i16_to_f32(&scratch[..n * ch], &mut out[done * ch..(done + n) * ch]);
        done += n;
        if n < want {
            break;
        }
    }
    done
}

impl PcmSource for AudioCache<i16> {
    fn sample_rate(&self) -> u32 {
        self.config().sample_rate
    }

    fn channels(&self) -> u16 {
        self.config().channels
    }

    fn total_frames(&self) -> u64 {
        self.total_frames()
    }

    fn read_f32(&self, start_frame: u64, out: &mut [f32]) -> usize {
        let ch = usize::from(self.config().channels.max(1));
        let total = out.len() / ch;
        if total == 0 {
            return 0;
        }
        let step_frames = I16_SCRATCH / ch;
        if step_frames == 0 {
            return read_f32_large_channels(self, start_frame, ch, total, out);
        }
        let mut scratch = [0i16; I16_SCRATCH];
        let mut done = 0usize;
        while done < total {
            let want = step_frames.min(total - done);
            let n = self
                .read_frames(start_frame + done as u64, &mut scratch[..want * ch])
                .unwrap_or(0);
            if n == 0 {
                break;
            }
            convert_i16_to_f32(&scratch[..n * ch], &mut out[done * ch..(done + n) * ch]);
            done += n;
            if n < want {
                break;
            }
        }
        done
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use audio_cache::AudioCacheConfig;
    use std::sync::Arc;

    #[test]
    fn audio_cache_i16_read_f32_handles_more_than_2048_channels() {
        let ch = 2049u16;
        let frames = 3u64;
        let mut cfg = AudioCacheConfig::new(48_000, ch, frames, 1 << 20);
        cfg.block_frames = 4;
        let cache = AudioCache::<i16>::new(cfg).expect("cache");
        let ch_usize = usize::from(ch);
        let mut block = vec![0i16; 3 * ch_usize];
        block[0] = 16_384;
        block[ch_usize - 1] = -16_384;
        block[2 * ch_usize + 1024] = 8_192;
        cache.put_block(0, block.into_boxed_slice()).expect("put");

        let mut out = vec![0.0f32; 3 * ch_usize];
        let read = cache.read_f32(0, &mut out);
        assert_eq!(read, 3);
        assert!((out[0] - 0.5).abs() < 1e-6);
        assert!((out[ch_usize - 1] + 0.5).abs() < 1e-6);
        assert!((out[2 * ch_usize + 1024] - 0.25).abs() < 1e-6);
    }

    #[test]
    fn pcm_source_total_frames_reflects_dynamic_cache_growth() {
        let mut int_cfg = AudioCacheConfig::new(48_000, 2, 0, 1 << 20);
        int_cfg.block_frames = 8;
        let int_cache = Arc::new(AudioCache::<i16>::new(int_cfg).expect("i16 cache"));
        assert_eq!(PcmSource::total_frames(int_cache.as_ref()), 0);
        int_cache
            .put_block(0, vec![100i16; 8 * 2].into_boxed_slice())
            .expect("put i16 b0");
        assert_eq!(PcmSource::total_frames(int_cache.as_ref()), 8);
        int_cache
            .put_block(1, vec![200i16; 5 * 2].into_boxed_slice())
            .expect("put i16 b1");
        assert_eq!(PcmSource::total_frames(int_cache.as_ref()), 13);

        let mut float_cfg = AudioCacheConfig::new(48_000, 2, 0, 1 << 20);
        float_cfg.block_frames = 8;
        let float_cache = Arc::new(AudioCache::<f32>::new(float_cfg).expect("f32 cache"));
        assert_eq!(PcmSource::total_frames(float_cache.as_ref()), 0);
        float_cache
            .put_block(0, vec![0.25f32; 8 * 2].into_boxed_slice())
            .expect("put f32 b0");
        assert_eq!(PcmSource::total_frames(float_cache.as_ref()), 8);
    }
}
