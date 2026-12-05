//! Motion-adaptive `BWDIF` (Weston 5-tap) + `7-Angle ESTDIF` deinterlacing with
//! comb detection and cold-seek spatial fallback (1:1 frame count).

use crate::color::DeinterlaceField;

trait SamplePlane {
    fn sample(&self, x: isize, y: isize, width: usize, height: usize) -> f32;
}

struct PlaneU8<'a> {
    data: &'a [u8],
    stride: usize,
}

impl SamplePlane for PlaneU8<'_> {
    #[inline]
    fn sample(&self, x: isize, y: isize, width: usize, height: usize) -> f32 {
        let cx = clamp_coord(x, width);
        let cy = clamp_coord(y, height);
        f32::from(self.data[cy * self.stride + cx]) / 255.0
    }
}

struct PlaneU16<'a> {
    data: &'a [u8],
    stride: usize,
    shift: u32,
    inv_max: f32,
}

impl SamplePlane for PlaneU16<'_> {
    #[inline]
    fn sample(&self, x: isize, y: isize, width: usize, height: usize) -> f32 {
        let cx = clamp_coord(x, width);
        let cy = clamp_coord(y, height);
        let off = cy * self.stride + cx * 2;
        let raw = u16::from_le_bytes([self.data[off], self.data[off + 1]]);
        f32::from(raw >> self.shift) * self.inv_max
    }
}

#[inline]
fn clamp_coord(v: isize, limit: usize) -> usize {
    if limit <= 1 {
        return 0;
    }
    let max_idx = isize::try_from(limit - 1).unwrap_or(isize::MAX);
    usize::try_from(v.clamp(0, max_idx)).unwrap_or(0)
}

#[inline]
#[allow(clippy::too_many_arguments)]
fn eval_bwdif_estdif<P: SamplePlane>(
    prev: &P,
    curr: &P,
    next: &P,
    x: isize,
    y: isize,
    width: usize,
    height: usize,
    has_temporal: bool,
) -> f32 {
    let h_isize = isize::try_from(height).unwrap_or(isize::MAX);
    let ym1 = if y == 0 { (h_isize - 1).min(1) } else { y - 1 };
    let yp1 = if y + 1 >= h_isize {
        (h_isize - 2).max(0)
    } else {
        y + 1
    };
    let ym3 = (y - 3).max(0);
    let yp3 = (y + 3).min(h_isize - 1);

    let top3 = curr.sample(x, ym3, width, height);
    let top1 = curr.sample(x, ym1, width, height);
    let mid = curr.sample(x, y, width, height);
    let bot1 = curr.sample(x, yp1, width, height);
    let bot3 = curr.sample(x, yp3, width, height);

    let weston_v = (0.526_001 * (top1 + bot1) - 0.026_001 * (top3 + bot3)).clamp(0.0, 1.0);

    // 7-Angle ESTDIF across horizontal shifts dx in -3..=3.
    let mut best_dx = 0isize;
    let mut best_score = f32::MAX;
    for dx in -3..=3isize {
        let mut sad = 0.0f32;
        for k in -1..=1isize {
            let top = curr.sample(x + dx + k, ym1, width, height);
            let bot = curr.sample(x - dx + k, yp1, width, height);
            sad += (top - bot).abs();
        }
        #[allow(clippy::cast_precision_loss)]
        let score = sad + 0.002 * (dx.abs() as f32);
        if score < best_score {
            best_score = score;
            best_dx = dx;
        }
    }

    let spatial = if best_dx == 0 {
        weston_v
    } else {
        f32::midpoint(
            curr.sample(x + best_dx, ym1, width, height),
            curr.sample(x - best_dx, yp1, width, height),
        )
    };

    if !has_temporal {
        return spatial;
    }

    let prev_mid = prev.sample(x, y, width, height);
    let next_mid = next.sample(x, y, width, height);
    let prev_top = prev.sample(x, ym1, width, height);
    let prev_bot = prev.sample(x, yp1, width, height);
    let next_top = next.sample(x, ym1, width, height);
    let next_bot = next.sample(x, yp1, width, height);

    let t0 = (prev_mid - next_mid).abs();
    let t1 = f32::midpoint((prev_top - top1).abs(), (prev_bot - bot1).abs());
    let t2 = f32::midpoint((next_top - top1).abs(), (next_bot - bot1).abs());
    let diff = (0.5 * t0).max(t1).max(t2);
    let comb = (mid - top1.max(bot1)).max(top1.min(bot1) - mid).max(0.0);

    if diff <= 1e-4 {
        // Cold seek with cloned prev/curr/next or stationary combed pixel: break comb spatially.
        return if comb > 0.025 { spatial } else { mid };
    }

    let temp_mid = f32::midpoint(prev_mid, next_mid);
    let lo = (top1.min(bot1) - diff).min(spatial);
    let hi = (top1.max(bot1) + diff).max(spatial);
    let weston_temp = temp_mid.clamp(lo, hi);

    let diff_weight = ((diff - 0.01) / 0.07).clamp(0.0, 1.0);
    let comb_weight = (comb / 0.04).clamp(0.0, 1.0);
    let blend = diff_weight.max(comb_weight);
    (weston_temp + (spatial - weston_temp) * blend).clamp(0.0, 1.0)
}

#[inline]
const fn keep_row_parity(field: DeinterlaceField) -> Option<usize> {
    match field {
        DeinterlaceField::Off => None,
        DeinterlaceField::TopFieldFirst => Some(0),
        DeinterlaceField::BottomFieldFirst => Some(1),
    }
}

/// Deinterlaces an 8-bit single-component plane (`NV12` luma or planar `Y`/`U`/`V`)
/// into `dst` (same `width x height x stride` geometry, 1:1 frame count).
///
/// When `prev`, `curr`, and `next` alias the same backing memory, cold-seek spatial
/// interpolation (`7-Angle ESTDIF` + Weston 5-tap) runs cleanly without temporal assumptions.
#[allow(clippy::too_many_arguments)]
pub fn deinterlace_plane_u8_into(
    prev: &[u8],
    curr: &[u8],
    next: &[u8],
    width: usize,
    height: usize,
    stride: usize,
    field: DeinterlaceField,
    dst: &mut [u8],
) {
    if width == 0 || height == 0 || stride < width {
        return;
    }
    let required = (height - 1) * stride + width;
    if prev.len() < required
        || curr.len() < required
        || next.len() < required
        || dst.len() < required
    {
        return;
    }

    let Some(keep_parity) = keep_row_parity(field) else {
        for y in 0..height {
            let off = y * stride;
            dst[off..off + width].copy_from_slice(&curr[off..off + width]);
        }
        return;
    };

    let has_temporal =
        !std::ptr::eq(prev.as_ptr(), curr.as_ptr()) || !std::ptr::eq(next.as_ptr(), curr.as_ptr());
    let prev_v = PlaneU8 { data: prev, stride };
    let curr_v = PlaneU8 { data: curr, stride };
    let next_v = PlaneU8 { data: next, stride };

    for y in 0..height {
        let off = y * stride;
        if (y & 1) == keep_parity {
            dst[off..off + width].copy_from_slice(&curr[off..off + width]);
            continue;
        }
        let y_i = isize::try_from(y).unwrap_or(0);
        for x in 0..width {
            let x_i = isize::try_from(x).unwrap_or(0);
            let v = eval_bwdif_estdif(
                &prev_v,
                &curr_v,
                &next_v,
                x_i,
                y_i,
                width,
                height,
                has_temporal,
            );
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            {
                dst[off + x] = (v * 255.0).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
}

/// Allocates and returns a deinterlaced 8-bit luma/planar frame (`stride * height` bytes).
#[must_use]
pub fn deinterlace_plane_u8(
    prev: &[u8],
    curr: &[u8],
    next: &[u8],
    width: usize,
    height: usize,
    stride: usize,
    field: DeinterlaceField,
) -> Vec<u8> {
    if width == 0 || height == 0 || stride < width {
        return Vec::new();
    }
    let mut out = vec![0u8; (height - 1) * stride + width];
    deinterlace_plane_u8_into(prev, curr, next, width, height, stride, field, &mut out);
    out
}

/// Deinterlaces a 10-bit little-endian luma plane (`YUV420P10LE` with `shift=0` or `P010LE` with `shift=6`)
/// into `dst` (byte slice of `u16` samples, `stride` in bytes).
#[allow(clippy::too_many_arguments)]
pub fn deinterlace_plane_u16_into(
    prev: &[u8],
    curr: &[u8],
    next: &[u8],
    width: usize,
    height: usize,
    stride_bytes: usize,
    shift: u32,
    field: DeinterlaceField,
    dst: &mut [u8],
) {
    let row_bytes = width.saturating_mul(2);
    if width == 0 || height == 0 || stride_bytes < row_bytes {
        return;
    }
    let required = (height - 1) * stride_bytes + row_bytes;
    if prev.len() < required
        || curr.len() < required
        || next.len() < required
        || dst.len() < required
    {
        return;
    }

    let Some(keep_parity) = keep_row_parity(field) else {
        for y in 0..height {
            let off = y * stride_bytes;
            dst[off..off + row_bytes].copy_from_slice(&curr[off..off + row_bytes]);
        }
        return;
    };

    let has_temporal =
        !std::ptr::eq(prev.as_ptr(), curr.as_ptr()) || !std::ptr::eq(next.as_ptr(), curr.as_ptr());
    let prev_v = PlaneU16 {
        data: prev,
        stride: stride_bytes,
        shift,
        inv_max: 1.0 / 1023.0,
    };
    let curr_v = PlaneU16 {
        data: curr,
        stride: stride_bytes,
        shift,
        inv_max: 1.0 / 1023.0,
    };
    let next_v = PlaneU16 {
        data: next,
        stride: stride_bytes,
        shift,
        inv_max: 1.0 / 1023.0,
    };

    for y in 0..height {
        let off = y * stride_bytes;
        if (y & 1) == keep_parity {
            dst[off..off + row_bytes].copy_from_slice(&curr[off..off + row_bytes]);
            continue;
        }
        let y_i = isize::try_from(y).unwrap_or(0);
        for x in 0..width {
            let x_i = isize::try_from(x).unwrap_or(0);
            let v = eval_bwdif_estdif(
                &prev_v,
                &curr_v,
                &next_v,
                x_i,
                y_i,
                width,
                height,
                has_temporal,
            );
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let code = ((v * 1023.0).round().clamp(0.0, 1023.0) as u16) << shift;
            let bytes = code.to_le_bytes();
            let px_off = off + x * 2;
            dst[px_off] = bytes[0];
            dst[px_off + 1] = bytes[1];
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn off_mode_copies_exact_bytes_and_preserves_frame_count() {
        let mut src = vec![0u8; 32 * 16];
        for (i, px) in src.iter_mut().enumerate() {
            *px = u8::try_from((i * 37) & 0xff).unwrap_or(0);
        }
        let out = deinterlace_plane_u8(&src, &src, &src, 32, 16, 32, DeinterlaceField::Off);
        assert_eq!(out, src);
    }

    #[test]
    fn tff_keeps_even_rows_and_cold_seek_eliminates_combing() {
        let w = 48usize;
        let h = 24usize;
        // Synthetic combed interlaced frame: even rows contain box at x=8..16, odd rows at x=24..32.
        let mut frame = vec![0u8; w * h];
        for y in 0..h {
            let x_start = if y % 2 == 0 { 8 } else { 24 };
            for x in x_start..(x_start + 8) {
                frame[y * w + x] = 240;
            }
        }
        let out = deinterlace_plane_u8(
            &frame,
            &frame,
            &frame,
            w,
            h,
            w,
            DeinterlaceField::TopFieldFirst,
        );
        // Kept even rows are untouched; reconstructed odd rows follow even-field box without ghost at x=24..32.
        for y in (0..h).step_by(2) {
            assert_eq!(&out[y * w..(y + 1) * w], &frame[y * w..(y + 1) * w]);
        }
        for y in (1..h).step_by(2) {
            for x in 24..32 {
                assert_eq!(
                    out[y * w + x],
                    0,
                    "combing tooth leaked into odd row {y} col {x}"
                );
            }
            for x in 8..16 {
                assert!(
                    out[y * w + x] >= 220,
                    "kept field structure missing at row {y} col {x}: {}",
                    out[y * w + x]
                );
            }
        }
    }

    #[test]
    fn estdif_7_angle_smoothly_reconstructs_diagonal_edge() {
        let w = 32usize;
        let h = 16usize;
        let mut frame = vec![0u8; w * h];
        // Diagonal bright stripe of slope dx/dy = +1 across kept even rows.
        for y in (0..h).step_by(2) {
            let cx = 20usize.saturating_sub(y);
            for dx in 0..4 {
                if cx + dx < w {
                    frame[y * w + cx + dx] = 220;
                }
            }
        }
        let out = deinterlace_plane_u8(
            &frame,
            &frame,
            &frame,
            w,
            h,
            w,
            DeinterlaceField::TopFieldFirst,
        );
        // At interpolated row y=5, center shifts to x=15 (between even row 4 x=16 and even row 6 x=14).
        let row5 = &out[5 * w..6 * w];
        assert!(
            row5[16] > 180,
            "expected bright diagonal pixel at x=16, got {}",
            row5[16]
        );
        assert!(
            row5[17] > 180,
            "expected bright diagonal pixel at x=17, got {}",
            row5[17]
        );
    }

    #[test]
    fn bwdif_preserves_static_texture_across_distinct_temporal_frames() {
        let w = 24usize;
        let h = 16usize;
        let mut frame = vec![40u8; w * h];
        // Valid non-combed horizontal 1px boundary: top half bright, bottom half dark, with 1px fine detail.
        for y in 0..8 {
            for x in 4..20 {
                frame[y * w + x] = 200;
            }
        }
        let prev = frame.clone();
        let next = frame.clone();
        let out = deinterlace_plane_u8(
            &prev,
            &frame,
            &next,
            w,
            h,
            w,
            DeinterlaceField::TopFieldFirst,
        );
        assert_eq!(out, frame);
    }

    #[test]
    fn p010_deinterlace_eliminates_comb_in_10bit() {
        let w = 32usize;
        let h = 16usize;
        let stride = w * 2;
        let mut frame = vec![0u8; stride * h];
        for y in 0..h {
            let x_range = if y % 2 == 0 { 4..10 } else { 18..24 };
            for x in x_range {
                let code = 900u16 << 6;
                let bytes = code.to_le_bytes();
                frame[y * stride + x * 2] = bytes[0];
                frame[y * stride + x * 2 + 1] = bytes[1];
            }
        }
        let mut dst = vec![0u8; stride * h];
        deinterlace_plane_u16_into(
            &frame,
            &frame,
            &frame,
            w,
            h,
            stride,
            6,
            DeinterlaceField::BottomFieldFirst,
            &mut dst,
        );
        // BottomFieldFirst keeps odd rows (x=18..24 bright) and reconstructs even rows without x=4..10 comb!
        for y in (0..h).step_by(2) {
            for x in 4..10 {
                let off = y * stride + x * 2;
                let v = u16::from_le_bytes([dst[off], dst[off + 1]]) >> 6;
                assert_eq!(v, 0, "expected comb removed at row {y} col {x}, got {v}");
            }
        }
    }
}
