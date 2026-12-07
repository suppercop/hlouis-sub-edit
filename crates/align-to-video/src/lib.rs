//! Aegisub 3.5.1 "Align subtitle to video" flood-fill region detector (`src/dialog_align.cpp` /
//! region bounding-box alignment to `\an1..=9` `\pos(x,y)`).
//!
//! Uses a Heckbert scanline span-stack flood fill over a 1-bit-per-pixel bitset with dirty-bbox
//! clearing and bulk 64-bit word marking so 300×200 regions on 1080p RGBA frames finish well under
//! 1 ms.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use ass_core::{AssEvent, EditCommand};
use std::fmt::Write as _;
use thiserror::Error;

/// Errors returned by `align-to-video`.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum AlignError {
    /// Invalid frame dimensions or stride.
    #[error("invalid frame {width}x{height} (stride {stride_bytes} bytes)")]
    InvalidFrame {
        width: usize,
        height: usize,
        stride_bytes: usize,
    },
    /// RGBA buffer too small for height and stride.
    #[error("rgba buffer too short: got {actual} bytes, need at least {required}")]
    BufferTooShort { actual: usize, required: usize },
    /// Click point outside frame bounds.
    #[error("seed point ({x}, {y}) outside {width}x{height}")]
    SeedOutOfBounds {
        x: usize,
        y: usize,
        width: usize,
        height: usize,
    },
    /// Seed pixel does not match `target_rgb` within tolerance.
    #[error("seed pixel ({x}, {y}) does not match target colour")]
    SeedMismatch { x: usize, y: usize },
    /// Invalid ASS alignment `\an` (expected `1..=9`).
    #[error("invalid alignment {0} (expected 1..=9)")]
    InvalidAlignment(u8),
}

/// Colour matching metric for flood-fill tolerance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorMetric {
    /// `max(|dr|, |dg|, |db|) <= tolerance` (fast, default).
    MaxChannel,
    /// `|dr| + |dg| + |db| <= tolerance * 3`.
    Manhattan,
    /// `dr^2 + dg^2 + db^2 <= tolerance^2 * 3`.
    Euclidean,
}

/// Options for [`align_to_video`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AlignOptions {
    /// Target RGB colour; `None` samples the pixel at the click seed `(seed_x, seed_y)`.
    pub target_rgb: Option<[u8; 3]>,
    /// Per-channel colour tolerance (`0..=255`).
    pub tolerance: u8,
    /// Distance metric.
    pub metric: ColorMetric,
    /// ASS alignment `\an1..=9` determining which point of the bounding box becomes `\pos(x,y)`.
    pub alignment: u8,
    /// Script `PlayResX` / `PlayResY` used to map video pixels to script coordinates.
    pub play_res_x: f64,
    pub play_res_y: f64,
    /// Optional safety cap on visited pixels (`0` = unlimited).
    pub max_pixels: usize,
}

impl Default for AlignOptions {
    fn default() -> Self {
        Self {
            target_rgb: None,
            tolerance: 16,
            metric: ColorMetric::MaxChannel,
            alignment: 5,
            play_res_x: 1920.0,
            play_res_y: 1080.0,
            max_pixels: 0,
        }
    }
}

/// Bounding box of the flood-filled video region (inclusive pixel coordinates).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RegionBBox {
    pub min_x: usize,
    pub min_y: usize,
    pub max_x: usize,
    pub max_y: usize,
    pub pixel_count: usize,
}

/// Result of [`flood_fill_region`] + `\pos` alignment.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AlignResult {
    pub bbox: RegionBBox,
    /// Aligned position in video pixels.
    pub video_pos: (f64, f64),
    /// Aligned position in script coordinates (`PlayResX` × `PlayResY`).
    pub script_pos: (f64, f64),
}

/// Reusable scratch buffers for zero-allocation repeated flood fills (e.g. while dragging a
/// tolerance slider in the Align dialog).
#[derive(Debug, Default, Clone)]
pub struct AlignScratch {
    visited_bits: Vec<u64>,
    stack: Vec<(usize, usize, usize, isize)>,
    dirty_bbox: Option<(usize, usize, usize, usize)>,
    dirty_width: usize,
}

impl AlignScratch {
    /// Creates an empty scratch buffer.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

/// Runs a scanline flood-fill from `(seed_x, seed_y)` on an RGBA8 frame and computes the aligned
/// `\pos` in video and script coordinates.
///
/// # Errors
/// Returns [`AlignError`] if frame dimensions, stride, buffer size, seed, or alignment are invalid,
/// or if the seed pixel does not match `options.target_rgb`.
#[allow(clippy::too_many_arguments)]
pub fn align_to_video(
    rgba: &[u8],
    width: usize,
    height: usize,
    stride_bytes: usize,
    seed_x: usize,
    seed_y: usize,
    options: AlignOptions,
    scratch: &mut AlignScratch,
) -> Result<AlignResult, AlignError> {
    if !(1..=9).contains(&options.alignment) {
        return Err(AlignError::InvalidAlignment(options.alignment));
    }
    let bbox = flood_fill_region(
        rgba,
        width,
        height,
        stride_bytes,
        seed_x,
        seed_y,
        options.target_rgb,
        options.tolerance,
        options.metric,
        options.max_pixels,
        scratch,
    )?;
    if bbox.pixel_count == 0 {
        return Err(AlignError::SeedMismatch {
            x: seed_x,
            y: seed_y,
        });
    }

    let (x0, y0, x1, y1) = (
        bbox.min_x as f64,
        bbox.min_y as f64,
        (bbox.max_x + 1) as f64,
        (bbox.max_y + 1) as f64,
    );

    let vx = match options.alignment {
        1 | 4 | 7 => x0,
        3 | 6 | 9 => x1,
        _ => f64::midpoint(x0, x1),
    };
    let vy = match options.alignment {
        7..=9 => y0,
        4..=6 => f64::midpoint(y0, y1),
        _ => y1,
    };

    let res_x = if options.play_res_x.is_finite() && options.play_res_x > 0.0 {
        options.play_res_x
    } else {
        width as f64
    };
    let res_y = if options.play_res_y.is_finite() && options.play_res_y > 0.0 {
        options.play_res_y
    } else {
        height as f64
    };

    let sx = ((vx * res_x / (width as f64)) * 100.0).round() / 100.0;
    let sy = ((vy * res_y / (height as f64)) * 100.0).round() / 100.0;

    Ok(AlignResult {
        bbox,
        video_pos: (vx, vy),
        script_pos: (sx, sy),
    })
}

/// Appends a finite coordinate `v` to `out` with output identical to `write!(out, "{v}")`
/// (with `-0.0` normalized to `0`), using a fast stack-buffer path for integers and up to
/// 2-decimal-place values produced by [`align_to_video`].
#[inline]
fn push_coord_into(out: &mut String, v: f64) {
    let v = if v == 0.0 { 0.0 } else { v };
    if v.abs() < 1e13 {
        let scaled = (v * 100.0).round();
        if (scaled / 100.0).to_bits() == v.to_bits() {
            #[allow(clippy::cast_possible_truncation)]
            let centis = scaled as i64;
            let neg = centis < 0;
            let abs = centis.unsigned_abs();
            let whole = abs / 100;
            #[allow(clippy::cast_possible_truncation)]
            let frac = (abs % 100) as u8;
            let mut buf = [0u8; 24];
            let mut pos = buf.len();
            if frac != 0 {
                let d1 = frac % 10;
                let d0 = frac / 10;
                if d1 != 0 {
                    pos -= 1;
                    buf[pos] = b'0' + d1;
                }
                pos -= 1;
                buf[pos] = b'0' + d0;
                pos -= 1;
                buf[pos] = b'.';
            }
            let mut n = whole;
            loop {
                pos -= 1;
                #[allow(clippy::cast_possible_truncation)]
                {
                    buf[pos] = b'0' + (n % 10) as u8;
                }
                n /= 10;
                if n == 0 {
                    break;
                }
            }
            if neg {
                pos -= 1;
                buf[pos] = b'-';
            }
            if let Ok(s) = std::str::from_utf8(&buf[pos..]) {
                out.push_str(s);
                return;
            }
        }
    }
    let _ = write!(out, "{v}");
}

#[inline]
fn push_align_tag_into(out: &mut String, valid_an: Option<u8>, sx: f64, sy: f64) {
    if let Some(an) = valid_an {
        out.push_str("\\an");
        out.push(char::from(b'0' + an));
    }
    out.push_str("\\pos(");
    push_coord_into(out, sx);
    out.push(',');
    push_coord_into(out, sy);
    out.push(')');
}

/// Appends an ASS override block body (the text between `{` and `}`) into `out`, stripping
/// existing `\pos(...)`, `\move(...)`, and optionally `\an<digits>` / `\a<digits>` tags.
#[inline]
fn strip_position_tags_into(block: &str, strip_an: bool, out: &mut String) {
    let bytes = block.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    while i < len {
        if bytes[i] != b'\\' {
            let start = i;
            while i < len && bytes[i] != b'\\' {
                i += 1;
            }
            out.push_str(&block[start..i]);
            continue;
        }
        let tag_start = i;
        i += 1;
        let mut parens = 0usize;
        let mut first_paren: Option<usize> = None;
        while i < len {
            let c = bytes[i];
            if c == b'(' {
                if first_paren.is_none() {
                    first_paren = Some(i);
                }
                parens += 1;
            } else if c == b')' && parens > 0 {
                parens -= 1;
            } else if parens == 0 && c == b'\\' {
                break;
            }
            i += 1;
        }
        // If parens are unbalanced at end-of-block, fall back to stopping at the next `\`.
        if parens > 0 {
            let mut j = tag_start + 1;
            first_paren = None;
            while j < len && bytes[j] != b'\\' {
                if bytes[j] == b'(' && first_paren.is_none() {
                    first_paren = Some(j);
                }
                j += 1;
            }
            i = j;
        }

        let is_pos_or_move = first_paren.is_some_and(|p| {
            let name = block[tag_start + 1..p].trim();
            name == "pos" || name == "move"
        });
        let is_an = !is_pos_or_move && strip_an && {
            let trimmed = block[tag_start + 1..i].trim();
            trimmed.strip_prefix("an").is_some_and(|rest| {
                let r = rest.trim_start();
                r.is_empty() || r.as_bytes()[0].is_ascii_digit()
            }) || trimmed.strip_prefix('a').is_some_and(|rest| {
                let r = rest.trim_start();
                r.is_empty() || r.as_bytes()[0].is_ascii_digit()
            })
        };

        if !is_pos_or_move && !is_an {
            out.push_str(&block[tag_start..i]);
        }
    }
}

/// Builds an atomic [`EditCommand::ModifyEventText`] applying `\pos(x,y)` (and `\an` if requested)
/// to `event`, replacing any existing `\pos`, `\move`, `\an`, or `\a` tags across all override
/// blocks. Returns `None` if `result.script_pos` is non-finite or the text would not change.
#[must_use]
pub fn build_align_edit_command(
    line_index: usize,
    event: &AssEvent,
    result: AlignResult,
    set_an_tag: Option<u8>,
) -> Option<EditCommand> {
    let (sx, sy) = result.script_pos;
    if !sx.is_finite() || !sy.is_finite() {
        return None;
    }
    let valid_an = set_an_tag.filter(|an| (1..=9).contains(an));
    let text = event.text();
    let strip_an = valid_an.is_some();
    let mut after = String::with_capacity(text.len() + 36);
    let prefix_len = if text.as_bytes().starts_with(b"{=") {
        ass_core::extradata::event_extradata_prefix_len(text)
    } else {
        0
    };
    after.push_str(&text[..prefix_len]);
    let mut rest = &text[prefix_len..];

    if let Some(after_open) = rest.strip_prefix('{')
        && let Some(close) = after_open.find('}')
    {
        after.push('{');
        strip_position_tags_into(&after_open[..close], strip_an, &mut after);
        push_align_tag_into(&mut after, valid_an, sx, sy);
        after.push('}');
        rest = &after_open[close + 1..];
    } else {
        after.push('{');
        push_align_tag_into(&mut after, valid_an, sx, sy);
        after.push('}');
    }

    while let Some(open) = rest.find('{') {
        after.push_str(&rest[..open]);
        let after_open = &rest[open + 1..];
        if let Some(close) = after_open.find('}') {
            let mark = after.len();
            after.push('{');
            strip_position_tags_into(&after_open[..close], strip_an, &mut after);
            if after.len() == mark + 1 {
                after.truncate(mark);
            } else {
                after.push('}');
            }
            rest = &after_open[close + 1..];
        } else {
            after.push_str(&rest[open..]);
            rest = "";
            break;
        }
    }
    after.push_str(rest);

    if after == text {
        return None;
    }
    Some(EditCommand::ModifyEventText {
        index: line_index,
        before: text.to_owned(),
        after,
    })
}

trait PixelMatcher {
    fn matches(&self, px: [u8; 4]) -> bool;
}

struct MaxChannelMatcher {
    lo: [u8; 3],
    span: [u8; 3],
}

impl MaxChannelMatcher {
    #[inline]
    fn new(target: [u8; 3], tol: u8) -> Self {
        let lo = [
            target[0].saturating_sub(tol),
            target[1].saturating_sub(tol),
            target[2].saturating_sub(tol),
        ];
        let hi = [
            target[0].saturating_add(tol),
            target[1].saturating_add(tol),
            target[2].saturating_add(tol),
        ];
        Self {
            lo,
            span: [hi[0] - lo[0], hi[1] - lo[1], hi[2] - lo[2]],
        }
    }
}

impl PixelMatcher for MaxChannelMatcher {
    #[inline]
    fn matches(&self, px: [u8; 4]) -> bool {
        px[0].wrapping_sub(self.lo[0]) <= self.span[0]
            && px[1].wrapping_sub(self.lo[1]) <= self.span[1]
            && px[2].wrapping_sub(self.lo[2]) <= self.span[2]
    }
}

struct ManhattanMatcher {
    target: [i32; 3],
    tol_man: i32,
}

impl PixelMatcher for ManhattanMatcher {
    #[inline]
    fn matches(&self, px: [u8; 4]) -> bool {
        let dr = (i32::from(px[0]) - self.target[0]).abs();
        let dg = (i32::from(px[1]) - self.target[1]).abs();
        let db = (i32::from(px[2]) - self.target[2]).abs();
        dr + dg + db <= self.tol_man
    }
}

struct EuclideanMatcher {
    target: [i32; 3],
    tol_euc_sq: i32,
}

impl PixelMatcher for EuclideanMatcher {
    #[inline]
    fn matches(&self, px: [u8; 4]) -> bool {
        let dr = i32::from(px[0]) - self.target[0];
        let dg = i32::from(px[1]) - self.target[1];
        let db = i32::from(px[2]) - self.target[2];
        dr * dr + dg * dg + db * db <= self.tol_euc_sq
    }
}

#[allow(clippy::too_many_arguments)]
fn dispatch_flood_fill<M: PixelMatcher>(
    rgba: &[u8],
    width: usize,
    height: usize,
    stride_bytes: usize,
    row_bytes: usize,
    seed_x: usize,
    seed_y: usize,
    max_pixels: usize,
    matcher: &M,
    scratch: &mut AlignScratch,
) -> RegionBBox {
    if max_pixels == 0 {
        flood_fill_inner::<M, false>(
            rgba,
            width,
            height,
            stride_bytes,
            row_bytes,
            seed_x,
            seed_y,
            usize::MAX,
            matcher,
            scratch,
        )
    } else {
        flood_fill_inner::<M, true>(
            rgba,
            width,
            height,
            stride_bytes,
            row_bytes,
            seed_x,
            seed_y,
            max_pixels,
            matcher,
            scratch,
        )
    }
}

/// Fast Heckbert scanline flood-fill over an RGBA8 frame using a reusable 1-bit-per-pixel bitset.
///
/// # Errors
/// Returns [`AlignError`] if frame geometry, buffer length, or seed coordinates are invalid.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub fn flood_fill_region(
    rgba: &[u8],
    width: usize,
    height: usize,
    stride_bytes: usize,
    seed_x: usize,
    seed_y: usize,
    target_rgb: Option<[u8; 3]>,
    tolerance: u8,
    metric: ColorMetric,
    max_pixels: usize,
    scratch: &mut AlignScratch,
) -> Result<RegionBBox, AlignError> {
    let invalid = || AlignError::InvalidFrame {
        width,
        height,
        stride_bytes,
    };
    let row_bytes = width.checked_mul(4).ok_or_else(invalid)?;
    if width == 0 || height == 0 || stride_bytes < row_bytes {
        return Err(invalid());
    }
    let required = (height - 1)
        .checked_mul(stride_bytes)
        .and_then(|n| n.checked_add(row_bytes))
        .ok_or_else(invalid)?;
    let total_px = width.checked_mul(height).ok_or_else(invalid)?;
    if rgba.len() < required {
        return Err(AlignError::BufferTooShort {
            actual: rgba.len(),
            required,
        });
    }
    if seed_x >= width || seed_y >= height {
        return Err(AlignError::SeedOutOfBounds {
            x: seed_x,
            y: seed_y,
            width,
            height,
        });
    }

    let seed_off = seed_y * stride_bytes + seed_x * 4;
    let target = target_rgb.unwrap_or([rgba[seed_off], rgba[seed_off + 1], rgba[seed_off + 2]]);

    let words = total_px.div_ceil(64);
    if scratch.visited_bits.len() < words {
        if scratch.dirty_bbox.take().is_some() {
            scratch.visited_bits.fill(0);
        }
        scratch.visited_bits.resize(words, 0);
    } else if let Some((d_min_x, d_min_y, d_max_x, d_max_y)) = scratch.dirty_bbox.take() {
        let prev_w = scratch.dirty_width;
        for y in d_min_y..=d_max_y {
            let bit_row = y * prev_w;
            let w0 = (bit_row + d_min_x) >> 6;
            let w1 = (bit_row + d_max_x) >> 6;
            scratch.visited_bits[w0..=w1].fill(0);
        }
    }
    scratch.dirty_width = width;
    scratch.stack.clear();

    Ok(match metric {
        ColorMetric::MaxChannel => dispatch_flood_fill(
            rgba,
            width,
            height,
            stride_bytes,
            row_bytes,
            seed_x,
            seed_y,
            max_pixels,
            &MaxChannelMatcher::new(target, tolerance),
            scratch,
        ),
        ColorMetric::Manhattan => dispatch_flood_fill(
            rgba,
            width,
            height,
            stride_bytes,
            row_bytes,
            seed_x,
            seed_y,
            max_pixels,
            &ManhattanMatcher {
                target: [
                    i32::from(target[0]),
                    i32::from(target[1]),
                    i32::from(target[2]),
                ],
                tol_man: i32::from(tolerance) * 3,
            },
            scratch,
        ),
        ColorMetric::Euclidean => {
            let tol = i32::from(tolerance);
            dispatch_flood_fill(
                rgba,
                width,
                height,
                stride_bytes,
                row_bytes,
                seed_x,
                seed_y,
                max_pixels,
                &EuclideanMatcher {
                    target: [
                        i32::from(target[0]),
                        i32::from(target[1]),
                        i32::from(target[2]),
                    ],
                    tol_euc_sq: tol * tol * 3,
                },
                scratch,
            )
        }
    })
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn flood_fill_inner<M: PixelMatcher, const CAPPED: bool>(
    rgba: &[u8],
    width: usize,
    height: usize,
    stride_bytes: usize,
    row_bytes: usize,
    seed_x: usize,
    seed_y: usize,
    cap: usize,
    matcher: &M,
    scratch: &mut AlignScratch,
) -> RegionBBox {
    let seed_row_base = seed_y * stride_bytes;
    let seed_row = rgba[seed_row_base..seed_row_base + row_bytes]
        .as_chunks::<4>()
        .0;
    if !matcher.matches(seed_row[seed_x]) {
        return RegionBBox {
            min_x: 0,
            min_y: 0,
            max_x: 0,
            max_y: 0,
            pixel_count: 0,
        };
    }

    let mut count = 1usize;
    let mut lx = seed_x;
    while lx > 0 && (!CAPPED || count < cap) && matcher.matches(seed_row[lx - 1]) {
        lx -= 1;
        if CAPPED {
            count += 1;
        }
    }
    let mut rx_excl = seed_x + 1;
    while rx_excl < width && (!CAPPED || count < cap) && matcher.matches(seed_row[rx_excl]) {
        rx_excl += 1;
        if CAPPED {
            count += 1;
        }
    }
    if !CAPPED {
        count = rx_excl - lx;
    }
    let rx = rx_excl - 1;
    let seed_bit_row = seed_y * width;
    mark_visited_range(
        &mut scratch.visited_bits,
        seed_bit_row + lx,
        seed_bit_row + rx_excl,
    );

    let mut min_x = lx;
    let mut max_x = rx;
    let mut min_y = seed_y;
    let mut max_y = seed_y;

    if !CAPPED || count < cap {
        if seed_y > 0 {
            scratch.stack.push((lx, rx, seed_y - 1, -1));
        }
        if seed_y + 1 < height {
            scratch.stack.push((lx, rx, seed_y + 1, 1));
        }
    }

    while let Some((x1, x2, y, dy)) = scratch.stack.pop() {
        if CAPPED && count >= cap {
            break;
        }
        let row_base = y * stride_bytes;
        let row_px = rgba[row_base..row_base + row_bytes].as_chunks::<4>().0;
        let bit_row = y * width;

        let mut x = x1;
        while x <= x2 && (!CAPPED || count < cap) {
            if is_visited(&scratch.visited_bits, bit_row + x) || !matcher.matches(row_px[x]) {
                x += 1;
                continue;
            }

            let mut run_l = x;
            if CAPPED {
                count += 1;
            }
            if x == x1 {
                while run_l > 0
                    && (!CAPPED || count < cap)
                    && !is_visited(&scratch.visited_bits, bit_row + run_l - 1)
                    && matcher.matches(row_px[run_l - 1])
                {
                    run_l -= 1;
                    if CAPPED {
                        count += 1;
                    }
                }
            }

            let mut run_r_excl = x + 1;
            while run_r_excl < width
                && (!CAPPED || count < cap)
                && !is_visited(&scratch.visited_bits, bit_row + run_r_excl)
                && matcher.matches(row_px[run_r_excl])
            {
                run_r_excl += 1;
                if CAPPED {
                    count += 1;
                }
            }
            if !CAPPED {
                count += run_r_excl - run_l;
            }
            let run_r = run_r_excl - 1;

            mark_visited_range(
                &mut scratch.visited_bits,
                bit_row + run_l,
                bit_row + run_r_excl,
            );

            if run_l < min_x {
                min_x = run_l;
            }
            if run_r > max_x {
                max_x = run_r;
            }
            if y < min_y {
                min_y = y;
            }
            if y > max_y {
                max_y = y;
            }

            if !CAPPED || count < cap {
                if let Some(ny) = y.checked_add_signed(dy)
                    && ny < height
                {
                    scratch.stack.push((run_l, run_r, ny, dy));
                }
                if let Some(py) = y.checked_add_signed(-dy)
                    && py < height
                {
                    if run_l < x1 {
                        scratch.stack.push((run_l, x1 - 1, py, -dy));
                    }
                    if run_r > x2 {
                        scratch.stack.push((x2 + 1, run_r, py, -dy));
                    }
                }
            }

            x = run_r_excl + 1;
        }
    }

    scratch.dirty_bbox = Some((min_x, min_y, max_x, max_y));

    RegionBBox {
        min_x,
        min_y,
        max_x,
        max_y,
        pixel_count: count,
    }
}

#[inline]
fn is_visited(bits: &[u64], idx: usize) -> bool {
    (bits[idx >> 6] & (1u64 << (idx & 63))) != 0
}

#[inline]
fn mark_visited_range(bits: &mut [u64], start_idx: usize, end_idx_excl: usize) {
    let first_word = start_idx >> 6;
    let last_word = (end_idx_excl - 1) >> 6;
    let start_mask = !0u64 << (start_idx & 63);
    let end_mask = !0u64 >> ((64 - (end_idx_excl & 63)) & 63);
    if first_word == last_word {
        bits[first_word] |= start_mask & end_mask;
    } else {
        bits[first_word] |= start_mask;
        bits[first_word + 1..last_word].fill(!0u64);
        bits[last_word] |= end_mask;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ass_core::AssTime;
    use std::collections::VecDeque;

    #[test]
    fn push_coord_into_matches_display_across_values() {
        let samples = [
            0.0,
            -0.0,
            1.0,
            -1.0,
            0.01,
            -0.01,
            0.05,
            0.1,
            0.25,
            0.5,
            0.99,
            12.34,
            -12.34,
            768.0,
            950.5,
            1920.0,
            12.345,
            0.001,
            1e-9,
            9_999_999_999_999.0,
            1e15,
            -1e20,
        ];
        let mut buf = String::new();
        for v in samples {
            buf.clear();
            push_coord_into(&mut buf, v);
            let norm = if v == 0.0 { 0.0 } else { v };
            assert_eq!(buf, format!("{norm}"), "mismatch for {v:?}");
        }
    }

    fn bfs_flood_fill_reference(
        rgba: &[u8],
        width: usize,
        height: usize,
        stride_bytes: usize,
        seed: (usize, usize),
        tolerance: u8,
        metric: ColorMetric,
    ) -> RegionBBox {
        let (seed_x, seed_y) = seed;
        let seed_off = seed_y * stride_bytes + seed_x * 4;
        let target = [rgba[seed_off], rgba[seed_off + 1], rgba[seed_off + 2]];
        let matches = |x: usize, y: usize| -> bool {
            let off = y * stride_bytes + x * 4;
            let dr = (i32::from(rgba[off]) - i32::from(target[0])).abs();
            let dg = (i32::from(rgba[off + 1]) - i32::from(target[1])).abs();
            let db = (i32::from(rgba[off + 2]) - i32::from(target[2])).abs();
            match metric {
                ColorMetric::MaxChannel => dr.max(dg).max(db) <= i32::from(tolerance),
                ColorMetric::Manhattan => dr + dg + db <= i32::from(tolerance) * 3,
                ColorMetric::Euclidean => {
                    let t = i32::from(tolerance);
                    dr * dr + dg * dg + db * db <= t * t * 3
                }
            }
        };
        let mut vis = vec![false; width * height];
        let mut q = VecDeque::new();
        vis[seed_y * width + seed_x] = true;
        q.push_back((seed_x, seed_y));
        let mut min_x = seed_x;
        let mut max_x = seed_x;
        let mut min_y = seed_y;
        let mut max_y = seed_y;
        let mut count = 0usize;
        while let Some((x, y)) = q.pop_front() {
            count += 1;
            min_x = min_x.min(x);
            max_x = max_x.max(x);
            min_y = min_y.min(y);
            max_y = max_y.max(y);
            for (dx, dy) in [(-1isize, 0isize), (1, 0), (0, -1), (0, 1)] {
                if let (Some(nx), Some(ny)) = (x.checked_add_signed(dx), y.checked_add_signed(dy))
                    && nx < width
                    && ny < height
                    && !vis[ny * width + nx]
                    && matches(nx, ny)
                {
                    vis[ny * width + nx] = true;
                    q.push_back((nx, ny));
                }
            }
        }
        RegionBBox {
            min_x,
            min_y,
            max_x,
            max_y,
            pixel_count: count,
        }
    }

    #[test]
    fn flood_fill_matches_bfs_reference_across_metrics_spiral_and_padded_stride() {
        let w = 67usize;
        let h = 53usize;
        let stride = w * 4 + 28; // padded stride
        let mut rgba = vec![10u8; h * stride];
        // Build a concave comb/spiral pattern with slight per-pixel colour variation.
        for y in 0..h {
            for x in 0..w {
                let is_fg = (y == 3 && (4..60).contains(&x))
                    || (y == 48 && (4..60).contains(&x))
                    || ((3..=48).contains(&y) && (x % 6 == 4 || x % 6 == 5))
                    || (y == 25 && (10..55).contains(&x));
                if is_fg {
                    let off = y * stride + x * 4;
                    #[allow(clippy::cast_possible_truncation)]
                    let jitter = ((x * 7 + y * 11) % 15) as u8;
                    rgba[off] = 200 + jitter;
                    rgba[off + 1] = 205u8.saturating_sub(jitter / 2);
                    rgba[off + 2] = 202 + (jitter % 5);
                    rgba[off + 3] = 255;
                }
            }
        }

        let mut scratch = AlignScratch::new();
        for metric in [
            ColorMetric::MaxChannel,
            ColorMetric::Manhattan,
            ColorMetric::Euclidean,
        ] {
            let got =
                flood_fill_region(&rgba, w, h, stride, 4, 3, None, 12, metric, 0, &mut scratch)
                    .expect("flood_fill");
            let want = bfs_flood_fill_reference(&rgba, w, h, stride, (4, 3), 12, metric);
            assert_eq!(got, want, "BFS mismatch for {metric:?}");
        }

        // 1x1 frame edge case
        let one = [120u8, 130, 140, 255];
        let r1 = flood_fill_region(
            &one,
            1,
            1,
            4,
            0,
            0,
            None,
            0,
            ColorMetric::MaxChannel,
            0,
            &mut scratch,
        )
        .expect("1x1");
        assert_eq!(
            r1,
            RegionBBox {
                min_x: 0,
                min_y: 0,
                max_x: 0,
                max_y: 0,
                pixel_count: 1,
            }
        );
    }

    #[test]
    fn flood_fills_sign_region_and_aligns_pos_for_an() {
        let w = 200usize;
        let h = 100usize;
        let mut rgba = vec![0u8; w * h * 4];
        // Draw a white 60x40 sign rectangle at (50..110, 20..60)
        for y in 20..60 {
            for x in 50..110 {
                let off = (y * w + x) * 4;
                rgba[off] = 240;
                rgba[off + 1] = 242;
                rgba[off + 2] = 238;
                rgba[off + 3] = 255;
            }
        }

        let mut scratch = AlignScratch::new();
        let res = align_to_video(
            &rgba,
            w,
            h,
            w * 4,
            75,
            35,
            AlignOptions {
                tolerance: 10,
                alignment: 5,
                play_res_x: 1920.0,
                play_res_y: 1080.0,
                ..AlignOptions::default()
            },
            &mut scratch,
        )
        .expect("align");

        assert_eq!(res.bbox.min_x, 50);
        assert_eq!(res.bbox.max_x, 109);
        assert_eq!(res.bbox.min_y, 20);
        assert_eq!(res.bbox.max_y, 59);
        assert_eq!(res.bbox.pixel_count, 60 * 40);
        assert_eq!(res.video_pos, (80.0, 40.0));

        let ev = AssEvent::dialogue(AssTime::from_cs(0), AssTime::from_cs(100), "Sign");
        let cmd = build_align_edit_command(0, &ev, res, Some(5)).expect("cmd");
        assert!(matches!(
            cmd,
            EditCommand::ModifyEventText { after, .. } if after == r"{\an5\pos(768,432)}Sign"
        ));

        // Re-aligning a line that already has \an and \pos replaces them across all blocks.
        let ev2 = AssEvent::dialogue(
            AssTime::from_cs(0),
            AssTime::from_cs(100),
            r"{\b1\an2\pos(100,200)}Si{\a3\move (1,2,3,4)}gn{\pos(10,20",
        );
        let cmd2 = build_align_edit_command(0, &ev2, res, Some(5)).expect("cmd2");
        assert!(matches!(
            cmd2,
            EditCommand::ModifyEventText { after, .. } if after == r"{\b1\an5\pos(768,432)}Sign{\pos(10,20"
        ));
    }

    #[test]
    fn scratch_growth_clears_stale_bits_and_max_pixels_is_strict() {
        let mut scratch = AlignScratch::new();
        let small = vec![200u8; 16 * 16 * 4];
        let r1 = flood_fill_region(
            &small,
            16,
            16,
            64,
            8,
            8,
            None,
            5,
            ColorMetric::MaxChannel,
            0,
            &mut scratch,
        )
        .expect("small");
        assert_eq!(r1.pixel_count, 256);

        // Grow to a larger frame: must not inherit stale visited_bits from 16x16.
        let large = vec![200u8; 64 * 64 * 4];
        let r2 = flood_fill_region(
            &large,
            64,
            64,
            256,
            32,
            32,
            None,
            5,
            ColorMetric::MaxChannel,
            0,
            &mut scratch,
        )
        .expect("large");
        assert_eq!(r2.pixel_count, 64 * 64);

        // Strict max_pixels cap inside scanline expansion
        let capped = flood_fill_region(
            &large,
            64,
            64,
            256,
            32,
            32,
            None,
            5,
            ColorMetric::MaxChannel,
            25,
            &mut scratch,
        )
        .expect("capped");
        assert_eq!(capped.pixel_count, 25);
    }

    #[test]
    fn concave_u_shape_flood_fill_and_seed_mismatch_error() {
        let w = 20usize;
        let h = 20usize;
        let mut rgba = vec![0u8; w * h * 4];
        // Draw a U-shape: left arm x=2..5, y=2..16; right arm x=12..15, y=2..16; bottom x=2..15, y=13..16
        for y in 2..16 {
            for x in 2..15 {
                let in_left = x < 5;
                let in_right = x >= 12;
                let in_bottom = y >= 13;
                if in_left || in_right || in_bottom {
                    let off = (y * w + x) * 4;
                    rgba[off] = 250;
                    rgba[off + 1] = 250;
                    rgba[off + 2] = 250;
                    rgba[off + 3] = 255;
                }
            }
        }

        let mut scratch = AlignScratch::new();
        let bbox = flood_fill_region(
            &rgba,
            w,
            h,
            w * 4,
            3,
            3,
            None,
            5,
            ColorMetric::MaxChannel,
            0,
            &mut scratch,
        )
        .expect("u-shape");
        assert_eq!(bbox.min_x, 2);
        assert_eq!(bbox.max_x, 14);
        assert_eq!(bbox.min_y, 2);
        assert_eq!(bbox.max_y, 15);

        // Target colour mismatch returns SeedMismatch error in align_to_video
        let err = align_to_video(
            &rgba,
            w,
            h,
            w * 4,
            3,
            3,
            AlignOptions {
                target_rgb: Some([10, 10, 10]),
                tolerance: 5,
                ..AlignOptions::default()
            },
            &mut scratch,
        )
        .expect_err("seed mismatch");
        assert_eq!(err, AlignError::SeedMismatch { x: 3, y: 3 });

        // Reject non-finite script_pos in build_align_edit_command
        let ev = AssEvent::dialogue(AssTime::from_cs(0), AssTime::from_cs(100), "Test");
        let bad_res = AlignResult {
            bbox,
            video_pos: (10.0, 10.0),
            script_pos: (f64::NAN, 100.0),
        };
        assert!(build_align_edit_command(0, &ev, bad_res, Some(5)).is_none());
    }

    #[test]
    fn flood_fill_rejects_overflow_and_align_guards_non_finite_play_res() {
        let mut scratch = AlignScratch::new();
        let err = flood_fill_region(
            &[0; 16],
            usize::MAX / 2,
            2,
            usize::MAX,
            0,
            0,
            None,
            10,
            ColorMetric::MaxChannel,
            0,
            &mut scratch,
        )
        .expect_err("must reject overflow");
        assert!(matches!(err, AlignError::InvalidFrame { .. }));

        let rgba = vec![200u8; 4 * 4 * 4];
        let res = align_to_video(
            &rgba,
            4,
            4,
            16,
            1,
            1,
            AlignOptions {
                play_res_x: f64::NAN,
                play_res_y: f64::INFINITY,
                ..AlignOptions::default()
            },
            &mut scratch,
        )
        .expect("finite fallback");
        assert!(res.script_pos.0.is_finite());
        assert!(res.script_pos.1.is_finite());
    }

    #[test]
    fn w14_build_align_edit_command_preserves_extradata_prefix() {
        let mut script = ass_core::ScriptFile::new_default();
        let ev_plain =
            AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(100), "{=42}Aligned line");
        let ev_tags = AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(100),
            r"{=7}{\an2\fnArial}Tagged line",
        );
        let ev_multi =
            AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(100), r"{=1=2}{\an2}Multi");
        let sec = script.ensure_events_section_mut();
        sec.push_event(ev_plain.clone());
        sec.push_event(ev_tags.clone());
        sec.push_event(ev_multi.clone());

        let rgba = vec![200u8; 4 * 4 * 4];
        let mut scratch = AlignScratch::new();
        let mut res = align_to_video(&rgba, 4, 4, 16, 1, 1, AlignOptions::default(), &mut scratch)
            .expect("align");
        res.script_pos = (100.0, 200.0);

        let c0 = build_align_edit_command(0, &ev_plain, res, Some(7)).expect("c0");
        c0.apply(&mut script).expect("apply c0");
        assert_eq!(
            script.events().next().expect("e0").text(),
            r"{=42}{\an7\pos(100,200)}Aligned line"
        );

        let c1 = build_align_edit_command(1, &ev_tags, res, Some(7)).expect("c1");
        c1.apply(&mut script).expect("apply c1");
        assert_eq!(
            script.events().nth(1).expect("e1").text(),
            r"{=7}{\fnArial\an7\pos(100,200)}Tagged line"
        );

        let c2 = build_align_edit_command(2, &ev_multi, res, Some(5)).expect("c2");
        c2.apply(&mut script).expect("apply c2");
        assert_eq!(
            script.events().nth(2).expect("e2").text(),
            r"{=1=2}{\an5\pos(100,200)}Multi"
        );
    }
}
