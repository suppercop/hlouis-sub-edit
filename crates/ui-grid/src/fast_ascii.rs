//! Pre-shaped printable ASCII glyph cache for zero-`HarfRust` cold-row painting during fast
//! scrolling and jumps (e.g. `Key::End` on 200k-line scripts).

use super::{
    CELL_LEFT_PAD, Color32, FontId, Galley, HiddenTagMarker, Pos2, format_u32_bytes,
    push_tag_marker_shapes, snap_px,
};
use egui::Shape;
use std::sync::Arc;

/// Pre-shaped single-char galleys for printable ASCII `0x20..=0x7E` (95 characters), plus common
/// 2-byte numeric/timestamp pairs (`"00".."99"`, `"0:".."9:"`, `":0"..":9"`, `"0.".."9."`,
/// `".0"..".9"`) so ASS timestamps never emit isolated digit shapes.
#[derive(Clone)]
pub(crate) struct AsciiGalleyCache {
    galleys: [Option<(Arc<Galley>, f32)>; 95],
    pair_digits: [Option<(Arc<Galley>, f32)>; 100],
    pair_digit_colon: [Option<(Arc<Galley>, f32)>; 10],
    pair_colon_digit: [Option<(Arc<Galley>, f32)>; 10],
    pair_digit_dot: [Option<(Arc<Galley>, f32)>; 10],
    pair_dot_digit: [Option<(Arc<Galley>, f32)>; 10],
    key: (u32, u64),
    height: f32,
}

impl Default for AsciiGalleyCache {
    fn default() -> Self {
        Self {
            galleys: std::array::from_fn(|_| None),
            pair_digits: std::array::from_fn(|_| None),
            pair_digit_colon: std::array::from_fn(|_| None),
            pair_colon_digit: std::array::from_fn(|_| None),
            pair_digit_dot: std::array::from_fn(|_| None),
            pair_dot_digit: std::array::from_fn(|_| None),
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
            let mut shape_pair = |a: u8, b: u8| {
                let mut s = String::with_capacity(2);
                s.push(char::from(a));
                s.push(char::from(b));
                let g = f.layout_no_wrap(s, font_body.clone(), Color32::PLACEHOLDER);
                let adv = g.size().x;
                (g, adv)
            };
            for a in b'0'..=b'9' {
                let da = usize::from(a - b'0');
                for b in b'0'..=b'9' {
                    let db = usize::from(b - b'0');
                    self.pair_digits[da * 10 + db] = Some(shape_pair(a, b));
                }
                self.pair_digit_colon[da] = Some(shape_pair(a, b':'));
                self.pair_colon_digit[da] = Some(shape_pair(b':', a));
                self.pair_digit_dot[da] = Some(shape_pair(a, b'.'));
                self.pair_dot_digit[da] = Some(shape_pair(b'.', a));
            }
        });
        self.key = (font_bits, generation);
    }

    #[inline]
    fn lookup_pair(&self, a: u8, b: u8) -> Option<(&Arc<Galley>, f32)> {
        let slot = if a.is_ascii_digit() && b.is_ascii_digit() {
            self.pair_digits[usize::from(a - b'0') * 10 + usize::from(b - b'0')].as_ref()
        } else if a.is_ascii_digit() && b == b':' {
            self.pair_digit_colon[usize::from(a - b'0')].as_ref()
        } else if a == b':' && b.is_ascii_digit() {
            self.pair_colon_digit[usize::from(b - b'0')].as_ref()
        } else if a.is_ascii_digit() && b == b'.' {
            self.pair_digit_dot[usize::from(a - b'0')].as_ref()
        } else if a == b'.' && b.is_ascii_digit() {
            self.pair_dot_digit[usize::from(b - b'0')].as_ref()
        } else {
            None
        };
        slot.map(|(g, adv)| (g, *adv))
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
        let mut pieces: [Option<(&Arc<Galley>, f32)>; 16] = [None; 16];
        let mut piece_count = 0usize;
        let mut total_w = 0.0_f32;
        if bytes.len() <= pieces.len() {
            let mut i = 0usize;
            while i < bytes.len() {
                let next = if i + 1 < bytes.len()
                    && let Some(pair) = self.lookup_pair(bytes[i], bytes[i + 1])
                {
                    i += 2;
                    pair
                } else {
                    let b = bytes[i];
                    if !(0x20..=0x7E).contains(&b) {
                        return;
                    }
                    let Some((ref g, adv)) = self.galleys[(b - 0x20) as usize] else {
                        return;
                    };
                    i += 1;
                    (g, adv)
                };
                total_w += next.1;
                pieces[piece_count] = Some(next);
                piece_count += 1;
            }
            let dy = cy - self.height * 0.5;
            let mut dx = if centered {
                cx + (col_w - total_w) * 0.5
            } else {
                cx + CELL_LEFT_PAD
            };
            for &(g, adv) in pieces[..piece_count].iter().flatten() {
                shapes.push(Shape::galley(Pos2::new(dx, dy), Arc::clone(g), color));
                dx += adv;
            }
            return;
        }
        let dy = cy - self.height * 0.5;
        let mut dx = if centered {
            let mut w = 0.0_f32;
            for &b in bytes {
                if !(0x20..=0x7E).contains(&b) {
                    return;
                }
                if let Some((_, adv)) = self.galleys[(b - 0x20) as usize] {
                    w += adv;
                } else {
                    return;
                }
            }
            cx + (col_w - w) * 0.5
        } else {
            cx + CELL_LEFT_PAD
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

    /// Pushes pre-shaped ASCII glyph/pair shape directly for non-negative integers `< 100`.
    #[inline]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn push_small_u32(
        &self,
        shapes: &mut Vec<Shape>,
        val: u32,
        cx: f32,
        cy: f32,
        col_w: f32,
        centered: bool,
        color: Color32,
    ) {
        let dy = cy - self.height * 0.5;
        let slot = if val < 10 {
            self.galleys[(b'0' as usize - 0x20) + val as usize].as_ref()
        } else if val < 100 {
            self.pair_digits[val as usize].as_ref()
        } else {
            None
        };
        if let Some((g, adv)) = slot {
            let dx = if centered {
                cx + (col_w - *adv) * 0.5
            } else {
                cx + CELL_LEFT_PAD
            };
            shapes.push(Shape::galley(Pos2::new(dx, dy), Arc::clone(g), color));
        }
    }

    /// Pushes shapes for a printable-ASCII text cell (with optional inline hidden-tag markers)
    /// directly from the pre-shaped cache, stopping cleanly at `cx + col_w` so overflowing glyphs
    /// never break the frame's unclipped shape batch.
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
    ) {
        let mut dx = cx + CELL_LEFT_PAD;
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
                    dx += marker_adv;
                    m_idx += 1;
                } else {
                    return;
                }
            }
            if dx >= max_x {
                return;
            }
            if !(0x20..=0x7E).contains(&b) {
                continue;
            }
            if let Some((ref g, adv)) = self.galleys[(b - 0x20) as usize] {
                if b == b' ' {
                    dx += adv;
                    continue;
                }
                if dx + adv <= max_x && dx + g.size().x <= max_x {
                    shapes.push(Shape::galley(Pos2::new(dx, dy), Arc::clone(g), color));
                    dx += adv;
                } else {
                    return;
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
    }

    /// Pushes shapes for a printable-ASCII string cell (`Actor` / `Effect` / `Second`) without
    /// markers, stopping cleanly at `cx + col_w` without breaking the frame's unclipped shape
    /// batch.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn push_plain_ascii(
        &self,
        shapes: &mut Vec<Shape>,
        text: &str,
        cx: f32,
        cy: f32,
        col_w: f32,
        color: Color32,
    ) {
        let mut dx = cx + CELL_LEFT_PAD;
        let max_x = cx + col_w;
        let dy = cy - self.height * 0.5;
        for &b in text.as_bytes() {
            if dx >= max_x {
                return;
            }
            if !(0x20..=0x7E).contains(&b) {
                continue;
            }
            if let Some((ref g, adv)) = self.galleys[(b - 0x20) as usize] {
                if b == b' ' {
                    dx += adv;
                    continue;
                }
                if dx + adv <= max_x && dx + g.size().x <= max_x {
                    shapes.push(Shape::galley(Pos2::new(dx, dy), Arc::clone(g), color));
                    dx += adv;
                } else {
                    return;
                }
            }
        }
    }

    /// Pushes a zero-allocation `[+N]` hidden-line pill badge near the right edge of the `Text`
    /// cell using pre-shaped printable ASCII glyphs (`W18-UI-17`).
    #[inline]
    fn layout_fold_badge(
        &self,
        hidden_count: usize,
        col_cx: f32,
        col_w: f32,
        ppp: f32,
    ) -> Option<([u8; 16], usize, f32, f32, f32)> {
        if hidden_count == 0 || col_w < 24.0 {
            return None;
        }
        let pill_right = snap_px(col_cx + col_w - 6.0, ppp);
        let min_left = snap_px(col_cx + 4.0, ppp);
        let max_pill_w = pill_right - min_left;
        if max_pill_w < 12.0 {
            return None;
        }

        let measure = |bytes: &[u8]| -> Option<f32> {
            let mut w = 0.0_f32;
            for &b in bytes {
                let (_, adv) = self.galleys[(b - 0x20) as usize].as_ref()?;
                w += *adv;
            }
            Some(w)
        };

        let try_fit = |bytes: &[u8]| -> Option<(f32, f32)> {
            let tw = measure(bytes)?;
            let pad = if tw + 10.0 <= max_pill_w {
                5.0_f32
            } else if tw + 4.0 <= max_pill_w {
                2.0_f32
            } else {
                return None;
            };
            Some((tw, (tw + pad * 2.0).min(max_pill_w)))
        };

        // 1. Full `[+N]`
        let mut buf = [0u8; 16];
        buf[0] = b'[';
        buf[1] = b'+';
        let mut num_buf = [0u8; 16];
        #[allow(clippy::cast_possible_truncation)]
        let digits = format_u32_bytes(hidden_count.min(u32::MAX as usize) as u32, &mut num_buf);
        let dlen = digits.len().min(13);
        buf[2..2 + dlen].copy_from_slice(&digits[..dlen]);
        buf[2 + dlen] = b']';
        let full_len = 3 + dlen;
        if let Some((tw, pill_w)) = try_fit(&buf[..full_len]) {
            let pill_left = snap_px((pill_right - pill_w).max(min_left), ppp);
            return Some((buf, full_len, tw, pill_left, pill_right));
        }

        // 2. Compact `[+Nk]` / `[+Nm]` for large fold counts.
        if hidden_count >= 1000 {
            let (scaled, suffix) = if hidden_count >= 1_000_000 {
                ((hidden_count / 1_000_000).min(9999), b'm')
            } else {
                ((hidden_count / 1000).min(999), b'k')
            };
            #[allow(clippy::cast_possible_truncation)]
            let sdigits = format_u32_bytes(scaled as u32, &mut num_buf);
            let slen = sdigits.len().min(12);
            buf[0] = b'[';
            buf[1] = b'+';
            buf[2..2 + slen].copy_from_slice(&sdigits[..slen]);
            buf[2 + slen] = suffix;
            buf[3 + slen] = b']';
            let compact_len = 4 + slen;
            if let Some((tw, pill_w)) = try_fit(&buf[..compact_len]) {
                let pill_left = snap_px((pill_right - pill_w).max(min_left), ppp);
                return Some((buf, compact_len, tw, pill_left, pill_right));
            }
        }

        // 3. Minimal `[+]` when digits do not fit.
        buf[0] = b'[';
        buf[1] = b'+';
        buf[2] = b']';
        if let Some((tw, pill_w)) = try_fit(&buf[..3]) {
            let pill_left = snap_px((pill_right - pill_w).max(min_left), ppp);
            return Some((buf, 3, tw, pill_left, pill_right));
        }

        None
    }

    /// Returns the horizontal width on the right side of the `Text` column reserved for a
    /// collapsed fold's `[+N]` pill badge (including a 4 px gap), or `0.0` when hidden.
    #[inline]
    pub(crate) fn fold_badge_reserved_width(
        &self,
        hidden_count: usize,
        col_cx: f32,
        col_w: f32,
        ppp: f32,
    ) -> f32 {
        let Some((_, _, _, pill_left, _)) =
            self.layout_fold_badge(hidden_count, col_cx, col_w, ppp)
        else {
            return 0.0;
        };
        ((col_cx + col_w - pill_left) + 4.0).clamp(0.0, col_w)
    }

    /// Returns the horizontal screen span `(pill_left, pill_right)` of a collapsed fold's
    /// `[+N]` pill badge for hit-testing (`#N5`), or `None` when hidden. Zero allocations.
    #[inline]
    pub(crate) fn fold_badge_x_range(
        &self,
        hidden_count: usize,
        col_cx: f32,
        col_w: f32,
        ppp: f32,
    ) -> Option<(f32, f32)> {
        let (_, _, _, pill_left, pill_right) =
            self.layout_fold_badge(hidden_count, col_cx, col_w, ppp)?;
        (pill_right > pill_left + 8.0).then_some((pill_left, pill_right))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn push_fold_badge(
        &self,
        shapes: &mut Vec<Shape>,
        hidden_count: usize,
        col_cx: f32,
        cy: f32,
        col_w: f32,
        row_h: f32,
        ppp: f32,
        pill_bg: Color32,
        pill_border: Color32,
        text_col: Color32,
    ) {
        let Some((buf, len, total_w, pill_left, pill_right)) =
            self.layout_fold_badge(hidden_count, col_cx, col_w, ppp)
        else {
            return;
        };
        let pill_h = (self.height + 2.0).min((row_h - 3.0).max(12.0));
        let pill_top = snap_px(cy - pill_h * 0.5, ppp);
        let pill_bot = snap_px(cy + pill_h * 0.5, ppp);
        if pill_right <= pill_left + 8.0 {
            return;
        }
        let pill_rect = egui::Rect::from_min_max(
            Pos2::new(pill_left, pill_top),
            Pos2::new(pill_right, pill_bot),
        );
        shapes.push(Shape::Rect(egui::epaint::RectShape::new(
            pill_rect,
            3.0,
            pill_bg,
            egui::Stroke::new(1.0 / ppp.clamp(0.5, 8.0), pill_border),
            egui::StrokeKind::Inside,
        )));
        let mut dx = pill_left + ((pill_rect.width() - total_w) * 0.5).max(1.0);
        let dy = cy - self.height * 0.5;
        let clip_right = pill_right.min(col_cx + col_w);
        for &b in &buf[..len] {
            if let Some((ref g, adv)) = self.galleys[(b - 0x20) as usize] {
                if dx + adv <= clip_right && dx + g.size().x <= clip_right {
                    shapes.push(Shape::galley(Pos2::new(dx, dy), Arc::clone(g), text_col));
                    dx += adv;
                } else {
                    break;
                }
            }
        }
    }
}
