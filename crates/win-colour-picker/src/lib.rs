//! Screen colour picker for Windows: the colour of the physical pixel under the cursor anywhere
//! on any monitor, plus magnifier data (e.g. a 9×9 block) around it.
//!
//! All coordinates are **physical pixels** in virtual-screen space: calls temporarily make the
//! calling thread per-monitor-DPI-aware (v2), so results are correct at any scaling factor and on
//! mixed-DPI setups even if the process itself is not DPI aware. No UI here; the colour dialog
//! draws the magnifier from [`Magnifier`] and polls [`ScreenSampler`] or [`pick_under_cursor`]
//! while picking.

#![deny(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

#[allow(unsafe_code)]
mod ffi;

use thiserror::Error;

/// Maximum supported magnifier radius (2049×2049 block).
const MAX_RADIUS: u32 = 1024;

/// Errors from screen sampling.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum PickError {
    /// The cursor position could not be read (e.g. no interactive desktop).
    #[error("cannot read cursor position: {0}")]
    Cursor(String),
    /// Screen capture failed (e.g. secure desktop, no interactive session).
    #[error("screen capture failed: {0}")]
    Capture(&'static str),
}

/// 8-bit RGB colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Rgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

/// Point in physical virtual-screen pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Point {
    pub x: i32,
    pub y: i32,
}

/// Rectangle in physical virtual-screen pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Rect {
    /// `true` if `p` lies inside the rectangle (overflow-safe across full `i32` range).
    #[must_use]
    pub const fn contains(&self, p: Point) -> bool {
        if self.width <= 0 || self.height <= 0 {
            return false;
        }
        let px = p.x as i64;
        let py = p.y as i64;
        let rx = self.x as i64;
        let ry = self.y as i64;
        px >= rx && py >= ry && px < rx + self.width as i64 && py < ry + self.height as i64
    }

    /// `true` if every pixel in `other` has an `i32`-representable coordinate and lies inside `self`.
    #[must_use]
    pub const fn contains_rect(&self, other: Self) -> bool {
        if self.width <= 0 || self.height <= 0 || other.width <= 0 || other.height <= 0 {
            return false;
        }
        let ox = other.x as i64;
        let oy = other.y as i64;
        let o_right = ox + other.width as i64;
        let o_bottom = oy + other.height as i64;
        if o_right - 1 > i32::MAX as i64 || o_bottom - 1 > i32::MAX as i64 {
            return false;
        }
        let rx = self.x as i64;
        let ry = self.y as i64;
        ox >= rx
            && oy >= ry
            && o_right <= rx + self.width as i64
            && o_bottom <= ry + self.height as i64
    }
}

/// Square block of pixels centred on [`Magnifier::center`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Magnifier {
    /// Centre pixel (physical virtual-screen coordinates).
    pub center: Point,
    /// Pixels from the centre to each edge (`4` → 9×9).
    pub radius: u32,
    /// Effective DPI of the monitor under the centre (96 = 100 %), if known.
    pub dpi: Option<u32>,
    /// Row-major pixels, top row first; `None` where the block extends past every monitor.
    pub pixels: Vec<Option<Rgb>>,
}

impl Magnifier {
    /// Side length in pixels (`2 * radius + 1`), saturating on extreme radii.
    #[must_use]
    pub const fn side(&self) -> u32 {
        self.radius.saturating_mul(2).saturating_add(1)
    }

    /// Pixel at offset (`dx`, `dy`) from the centre, each in `-radius..=radius`.
    #[must_use]
    pub fn at(&self, dx: i32, dy: i32) -> Option<Rgb> {
        if dx.unsigned_abs() > self.radius || dy.unsigned_abs() > self.radius {
            return None;
        }
        let r = i64::from(self.radius);
        let side = usize::try_from(r * 2 + 1).ok()?;
        let row = usize::try_from(i64::from(dy) + r).ok()?;
        let col = usize::try_from(i64::from(dx) + r).ok()?;
        let idx = row.checked_mul(side)?.checked_add(col)?;
        self.pixels.get(idx).copied().flatten()
    }

    /// The centre pixel's colour.
    #[must_use]
    pub fn center_colour(&self) -> Option<Rgb> {
        self.at(0, 0)
    }
}

/// Reusable GDI screen sampler that avoids per-poll DC/`DIBSection` creation and buffer churn
/// during 60 Hz eyedropper dragging.
pub struct ScreenSampler {
    capture: ffi::ReusableCapture,
    monitors: Vec<Rect>,
}

impl Default for ScreenSampler {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for ScreenSampler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScreenSampler")
            .field("monitors", &self.monitors.len())
            .finish_non_exhaustive()
    }
}

impl ScreenSampler {
    /// Creates a new reusable sampler.
    #[must_use]
    pub fn new() -> Self {
        Self {
            capture: ffi::ReusableCapture::new(),
            monitors: Vec::new(),
        }
    }

    /// Refreshes cached monitor rectangles and resets the cached screen DC (call on
    /// `WM_DISPLAYCHANGE` or start of pick session).
    pub fn refresh_monitors(&mut self) {
        let _dpi = ffi::PhysicalPixels::enter();
        self.capture.reset();
        self.monitors = ffi::monitor_rects();
    }

    /// Samples a single physical pixel at `p` reusing the cached GDI DC and `DIBSection` with zero
    /// per-poll allocations (`None` if `p` lies outside every cached monitor).
    ///
    /// # Errors
    /// [`PickError::Capture`] if the screen cannot be read.
    pub fn pixel_into(&mut self, p: Point) -> Result<Option<Rgb>, PickError> {
        let _dpi = ffi::PhysicalPixels::enter();
        if self.monitors.is_empty() {
            self.monitors = ffi::monitor_rects();
        }
        if !self.monitors.iter().any(|m| m.contains(p)) {
            return Ok(None);
        }
        let rect = Rect {
            x: p.x,
            y: p.y,
            width: 1,
            height: 1,
        };
        let mut rgb = None;
        self.capture
            .capture_with(rect, |bgra| {
                rgb = decode_single_pixel(bgra);
            })
            .map_err(PickError::Capture)?;
        Ok(rgb)
    }

    /// Cursor position in physical pixels paired with the colour sampled using this reusable GDI
    /// sampler (zero per-poll handle or heap allocations).
    ///
    /// # Errors
    /// See [`cursor_position`] and [`Self::pixel_into`].
    pub fn pick_under_cursor_into(&mut self) -> Result<(Point, Option<Rgb>), PickError> {
        let _dpi = ffi::PhysicalPixels::enter();
        let p = ffi::cursor_pos().map_err(|e| PickError::Cursor(e.message()))?;
        Ok((p, self.pixel_into(p)?))
    }

    /// Samples a `(2 * radius + 1)²` block centred on `center` into `out_pixels`, reusing the
    /// underlying GDI DC, `DIBSection`, and caller `Vec` with zero per-poll allocations.
    pub fn magnifier_into(
        &mut self,
        center: Point,
        radius: u32,
        out_pixels: &mut Vec<Option<Rgb>>,
    ) -> Result<Option<u32>, PickError> {
        let _dpi = ffi::PhysicalPixels::enter();
        if self.monitors.is_empty() {
            self.monitors = ffi::monitor_rects();
        }
        let clamped_r = radius.min(MAX_RADIUS);
        let r = i32::try_from(clamped_r).map_err(|_| PickError::Capture("radius"))?;
        let side = 2 * r + 1;
        let rect = Rect {
            x: center
                .x
                .checked_sub(r)
                .ok_or(PickError::Capture("x overflow"))?,
            y: center
                .y
                .checked_sub(r)
                .ok_or(PickError::Capture("y overflow"))?,
            width: side,
            height: side,
        };
        let monitors = &self.monitors;
        self.capture
            .capture_with(rect, |bgra| decode_into(bgra, rect, monitors, out_pixels))
            .map_err(PickError::Capture)?;
        Ok(ffi::dpi_at(center))
    }
}

/// Cursor position in physical pixels.
///
/// # Errors
/// [`PickError::Cursor`] if Windows refuses (no interactive desktop).
pub fn cursor_position() -> Result<Point, PickError> {
    let _dpi = ffi::PhysicalPixels::enter();
    ffi::cursor_pos().map_err(|e| PickError::Cursor(e.message()))
}

/// Bounds of the virtual screen (all monitors) in physical pixels.
#[must_use]
pub fn virtual_screen() -> Rect {
    let _dpi = ffi::PhysicalPixels::enter();
    ffi::virtual_screen()
}

fn magnifier_at_inner(center: Point, radius: u32) -> Result<Magnifier, PickError> {
    let monitors = ffi::monitor_rects();
    let clamped_r = radius.min(MAX_RADIUS);
    let r = i32::try_from(clamped_r).map_err(|_| PickError::Capture("radius"))?;
    let side = 2 * r + 1;
    let rect = Rect {
        x: center
            .x
            .checked_sub(r)
            .ok_or(PickError::Capture("x overflow"))?,
        y: center
            .y
            .checked_sub(r)
            .ok_or(PickError::Capture("y overflow"))?,
        width: side,
        height: side,
    };
    let mut cap = ffi::ReusableCapture::new();
    let mut pixels = Vec::new();
    cap.capture_with(rect, |bgra| decode_into(bgra, rect, &monitors, &mut pixels))
        .map_err(PickError::Capture)?;
    Ok(Magnifier {
        center,
        radius: clamped_r,
        dpi: ffi::dpi_at(center),
        pixels,
    })
}

/// Magnifier block of `(2 * radius + 1)²` physical pixels centred on `center`.
///
/// # Errors
/// [`PickError::Capture`] if the screen cannot be read.
pub fn magnifier_at(center: Point, radius: u32) -> Result<Magnifier, PickError> {
    let _dpi = ffi::PhysicalPixels::enter();
    magnifier_at_inner(center, radius)
}

/// Magnifier block centred on the cursor (`radius = 4` gives the 9×9 view).
///
/// # Errors
/// See [`cursor_position`] and [`magnifier_at`].
pub fn magnifier_under_cursor(radius: u32) -> Result<Magnifier, PickError> {
    let _dpi = ffi::PhysicalPixels::enter();
    let p = ffi::cursor_pos().map_err(|e| PickError::Cursor(e.message()))?;
    magnifier_at_inner(p, radius)
}

/// Colour of the physical pixel at `p` (`None` if `p` is outside every monitor).
///
/// # Errors
/// [`PickError::Capture`] if the screen cannot be read.
pub fn pixel_at(p: Point) -> Result<Option<Rgb>, PickError> {
    let _dpi = ffi::PhysicalPixels::enter();
    pixel_at_inner(p)
}

fn pixel_at_inner(p: Point) -> Result<Option<Rgb>, PickError> {
    if !ffi::point_on_any_monitor(p) {
        return Ok(None);
    }
    let rect = Rect {
        x: p.x,
        y: p.y,
        width: 1,
        height: 1,
    };
    let mut bgra = [0u8; 4];
    ffi::capture_bgra(rect, &mut bgra).map_err(PickError::Capture)?;
    Ok(Some(Rgb {
        r: bgra[2],
        g: bgra[1],
        b: bgra[0],
    }))
}

/// The cursor position and the colour of the pixel under it.
///
/// # Errors
/// See [`cursor_position`] and [`pixel_at`].
pub fn pick_under_cursor() -> Result<(Point, Option<Rgb>), PickError> {
    let _dpi = ffi::PhysicalPixels::enter();
    let p = ffi::cursor_pos().map_err(|e| PickError::Cursor(e.message()))?;
    Ok((p, pixel_at_inner(p)?))
}

/// Converts a single top-down 1×1 BGRA buffer to RGB without heap allocation.
#[inline]
fn decode_single_pixel(bgra: &[u8]) -> Option<Rgb> {
    let [b, g, r, _, ..] = bgra else {
        return None;
    };
    Some(Rgb {
        r: *r,
        g: *g,
        b: *b,
    })
}

/// Converts top-down BGRA rows of `rect` to RGB into `out`, masking pixels outside every monitor
/// in `monitors` (including staggered multi-monitor dead zones).
fn decode_into(bgra: &[u8], rect: Rect, monitors: &[Rect], out: &mut Vec<Option<Rgb>>) {
    let w = usize::try_from(rect.width).unwrap_or(0).max(1);
    let chunks = bgra.as_chunks::<4>().0;
    out.clear();
    out.reserve(chunks.len());
    // Fast path: when the entire capture rect lies within a single monitor, skip per-pixel
    // coordinate arithmetic and monitor hit-testing.
    if rect.width > 0
        && rect.height > 0
        && chunks.len() == w.saturating_mul(usize::try_from(rect.height).unwrap_or(0))
        && monitors.iter().any(|m| m.contains_rect(rect))
    {
        out.extend(chunks.iter().map(|px| {
            Some(Rgb {
                r: px[2],
                g: px[1],
                b: px[0],
            })
        }));
        return;
    }
    let base_x = i64::from(rect.x);
    let base_y = i64::from(rect.y);
    for (row_idx, row_px) in chunks.chunks(w).enumerate() {
        let py = base_y.saturating_add(i64::try_from(row_idx).unwrap_or(i64::MAX));
        let y_i32 = i32::try_from(py).ok();
        for (col_idx, px) in row_px.iter().enumerate() {
            let px_x = base_x.saturating_add(i64::try_from(col_idx).unwrap_or(i64::MAX));
            let inside = i32::try_from(px_x)
                .ok()
                .zip(y_i32)
                .is_some_and(|(x, y)| monitors.iter().any(|m| m.contains(Point { x, y })));
            out.push(inside.then_some(Rgb {
                r: px[2],
                g: px[1],
                b: px[0],
            }));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_swaps_bgr_and_masks_offscreen() {
        let rect = Rect {
            x: -1,
            y: 0,
            width: 2,
            height: 1,
        };
        let screen = Rect {
            x: 0,
            y: 0,
            width: 100,
            height: 100,
        };
        let mut px = Vec::new();
        decode_into(&[1, 2, 3, 0, 10, 20, 30, 0], rect, &[screen], &mut px);
        assert_eq!(
            px,
            vec![
                None,
                Some(Rgb {
                    r: 30,
                    g: 20,
                    b: 10
                })
            ]
        );
    }

    #[test]
    fn decode_masks_staggered_multimonitor_dead_zone() {
        let monitors = [
            Rect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
            Rect {
                x: 1920,
                y: 0,
                width: 2560,
                height: 1440,
            },
        ];
        // Row at y = 1200 spanning x = 1919 (dead zone under left monitor) and x = 1920 (right).
        let rect = Rect {
            x: 1919,
            y: 1200,
            width: 2,
            height: 1,
        };
        let mut px = Vec::new();
        decode_into(&[0, 0, 0, 0, 5, 6, 7, 0], rect, &monitors, &mut px);
        assert_eq!(px, vec![None, Some(Rgb { r: 7, g: 6, b: 5 })]);
    }

    #[test]
    fn magnifier_indexing_and_overflow_safety() {
        let pixels = (0..81u8).map(|i| Some(Rgb { r: i, g: 0, b: 0 })).collect();
        let m = Magnifier {
            center: Point::default(),
            radius: 4,
            dpi: None,
            pixels,
        };
        assert_eq!(m.side(), 9);
        assert_eq!(m.center_colour().unwrap().r, 40);
        assert_eq!(m.at(-4, -4).unwrap().r, 0);
        assert_eq!(m.at(4, 4).unwrap().r, 80);
        assert_eq!(m.at(1, 0).unwrap().r, 41);
        assert_eq!(m.at(0, 1).unwrap().r, 49);
        assert_eq!(m.at(5, 0), None);
        assert_eq!(m.at(i32::MIN, 0), None);
        assert_eq!(m.at(0, i32::MIN), None);

        let r = Rect {
            x: i32::MAX - 5,
            y: 0,
            width: 10,
            height: 10,
        };
        assert!(r.contains(Point { x: i32::MAX, y: 5 }));
        assert!(!r.contains(Point { x: i32::MIN, y: 5 }));
    }

    #[test]
    fn magnifier_matches_single_pixel_reads_from_one_bgra_frame() {
        let rect = Rect {
            x: 0,
            y: 0,
            width: 9,
            height: 9,
        };
        let left = Rect { width: 4, ..rect };
        let right = Rect {
            x: 4,
            width: 5,
            ..rect
        };
        let frame: Vec<u8> = (0..81u8).flat_map(|n| [n, n + 81, 200, 255]).collect();

        // Cover the uniform-monitor and split-monitor decoders on identical input.
        for monitors in [&[rect][..], &[left, right][..]] {
            let mut pixels = Vec::new();
            decode_into(&frame, rect, monitors, &mut pixels);
            let m = Magnifier {
                center: Point { x: 4, y: 4 },
                radius: 4,
                dpi: None,
                pixels,
            };
            assert_eq!(m.pixels.len(), 81);
            for (index, bgra) in frame.as_chunks::<4>().0.iter().enumerate() {
                let n = i32::try_from(index).expect("9x9 pixel index");
                let single = decode_single_pixel(bgra).expect("one BGRA pixel");
                assert_eq!(m.at(n % 9 - 4, n / 9 - 4), Some(single), "index {n}");
            }
        }
    }

    #[test]
    fn decode_single_pixel_swaps_bgr_to_rgb_and_handles_short_slices() {
        assert_eq!(decode_single_pixel(&[]), None);
        assert_eq!(decode_single_pixel(&[1, 2, 3]), None);
        assert_eq!(
            decode_single_pixel(&[12, 34, 56, 255]),
            Some(Rgb {
                r: 56,
                g: 34,
                b: 12
            })
        );
    }
}
