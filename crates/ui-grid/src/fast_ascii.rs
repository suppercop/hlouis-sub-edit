//! Pre-shaped printable ASCII glyph cache for zero-`HarfRust` cold-row painting during fast
//! scrolling and jumps (e.g. `Key::End` on 200k-line scripts).

use super::{Color32, FontId, Galley, HiddenTagMarker, Pos2, push_tag_marker_shapes};
use egui::Shape;
use std::sync::Arc;

/// Pre-shaped single-char galleys for printable ASCII `0x20..=0x7E` (95 characters).
#[derive(Clone)]
pub(crate) struct AsciiGalleyCache {
    galleys: [Option<(Arc<Galley>, f32)>; 95],
    key: (u32, u64),
    height: f32,
}

impl Default for AsciiGalleyCache {
    fn default() -> Self {
        Self {
            galleys: std::array::from_fn(|_| None),
            key: (0, 0),
            height: 12.0,
        }
    }
}

impl std::fmt::Debug for AsciiGalleyCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AsciiGalleyCache")
            .field("key", &self.key)
            .field("height", &self.height)
            .finish_non_exhaustive()
    }
}

#[inline]
pub(crate) fn is_printable_ascii(s: &str) -> bool {
    s.bytes().all(|b| (0x20..=0x7E).contains(&b))
}

impl AsciiGalleyCache {
    /// Ensures all 95 printable ASCII single-char galleys are shaped for `(font_bits, generation)`.
    pub(crate) fn ensure_ready(
        &mut self,
        ctx: &egui::Context,
        font_body: &FontId,
        font_bits: u32,
        generation: u64,
    ) {
        if self.key == (font_bits, generation) {
            return;
        }
        ctx.fonts_mut(|f| {
            for (i, b) in (0x20u8..=0x7Eu8).enumerate() {
                let mut s = String::with_capacity(1);
                s.push(char::from(b));
                let g = f.layout_no_wrap(s, font_body.clone(), Color32::PLACEHOLDER);
                let adv = g.size().x;
                if b == b'0' {
                    self.height = g.size().y;
                }
                self.galleys[i] = Some((g, adv));
            }
        });
        self.key = (font_bits, generation);
    }

    /// Pushes shapes for a numeric or ASS timestamp byte slice (`0..=9`, `:`, `.`, `-`) directly
    /// from the pre-shaped cache without any `HarfRust` shaping or `Painter` lock acquisitions.
    #[inline]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn push_numeric(
        &self,
        shapes: &mut Vec<Shape>,
        bytes: &[u8],
        cx: f32,
        cy: f32,
        col_w: f32,
        centered: bool,
        color: Color32,
    ) {
        if bytes.is_empty() {
            return;
        }
        let dy = cy - self.height * 0.5;
        let mut dx = if centered {
            let mut total_w = 0.0_f32;
            for &b in bytes {
                if !(0x20..=0x7E).contains(&b) {
                    return;
                }
                if let Some((_, adv)) = self.galleys[(b - 0x20) as usize] {
                    total_w += adv;
                } else {
                    return;
                }
            }
            cx + (col_w - total_w) * 0.5
        } else {
            cx + 4.0
        };
        for &b in bytes {
            if !(0x20..=0x7E).contains(&b) {
                return;
            }
            if let Some((ref g, adv)) = self.galleys[(b - 0x20) as usize] {
                shapes.push(Shape::galley(Pos2::new(dx, dy), Arc::clone(g), color));
                dx += adv;
            }
        }
    }

    /// Pushes shapes for a printable-ASCII text cell (with optional inline hidden-tag markers)
    /// directly from the pre-shaped cache, returning an optional final partially-overflowing
    /// glyph `(pos, galley)` that the caller can paint with `cell_rect` clipping.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn push_text_with_markers(
        &self,
        shapes: &mut Vec<Shape>,
        text: &str,
        offsets: &[u16],
        tag_marker: HiddenTagMarker,
        marker_d: f32,
        marker_adv: f32,
        marker_alpha: u8,
        cx: f32,
        cy: f32,
        col_w: f32,
        color: Color32,
    ) -> Option<(Pos2, Arc<Galley>)> {
        let mut dx = cx + 4.0;
        let max_x = cx + col_w;
        let dy = cy - self.height * 0.5;
        let marker_col = if offsets.is_empty() {
            Color32::TRANSPARENT
        } else {
            Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), marker_alpha)
        };
        let mut m_idx = 0usize;
        let m_len = offsets.len();

        for (byte_idx, &b) in text.as_bytes().iter().enumerate() {
            while m_idx < m_len && usize::from(offsets[m_idx]) == byte_idx {
                if dx + marker_adv <= max_x {
                    push_tag_marker_shapes(
                        shapes,
                        Pos2::new(dx + 0.5 * marker_adv, cy),
                        tag_marker,
                        marker_d,
                        marker_col,
                    );
                }
                dx += marker_adv;
                m_idx += 1;
            }
            if dx >= max_x {
                return None;
            }
            if !(0x20..=0x7E).contains(&b) {
                continue;
            }
            if let Some((ref g, adv)) = self.galleys[(b - 0x20) as usize] {
                if b == b' ' {
                    dx += adv;
                    continue;
                }
                if dx + adv <= max_x {
                    shapes.push(Shape::galley(Pos2::new(dx, dy), Arc::clone(g), color));
                    dx += adv;
                } else {
                    return Some((Pos2::new(dx, dy), Arc::clone(g)));
                }
            }
        }
        while m_idx < m_len {
            if dx + marker_adv > max_x {
                break;
            }
            push_tag_marker_shapes(
                shapes,
                Pos2::new(dx + 0.5 * marker_adv, cy),
                tag_marker,
                marker_d,
                marker_col,
            );
            dx += marker_adv;
            m_idx += 1;
        }
        None
    }

    /// Pushes shapes for a printable-ASCII string cell (Actor / Effect) without markers,
    /// returning an optional partially-overflowing glyph for `cell_rect` clipping.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn push_plain_ascii(
        &self,
        shapes: &mut Vec<Shape>,
        text: &str,
        cx: f32,
        cy: f32,
        col_w: f32,
        color: Color32,
    ) -> Option<(Pos2, Arc<Galley>)> {
        let mut dx = cx + 4.0;
        let max_x = cx + col_w;
        let dy = cy - self.height * 0.5;
        for &b in text.as_bytes() {
            if dx >= max_x {
                return None;
            }
            if !(0x20..=0x7E).contains(&b) {
                continue;
            }
            if let Some((ref g, adv)) = self.galleys[(b - 0x20) as usize] {
                if b == b' ' {
                    dx += adv;
                    continue;
                }
                if dx + adv <= max_x {
                    shapes.push(Shape::galley(Pos2::new(dx, dy), Arc::clone(g), color));
                    dx += adv;
                } else {
                    return Some((Pos2::new(dx, dy), Arc::clone(g)));
                }
            }
        }
        None
    }
}
