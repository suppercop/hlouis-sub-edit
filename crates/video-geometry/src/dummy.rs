//! Aegisub 3.5.1 Dummy Video provider (`src/video_provider_dummy.cpp`).
//!
//! Parses and formats `?dummy:<fps>:<frames>:<width>:<height>:<r>:<g>:<b>:<c|>` URIs and fills
//! caller-supplied RGBA8 buffers at `memcpy` speed (< 1 ms for 1080p) using zero-allocation
//! L1-cached scanline templates.

use std::fmt::Write as _;
use thiserror::Error;

/// Maximum single-row byte length kept on the stack for L1D-resident checkerboard templates
/// (2 × 8 KiB = 16 KiB, fitting comfortably in 32 KiB L1D for up to 2048 px wide frames).
const MAX_STACK_ROW_BYTES: usize = 8192;

/// Errors returned by dummy video parsing/rendering.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum DummyVideoError {
    /// Invalid `?dummy:...` URI string.
    #[error("invalid ?dummy URI: {0}")]
    InvalidUri(String),
    /// Output RGBA buffer was smaller than `width * height * 4`.
    #[error("rgba buffer too small: got {actual} bytes, need {required}")]
    BufferTooSmall { actual: usize, required: usize },
    /// Frame dimensions overflow `usize` byte size calculation.
    #[error("dummy video dimensions overflow")]
    DimensionsOverflow,
}

/// Configuration for Aegisub's Dummy Video generator.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DummyVideoConfig {
    pub fps: f64,
    pub frames: u32,
    pub width: u32,
    pub height: u32,
    pub red: u8,
    pub green: u8,
    pub blue: u8,
    pub checkerboard: bool,
}

impl DummyVideoConfig {
    /// Parses an Aegisub `?dummy:fps:frames:width:height:r:g:b:[c]` URI.
    ///
    /// # Errors
    /// Returns [`DummyVideoError::InvalidUri`] if the URI is malformed, `fps <= 0`, `frames == 0`,
    /// or dimensions are zero.
    pub fn parse_uri(uri: &str) -> Result<Self, DummyVideoError> {
        let rest = uri
            .strip_prefix("?dummy:")
            .ok_or_else(|| DummyVideoError::InvalidUri(uri.to_owned()))?;
        let mut it = rest.split(':');
        let mut next = || {
            it.next()
                .ok_or_else(|| DummyVideoError::InvalidUri(uri.to_owned()))
        };

        let fps: f64 = next()?
            .parse()
            .map_err(|_| DummyVideoError::InvalidUri(uri.to_owned()))?;
        let frames: u32 = next()?
            .parse()
            .map_err(|_| DummyVideoError::InvalidUri(uri.to_owned()))?;
        let width: u32 = next()?
            .parse()
            .map_err(|_| DummyVideoError::InvalidUri(uri.to_owned()))?;
        let height: u32 = next()?
            .parse()
            .map_err(|_| DummyVideoError::InvalidUri(uri.to_owned()))?;
        let red: u8 = next()?
            .parse()
            .map_err(|_| DummyVideoError::InvalidUri(uri.to_owned()))?;
        let green: u8 = next()?
            .parse()
            .map_err(|_| DummyVideoError::InvalidUri(uri.to_owned()))?;
        let blue: u8 = next()?
            .parse()
            .map_err(|_| DummyVideoError::InvalidUri(uri.to_owned()))?;

        let checkerboard = match it.next() {
            None | Some("") => false,
            Some("c" | "C") => true,
            Some(_) => return Err(DummyVideoError::InvalidUri(uri.to_owned())),
        };
        if it.next().is_some() {
            return Err(DummyVideoError::InvalidUri(uri.to_owned()));
        }

        if !fps.is_finite() || fps <= 0.0 || frames == 0 || width == 0 || height == 0 {
            return Err(DummyVideoError::InvalidUri(uri.to_owned()));
        }

        Ok(Self {
            fps,
            frames,
            width,
            height,
            red,
            green,
            blue,
            checkerboard,
        })
    }

    /// Formats this configuration into an Aegisub `?dummy:...` URI string.
    #[must_use]
    pub fn to_uri(&self) -> String {
        let mut out = String::with_capacity(64);
        let flag = if self.checkerboard { "c" } else { "" };
        let _ = write!(
            out,
            "?dummy:{:.6}:{}:{}:{}:{}:{}:{}:{flag}",
            self.fps, self.frames, self.width, self.height, self.red, self.green, self.blue
        );
        out
    }

    /// Required RGBA buffer byte length (`width * height * 4`), saturating on overflow.
    #[must_use]
    pub const fn rgba_byte_len(&self) -> usize {
        (self.width as usize)
            .saturating_mul(self.height as usize)
            .saturating_mul(4)
    }
}

/// Fills one scanline with alternating 8-pixel tiles using a 16-pixel (64-byte) branch-free pattern.
#[inline]
fn fill_checker_scanline(row: &mut [u8], first: [u8; 4], second: [u8; 4]) {
    let mut pair = [[0u8; 4]; 16];
    pair[..8].fill(first);
    pair[8..].fill(second);
    let (pixels, _) = row.as_chunks_mut::<4>();
    let (full_pairs, rem) = pixels.as_chunks_mut::<16>();
    for chunk in full_pairs {
        *chunk = pair;
    }
    if !rem.is_empty() {
        rem.copy_from_slice(&pair[..rem.len()]);
    }
}

/// Renders dummy video frame `frame_index` into caller-provided `out_rgba` (`width * height * 4`
/// bytes) with zero heap allocations.
///
/// # Errors
/// Returns [`DummyVideoError::DimensionsOverflow`] if `width * height * 4` overflows `usize`, or
/// [`DummyVideoError::BufferTooSmall`] if `out_rgba.len() < required`.
pub fn render_dummy_frame_rgba(
    cfg: &DummyVideoConfig,
    _frame_index: u32,
    out_rgba: &mut [u8],
) -> Result<(), DummyVideoError> {
    let w = cfg.width as usize;
    let h = cfg.height as usize;
    let row_bytes = w
        .checked_mul(4)
        .ok_or(DummyVideoError::DimensionsOverflow)?;
    let required = row_bytes
        .checked_mul(h)
        .ok_or(DummyVideoError::DimensionsOverflow)?;
    if out_rgba.len() < required {
        return Err(DummyVideoError::BufferTooSmall {
            actual: out_rgba.len(),
            required,
        });
    }
    if required == 0 {
        return Ok(());
    }

    let c1 = [cfg.red, cfg.green, cfg.blue, 255];

    if !cfg.checkerboard {
        out_rgba[..required].as_chunks_mut::<4>().0.fill(c1);
        return Ok(());
    }

    // Aegisub checkerboard: 8x8 tiles alternating base colour with an HSL-lightness-shifted tone.
    // Precompute both tile colours once per frame and keep two L1D-resident single-row templates
    // on the stack (~15 KB total at 1080p, well under 32 KB L1D, zero heap allocs, no 4K aliasing
    // with `out_rgba`).
    let c2 = shift_checker_hsl(cfg.red, cfg.green, cfg.blue);
    let dst = &mut out_rgba[..required];

    if row_bytes <= MAX_STACK_ROW_BYTES {
        let mut even_row_buf = [0u8; MAX_STACK_ROW_BYTES];
        let mut odd_row_buf = [0u8; MAX_STACK_ROW_BYTES];
        let even_row = &mut even_row_buf[..row_bytes];
        let odd_row = &mut odd_row_buf[..row_bytes];
        fill_checker_scanline(even_row, c1, c2);
        fill_checker_scanline(odd_row, c2, c1);

        let even_src: &[u8] = even_row;
        let odd_src: &[u8] = odd_row;
        let band_half_bytes = 8 * row_bytes;
        let strip_bytes = 16 * row_bytes;

        for band in dst.chunks_mut(strip_bytes) {
            let split = band.len().min(band_half_bytes);
            let (top, bot) = band.split_at_mut(split);
            for row in top.chunks_exact_mut(row_bytes) {
                row.copy_from_slice(even_src);
            }
            for row in bot.chunks_exact_mut(row_bytes) {
                row.copy_from_slice(odd_src);
            }
        }
        return Ok(());
    }

    // Fallback for ultra-wide (> 2048 px) frames: build in-place with zero heap allocations.
    fill_checker_scanline(&mut dst[..row_bytes], c1, c2);
    if h > 1 {
        let rows_a = h.min(8);
        let (first_row, rest) = dst[..rows_a * row_bytes].split_at_mut(row_bytes);
        for row in rest.chunks_exact_mut(row_bytes) {
            row.copy_from_slice(first_row);
        }
    }
    if h > 8 {
        let row8_start = 8 * row_bytes;
        fill_checker_scanline(&mut dst[row8_start..row8_start + row_bytes], c2, c1);
        let rows_b = h.min(16);
        if rows_b > 9 {
            let (head, rest) = dst[row8_start..rows_b * row_bytes].split_at_mut(row_bytes);
            for row in rest.chunks_exact_mut(row_bytes) {
                row.copy_from_slice(head);
            }
        }
    }
    if h > 16 {
        let strip_bytes = 16 * row_bytes;
        let (strip0, rest) = dst.split_at_mut(strip_bytes);
        for chunk in rest.chunks_mut(strip_bytes) {
            chunk.copy_from_slice(&strip0[..chunk.len()]);
        }
    }

    Ok(())
}

/// Aegisub-compatible HSL lightness shift (`±24/255` around `L = 0.5`).
#[inline]
fn shift_checker_hsl(red: u8, green: u8, blue: u8) -> [u8; 4] {
    let rf = f64::from(red) / 255.0;
    let gf = f64::from(green) / 255.0;
    let bf = f64::from(blue) / 255.0;
    let max = rf.max(gf).max(bf);
    let min = rf.min(gf).min(bf);
    let lightness = f64::midpoint(max, min);
    let delta_c = max - min;
    let (hue, sat) = if delta_c == 0.0 {
        (0.0, 0.0)
    } else {
        let sat = if lightness > 0.5 {
            delta_c / (2.0 - max - min)
        } else {
            delta_c / (max + min)
        };
        let mut hue = if (max - rf).abs() < f64::EPSILON {
            (gf - bf) / delta_c + if gf < bf { 6.0 } else { 0.0 }
        } else if (max - gf).abs() < f64::EPSILON {
            (bf - rf) / delta_c + 2.0
        } else {
            (rf - gf) / delta_c + 4.0
        };
        hue /= 6.0;
        (hue, sat)
    };

    let delta = 24.0 / 255.0;
    let l2 = if lightness > 0.5 {
        (lightness - delta).max(0.0)
    } else {
        (lightness + delta).min(1.0)
    };

    let (r2, g2, b2) = if sat == 0.0 {
        (l2, l2, l2)
    } else {
        let q_val = if l2 < 0.5 {
            l2 * (1.0 + sat)
        } else {
            l2 + sat - l2 * sat
        };
        let p_val = 2.0 * l2 - q_val;
        (
            hue_to_rgb(p_val, q_val, hue + 1.0 / 3.0),
            hue_to_rgb(p_val, q_val, hue),
            hue_to_rgb(p_val, q_val, hue - 1.0 / 3.0),
        )
    };

    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    [
        (r2 * 255.0).round().clamp(0.0, 255.0) as u8,
        (g2 * 255.0).round().clamp(0.0, 255.0) as u8,
        (b2 * 255.0).round().clamp(0.0, 255.0) as u8,
        255,
    ]
}

#[inline]
fn hue_to_rgb(p: f64, q: f64, mut t: f64) -> f64 {
    if t < 0.0 {
        t += 1.0;
    }
    if t > 1.0 {
        t -= 1.0;
    }
    if t < 1.0 / 6.0 {
        return p + (q - p) * 6.0 * t;
    }
    if t < 0.5 {
        return q;
    }
    if t < 2.0 / 3.0 {
        return p + (q - p) * (2.0 / 3.0 - t) * 6.0;
    }
    p
}
