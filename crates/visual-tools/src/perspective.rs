//! Pure-Rust 2D projective homography solver and ASS 3D perspective tag decomposition
//! matching Aegisub / `arch.Perspective` (`#![forbid(unsafe_code)]`).
//!
//! Solves a 4-corner planar homography mapping the local rectangle
//! `[-half_w, half_w] x [-half_h, half_h]` onto `[TL, TR, BR, BL]` in script space and
//! decomposes it into libass-exact `\pos`, `\org`, `\frz`, `\fry`, `\frx`, `\fscx`, `\fscy`,
//! `\fax`, and `\fay` tags, handling degenerate, collinear, or self-intersecting quads without
//! `NaN` or `Inf`.

use crate::{Modifiers, Vec2, constrained_delta};
use std::fmt::Write as _;

/// Libass / `VSFilter` virtual camera distance `screen_z` for a given `PlayResY`.
#[inline]
#[must_use]
pub fn libass_screen_z(play_res_y: f64) -> f64 {
    let ry = if play_res_y.is_finite() {
        play_res_y.max(1.0)
    } else {
        1080.0
    };
    312.5 * (ry / 200.0)
}

/// ASS perspective override tags produced by [`solve_perspective_quad`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PerspectiveTags {
    pub pos: Vec2,
    pub org: Vec2,
    pub frx: f64,
    pub fry: f64,
    pub frz: f64,
    pub fscx: f64,
    pub fscy: f64,
    pub fax: f64,
    pub fay: f64,
}

/// Normalized planar 3x3 homography (`h[8] = 1.0`) mapping local plane coordinates `(lx, ly)`
/// to script/quad coordinates `(x', y')`:
///
/// ```text
/// w  = h[6] * lx + h[7] * ly + 1.0
/// x' = (h[0] * lx + h[1] * ly + h[2]) / w
/// y' = (h[3] * lx + h[4] * ly + h[5]) / w
/// ```
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlanarHomography {
    pub h: [f64; 8],
}

impl PlanarHomography {
    /// Forward-projects a local coordinate `(lx, ly)` through the planar homography.
    #[inline]
    #[must_use]
    pub fn project(&self, lx: f64, ly: f64) -> Option<Vec2> {
        let w = self.h[6] * lx + self.h[7] * ly + 1.0;
        if !w.is_finite() || w.abs() < 1e-6 {
            return None;
        }
        let x = (self.h[0] * lx + self.h[1] * ly + self.h[2]) / w;
        let y = (self.h[3] * lx + self.h[4] * ly + self.h[5]) / w;
        if x.is_finite() && y.is_finite() {
            Some(Vec2::new(x, y))
        } else {
            None
        }
    }

    /// Inverse-projects a script coordinate `(sx, sy)` back into local rectangle coordinates.
    #[must_use]
    pub fn unproject(&self, sx: f64, sy: f64) -> Option<Vec2> {
        if !sx.is_finite() || !sy.is_finite() {
            return None;
        }
        let [h0, h1, h2, h3, h4, h5, h6, h7] = self.h;
        // 3x3 adjugate columns for inverse of [[h0,h1,h2],[h3,h4,h5],[h6,h7,1]]
        let c00 = h4 - h5 * h7;
        let c01 = h2 * h7 - h1;
        let c02 = h1 * h5 - h2 * h4;
        let c10 = h5 * h6 - h3;
        let c11 = h0 - h2 * h6;
        let c12 = h2 * h3 - h0 * h5;
        let c20 = h3 * h7 - h4 * h6;
        let c21 = h1 * h6 - h0 * h7;
        let c22 = h0 * h4 - h1 * h3;
        let det = h0 * c00 + h1 * c10 + h2 * c20;
        if !det.is_finite() || det.abs() < 1e-12 {
            return None;
        }
        let inv_det = 1.0 / det;
        let denom_w = (c20 * sx + c21 * sy + c22) * inv_det;
        if !denom_w.is_finite() || denom_w.abs() < 1e-6 {
            return None;
        }
        let local_x = (c00 * sx + c01 * sy + c02) * inv_det / denom_w;
        let local_y = (c10 * sx + c11 * sy + c12) * inv_det / denom_w;
        if local_x.is_finite() && local_y.is_finite() {
            Some(Vec2::new(local_x, local_y))
        } else {
            None
        }
    }
}

/// Validates `[TL, TR, BR, BL]` finiteness and non-collinear convexity (rejecting zero-area,
/// collinear, or self-intersecting bowtie quads).
#[must_use]
pub fn is_valid_perspective_quad(quad: [Vec2; 4]) -> bool {
    for p in quad {
        if !p.x.is_finite() || !p.y.is_finite() {
            return false;
        }
    }
    let mut positive: Option<bool> = None;
    for i in 0..4 {
        let p0 = quad[i];
        let p1 = quad[(i + 1) % 4];
        let p2 = quad[(i + 2) % 4];
        let cross = (p1.x - p0.x) * (p2.y - p1.y) - (p1.y - p0.y) * (p2.x - p1.x);
        if !cross.is_finite() || cross.abs() < 1e-4 {
            return false;
        }
        let is_pos = cross > 0.0;
        match positive {
            None => positive = Some(is_pos),
            Some(prev) if prev != is_pos => return false,
            _ => {}
        }
    }
    true
}

/// Solves an 8x8 linear system `A x = b` via Gaussian elimination with partial pivoting.
fn solve_linear_8(mut a: [[f64; 9]; 8]) -> Option<[f64; 8]> {
    for col in 0..8 {
        let mut pivot = col;
        let mut max_val = a[col][col].abs();
        for (row, r_vals) in a.iter().enumerate().skip(col + 1) {
            let v = r_vals[col].abs();
            if v > max_val {
                max_val = v;
                pivot = row;
            }
        }
        if !max_val.is_finite() || max_val < 1e-12 {
            return None;
        }
        if pivot != col {
            a.swap(col, pivot);
        }
        let diag = a[col][col];
        for entry in &mut a[col][col..=8] {
            *entry /= diag;
        }
        for row in 0..8 {
            if row == col {
                continue;
            }
            let factor = a[row][col];
            if factor.abs() < 1e-15 {
                continue;
            }
            let pivot_row = a[col];
            for c in col..=8 {
                a[row][c] -= factor * pivot_row[c];
            }
        }
    }
    let mut x = [0.0; 8];
    for (i, row) in a.iter().enumerate() {
        let val = row[8];
        if !val.is_finite() {
            return None;
        }
        x[i] = val;
    }
    Some(x)
}

/// Solves the planar 2D projective homography mapping `[-half_w, half_w] x [-half_h, half_h]`
/// onto `quad` (`[TL, TR, BR, BL]`). Returns `None` for degenerate, collinear, or bowtie quads.
#[must_use]
pub fn solve_planar_homography(
    quad: [Vec2; 4],
    half_w: f64,
    half_h: f64,
) -> Option<PlanarHomography> {
    if !half_w.is_finite() || !half_h.is_finite() || half_w <= 0.0 || half_h <= 0.0 {
        return None;
    }
    if !is_valid_perspective_quad(quad) {
        return None;
    }
    let hw = half_w.max(1.0);
    let hh = half_h.max(1.0);
    let src = [
        Vec2::new(-hw, -hh),
        Vec2::new(hw, -hh),
        Vec2::new(hw, hh),
        Vec2::new(-hw, hh),
    ];

    let mut m = [[0.0_f64; 9]; 8];
    for i in 0..4 {
        let sx = src[i].x;
        let sy = src[i].y;
        let dx = quad[i].x;
        let dy = quad[i].y;
        m[2 * i] = [sx, sy, 1.0, 0.0, 0.0, 0.0, -dx * sx, -dx * sy, dx];
        m[2 * i + 1] = [0.0, 0.0, 0.0, sx, sy, 1.0, -dy * sx, -dy * sy, dy];
    }
    let h = solve_linear_8(m)?;
    // Ensure every quad corner stays in front of the camera singularity (w > 0).
    for corner in src {
        let w = h[6] * corner.x + h[7] * corner.y + 1.0;
        if !w.is_finite() || w <= 1e-5 {
            return None;
        }
    }
    Some(PlanarHomography { h })
}

/// Decomposes a solved [`PlanarHomography`] into exact libass 3D transform tags
/// (`\pos`, `\org`, `\frz`, `\fry`, `\frx`, `\fscx`, `\fscy`, `\fax`, `\fay`).
#[must_use]
pub fn decompose_homography_to_ass(
    homog: &PlanarHomography,
    play_res_y: f64,
) -> Option<PerspectiveTags> {
    let h = &homog.h;
    let screen_z = libass_screen_z(play_res_y);

    // Local center (0, 0) maps to (h[2], h[5]) -> exact \pos and \org anchor.
    let ox = h[2];
    let oy = h[5];
    if !ox.is_finite() || !oy.is_finite() {
        return None;
    }

    // 3D basis vectors in camera coordinates shifted to origin (ox, oy, 0).
    let u = [h[0] - ox * h[6], h[3] - oy * h[6], screen_z * h[6]];
    let v = [h[1] - ox * h[7], h[4] - oy * h[7], screen_z * h[7]];

    // Keep true oriented normal `u x v` (without forcing `nz >= 0`) so both CW and
    // reflection/flipped quads decompose to strictly positive `fscx > 0` and `fscy > 0`
    // via 3D `frx` / `fry` rotation (libass clamps negative `\fscy` to 0).
    let mut nx = u[1] * v[2] - u[2] * v[1];
    let mut ny = u[2] * v[0] - u[0] * v[2];
    let mut nz = u[0] * v[1] - u[1] * v[0];
    let nlen = (nx * nx + ny * ny + nz * nz).sqrt();
    if !nlen.is_finite() || nlen < 1e-12 {
        return None;
    }
    nx /= nlen;
    ny /= nlen;
    nz /= nlen;

    // Decompose n = Rx(frx) * Ry(fry) * (0, 0, 1).
    let yaw_y = nx.clamp(-1.0, 1.0).asin();
    let pitch_x = (-ny).atan2(nz);

    // Un-rotate basis vectors by Ry(-fry) * Rx(-frx) into the z = 0 plane.
    let (sin_pitch, cos_pitch) = pitch_x.sin_cos();
    let (sin_yaw, cos_yaw) = yaw_y.sin_cos();
    let unrot = |w: [f64; 3]| -> (f64, f64) {
        let x1 = w[0];
        let y1 = w[1] * cos_pitch + w[2] * sin_pitch;
        let z1 = -w[1] * sin_pitch + w[2] * cos_pitch;
        let x2 = x1 * cos_yaw - z1 * sin_yaw;
        (x2, y1)
    };
    let (ux, uy) = unrot(u);
    let (vx, vy) = unrot(v);

    // Factor in-plane 2x2 matrix into Rz(frz) * [[sx, sx*fax], [0, sy]].
    let sx = ux.hypot(uy);
    if !sx.is_finite() || sx < 1e-6 {
        return None;
    }
    let roll_z = (-uy).atan2(ux);
    let (sin_roll, cos_roll) = roll_z.sin_cos();
    let shear_x = vx * cos_roll - vy * sin_roll;
    let sy = vx * sin_roll + vy * cos_roll;
    if !sy.is_finite() || sy <= 1e-6 {
        return None;
    }
    let fax = shear_x / sx;
    if !fax.is_finite() {
        return None;
    }

    let clean = |val: f64| if val.abs() < 1e-4 { 0.0 } else { val };
    let tags = PerspectiveTags {
        pos: Vec2::new(ox, oy),
        org: Vec2::new(ox, oy),
        frx: clean(pitch_x.to_degrees()),
        fry: clean(yaw_y.to_degrees()),
        frz: clean(roll_z.to_degrees()),
        fscx: sx * 100.0,
        fscy: sy * 100.0,
        fax: clean(fax),
        fay: 0.0,
    };
    if !(tags.frx.is_finite()
        && tags.fry.is_finite()
        && tags.frz.is_finite()
        && tags.fscx.is_finite()
        && tags.fscy.is_finite()
        && tags.fax.is_finite())
    {
        return None;
    }
    Some(tags)
}

/// Solves for the ASS 3D perspective tags (`\pos`, `\org`, `\frz`, `\fry`, `\frx`, `\fscx`,
/// `\fscy`, `\fax`, `\fay`) from 4 quad corners `[TL, TR, BR, BL]` in script space.
#[must_use]
pub fn solve_perspective_quad(
    quad: [Vec2; 4],
    half_w: f64,
    half_h: f64,
    play_res_y: f64,
) -> Option<PerspectiveTags> {
    let homog = solve_planar_homography(quad, half_w, half_h)?;
    decompose_homography_to_ass(&homog, play_res_y)
}

/// Forward-projects a local point `(lx, ly)` through libass / `VSFilter` 3D perspective tags.
#[must_use]
pub fn project_perspective_point(
    tags: &PerspectiveTags,
    lx: f64,
    ly: f64,
    screen_z: f64,
) -> Option<Vec2> {
    let sx = tags.fscx / 100.0;
    let sy = tags.fscy / 100.0;
    let x1 = sx * (lx + tags.fax * ly);
    let y1 = sy * (tags.fay * lx + ly);

    let (sin_z, cos_z) = tags.frz.to_radians().sin_cos();
    let xz = x1 * cos_z + y1 * sin_z;
    let yz = -x1 * sin_z + y1 * cos_z;

    let (sin_pitch_y, cos_pitch_y) = tags.fry.to_radians().sin_cos();
    let xy = xz * cos_pitch_y;
    let yy = yz;
    let zy = -xz * sin_pitch_y;

    let (sin_roll_x, cos_roll_x) = tags.frx.to_radians().sin_cos();
    let xx = xy;
    let yx = yy * cos_roll_x - zy * sin_roll_x;
    let zx = yy * sin_roll_x + zy * cos_roll_x;

    let w = screen_z + zx;
    if !w.is_finite() || w.abs() < 1e-6 {
        return None;
    }
    let scale = screen_z / w;
    let px = tags.org.x + xx * scale;
    let py = tags.org.y + yx * scale;
    if px.is_finite() && py.is_finite() {
        Some(Vec2::new(px, py))
    } else {
        None
    }
}

/// Computes an updated perspective quad when dragging corner `corner_idx` from `start_quad`
/// with optional `Ctrl` aspect-ratio lock (proportional scale about opposite corner) or `Shift`
/// horizontal/vertical axis lock.
#[must_use]
pub fn constrain_perspective_corner_drag(
    start_quad: [Vec2; 4],
    corner_idx: usize,
    start_script: Vec2,
    cur_script: Vec2,
    mods: Modifiers,
) -> [Vec2; 4] {
    let ci = corner_idx.min(3);
    let mut quad = start_quad;
    if mods.ctrl {
        let opp = start_quad[(ci + 2) % 4];
        let diag_x = start_quad[ci].x - opp.x;
        let diag_y = start_quad[ci].y - opp.y;
        let diag_len2 = diag_x * diag_x + diag_y * diag_y;
        if diag_len2 > 1e-6 {
            let cand_x = start_quad[ci].x + (cur_script.x - start_script.x) - opp.x;
            let cand_y = start_quad[ci].y + (cur_script.y - start_script.y) - opp.y;
            let scale = ((cand_x * diag_x + cand_y * diag_y) / diag_len2).max(0.05);
            for (i, q) in start_quad.iter().enumerate() {
                quad[i] = Vec2::new(opp.x + (q.x - opp.x) * scale, opp.y + (q.y - opp.y) * scale);
            }
            return quad;
        }
    }
    let delta = constrained_delta(start_script, cur_script, mods);
    quad[ci] = Vec2::new(start_quad[ci].x + delta.x, start_quad[ci].y + delta.y);
    quad
}

/// Rotates all 4 corners of `start_quad` around its centroid by `delta_rad`.
#[must_use]
pub fn rotate_quad_around_center(start_quad: [Vec2; 4], delta_rad: f64) -> [Vec2; 4] {
    if !delta_rad.is_finite() {
        return start_quad;
    }
    let cx = 0.25 * (start_quad[0].x + start_quad[1].x + start_quad[2].x + start_quad[3].x);
    let cy = 0.25 * (start_quad[0].y + start_quad[1].y + start_quad[2].y + start_quad[3].y);
    let (s, c) = delta_rad.sin_cos();
    std::array::from_fn(|i| {
        let dx = start_quad[i].x - cx;
        let dy = start_quad[i].y - cy;
        Vec2::new(cx + dx * c - dy * s, cy + dx * s + dy * c)
    })
}

/// Applies all ASS override tags from `tags` (`\pos`, `\org`, `\frz`, `\fry`, `\frx`, `\fscx`,
/// `\fscy`, `\fax`, `\fay`) into `out` in a single linear pass, reusing `out` without extra scans.
pub fn apply_perspective_tags_into(
    base_text: &str,
    tags: &PerspectiveTags,
    tag_buf: &mut String,
    scratch: &mut String,
    out: &mut String,
) {
    let _ = (tag_buf, scratch);
    out.clear();
    out.reserve(base_text.len() + 128);
    let prefix_len = if base_text.as_bytes().starts_with(b"{=") {
        ass_core::extradata::event_extradata_prefix_len(base_text)
    } else {
        0
    };
    out.push_str(&base_text[..prefix_len]);
    let rest = &base_text[prefix_len..];
    let bytes = rest.as_bytes();
    if bytes.first() == Some(&b'{')
        && let Some(close) = bytes.iter().position(|&b| b == b'}')
    {
        let inner = &rest[1..close];
        out.push('{');
        copy_body_stripping_perspective_tags(inner, out);
        write_all_perspective_tags(out, tags);
        out.push_str(&rest[close..]);
    } else {
        out.push('{');
        write_all_perspective_tags(out, tags);
        out.push('}');
        out.push_str(rest);
    }
}

#[inline]
fn write_all_perspective_tags(out: &mut String, tags: &PerspectiveTags) {
    let _ = write!(
        out,
        r"\pos({:.2},{:.2})\org({:.2},{:.2})\frz{:.2}\fry{:.2}\frx{:.2}\fscx{:.2}\fscy{:.2}\fax{:.4}\fay{:.4}",
        tags.pos.x,
        tags.pos.y,
        tags.org.x,
        tags.org.y,
        tags.frz,
        tags.fry,
        tags.frx,
        tags.fscx,
        tags.fscy,
        tags.fax,
        tags.fay,
    );
}

#[inline]
fn is_perspective_tag(seg: &str) -> bool {
    matches_tag_name(seg, "pos")
        || matches_tag_name(seg, "move")
        || matches_tag_name(seg, "org")
        || matches_tag_name(seg, "frz")
        || matches_tag_name(seg, "fr")
        || matches_tag_name(seg, "fry")
        || matches_tag_name(seg, "frx")
        || matches_tag_name(seg, "fscx")
        || matches_tag_name(seg, "fscy")
        || matches_tag_name(seg, "fax")
        || matches_tag_name(seg, "fay")
}

fn copy_body_stripping_perspective_tags(inner: &str, out: &mut String) {
    let ib = inner.as_bytes();
    let mut i = 0usize;
    let mut parens = 0usize;
    let mut span_start = 0usize;
    while i < ib.len() {
        if ib[i] == b'\\' && parens == 0 {
            if span_start < i {
                out.push_str(&inner[span_start..i]);
            }
            let mut end = i + 1;
            let mut local_p = 0usize;
            while end < ib.len() {
                if ib[end] == b'(' {
                    local_p += 1;
                } else if ib[end] == b')' {
                    local_p = local_p.saturating_sub(1);
                } else if ib[end] == b'\\' && local_p == 0 {
                    break;
                }
                end += 1;
            }
            let seg = &inner[i + 1..end];
            if !is_perspective_tag(seg) {
                out.push_str(&inner[i..end]);
            }
            i = end;
            span_start = i;
        } else {
            if ib[i] == b'(' {
                parens += 1;
            } else if ib[i] == b')' {
                parens = parens.saturating_sub(1);
            }
            i += 1;
        }
    }
    if span_start < ib.len() {
        out.push_str(&inner[span_start..]);
    }
}

#[allow(dead_code)]
fn upsert_persp_tag_into(
    text: &str,
    tag_name: &str,
    also_remove: Option<&str>,
    formatted: &str,
    out: &mut String,
) {
    out.clear();
    let prefix_len = if text.as_bytes().starts_with(b"{=") {
        ass_core::extradata::event_extradata_prefix_len(text)
    } else {
        0
    };
    out.push_str(&text[..prefix_len]);
    let rest = &text[prefix_len..];
    let bytes = rest.as_bytes();
    if bytes.first() == Some(&b'{')
        && let Some(close) = bytes.iter().position(|&b| b == b'}')
    {
        let inner = &rest[1..close];
        out.push('{');
        // Copy tags outside `\t(...)` skipping matching tag_name / also_remove,
        // copying non-matching UTF-8 spans intact.
        let ib = inner.as_bytes();
        let mut i = 0usize;
        let mut parens = 0usize;
        let mut span_start = 0usize;
        while i < ib.len() {
            if ib[i] == b'\\' && parens == 0 {
                if span_start < i {
                    out.push_str(&inner[span_start..i]);
                }
                let mut end = i + 1;
                let mut local_p = 0usize;
                while end < ib.len() {
                    if ib[end] == b'(' {
                        local_p += 1;
                    } else if ib[end] == b')' {
                        local_p = local_p.saturating_sub(1);
                    } else if ib[end] == b'\\' && local_p == 0 {
                        break;
                    }
                    end += 1;
                }
                let seg = &inner[i + 1..end];
                let matches = matches_tag_name(seg, tag_name)
                    || also_remove.is_some_and(|alt| matches_tag_name(seg, alt));
                if !matches {
                    out.push_str(&inner[i..end]);
                }
                i = end;
                span_start = i;
            } else {
                if ib[i] == b'(' {
                    parens += 1;
                } else if ib[i] == b')' {
                    parens = parens.saturating_sub(1);
                }
                i += 1;
            }
        }
        if span_start < ib.len() {
            out.push_str(&inner[span_start..]);
        }
        out.push_str(formatted);
        out.push_str(&rest[close..]);
    } else {
        out.push('{');
        out.push_str(formatted);
        out.push('}');
        out.push_str(rest);
    }
}

#[inline]
fn matches_tag_name(seg_after_slash: &str, tag_name: &str) -> bool {
    let Some(rest) = seg_after_slash.strip_prefix(tag_name) else {
        return false;
    };
    let rest = rest.trim_ascii_start();
    rest.is_empty()
        || rest.starts_with('(')
        || rest.starts_with('-')
        || rest.starts_with('+')
        || rest.starts_with('.')
        || rest.as_bytes().first().is_some_and(u8::is_ascii_digit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn planar_homography_and_decomposition_roundtrip_3d_perspective() {
        // Test frontal rectangle, planar rotation/scale, AND strong trapezoid perspective.
        let half_w = 180.0;
        let half_h = 60.0;
        let play_res_y = 1080.0;
        let screen_z = libass_screen_z(play_res_y);

        let ground_truth = PerspectiveTags {
            pos: Vec2::new(960.0, 540.0),
            org: Vec2::new(960.0, 540.0),
            frx: 24.0,
            fry: -18.0,
            frz: 15.0,
            fscx: 120.0,
            fscy: 95.0,
            fax: 0.08,
            fay: 0.0,
        };
        let corners = [
            Vec2::new(-half_w, -half_h),
            Vec2::new(half_w, -half_h),
            Vec2::new(half_w, half_h),
            Vec2::new(-half_w, half_h),
        ];
        let quad: [Vec2; 4] = std::array::from_fn(|i| {
            project_perspective_point(&ground_truth, corners[i].x, corners[i].y, screen_z)
                .expect("valid projection")
        });

        let homog = solve_planar_homography(quad, half_w, half_h).expect("homography should solve");
        for (i, c) in corners.iter().enumerate() {
            let p = homog.project(c.x, c.y).expect("corner projection");
            assert!((p.x - quad[i].x).abs() < 1e-4);
            assert!((p.y - quad[i].y).abs() < 1e-4);
            let u = homog.unproject(p.x, p.y).expect("corner unproject");
            assert!((u.x - c.x).abs() < 1e-3);
            assert!((u.y - c.y).abs() < 1e-3);
        }

        let solved = solve_perspective_quad(quad, half_w, half_h, play_res_y)
            .expect("solve_perspective_quad should converge");
        for c in corners {
            let p_expected =
                project_perspective_point(&ground_truth, c.x, c.y, screen_z).expect("gt");
            let p_actual = project_perspective_point(&solved, c.x, c.y, screen_z).expect("solved");
            assert!(
                (p_expected.x - p_actual.x).abs() < 1e-3
                    && (p_expected.y - p_actual.y).abs() < 1e-3,
                "corner {c:?}: expected {p_expected:?}, got {p_actual:?}"
            );
        }
        assert!((solved.frx - ground_truth.frx).abs() < 0.05);
        assert!((solved.fry - ground_truth.fry).abs() < 0.05);
        assert!((solved.frz - ground_truth.frz).abs() < 0.05);
        assert!((solved.fscx - ground_truth.fscx).abs() < 0.05);
        assert!((solved.fscy - ground_truth.fscy).abs() < 0.05);
        assert!((solved.fax - ground_truth.fax).abs() < 1e-3);
    }

    #[test]
    fn rejects_collinear_bowtie_and_nonfinite_quads_without_nan() {
        // Collinear edge
        let collinear = [
            Vec2::new(100.0, 100.0),
            Vec2::new(200.0, 100.0),
            Vec2::new(300.0, 100.0),
            Vec2::new(100.0, 200.0),
        ];
        assert!(solve_planar_homography(collinear, 100.0, 50.0).is_none());
        assert!(solve_perspective_quad(collinear, 100.0, 50.0, 1080.0).is_none());

        // Self-intersecting bowtie quad
        let bowtie = [
            Vec2::new(100.0, 100.0),
            Vec2::new(300.0, 100.0),
            Vec2::new(100.0, 200.0),
            Vec2::new(300.0, 200.0),
        ];
        assert!(solve_planar_homography(bowtie, 100.0, 50.0).is_none());
        assert!(solve_perspective_quad(bowtie, 100.0, 50.0, 1080.0).is_none());

        // Non-finite corner
        let nan_quad = [
            Vec2::new(f64::NAN, 100.0),
            Vec2::new(200.0, 100.0),
            Vec2::new(200.0, 200.0),
            Vec2::new(100.0, 200.0),
        ];
        assert!(solve_perspective_quad(nan_quad, 100.0, 50.0, 1080.0).is_none());
        assert!(solve_perspective_quad(nan_quad, 0.0, 50.0, 1080.0).is_none());
    }

    #[test]
    fn constraint_ctrl_preserves_aspect_and_apply_tags_formats_cleanly() {
        let start = [
            Vec2::new(100.0, 100.0),
            Vec2::new(300.0, 100.0),
            Vec2::new(300.0, 200.0),
            Vec2::new(100.0, 200.0),
        ];
        let scaled = constrain_perspective_corner_drag(
            start,
            2,
            Vec2::new(300.0, 200.0),
            Vec2::new(500.0, 400.0),
            Modifiers {
                shift: false,
                ctrl: true,
                alt: false,
            },
        );
        let w = scaled[1].x - scaled[0].x;
        let h = scaled[2].y - scaled[1].y;
        assert!((w / h - 2.0).abs() < 1e-6, "aspect must remain 2:1");

        let tags = solve_perspective_quad(scaled, 100.0, 50.0, 1080.0).expect("valid");
        let mut tbuf = String::new();
        let mut scratch = String::new();
        let mut out = String::new();
        apply_perspective_tags_into(
            r"{\pos(0,0)\fnArial}Hello",
            &tags,
            &mut tbuf,
            &mut scratch,
            &mut out,
        );
        assert!(out.contains(r"\pos("));
        assert!(out.contains(r"\org("));
        assert!(out.contains(r"\fnArial"));
        assert!(out.ends_with("Hello"));
    }

    #[test]
    fn w14_perspective_preserves_extradata_utf8_and_trims_tag_whitespace() {
        let mut tbuf = String::new();
        let mut scratch = String::new();
        let mut out = String::new();
        let tags = PerspectiveTags {
            pos: Vec2::new(320.0, 240.0),
            org: Vec2::new(320.0, 240.0),
            frx: 1.0,
            fry: 2.0,
            frz: 3.0,
            fax: 0.0,
            fay: 0.0,
            fscx: 100.0,
            fscy: 100.0,
        };
        let input = r"{=42}{\pos (10,20)\fnTiếng Việt}Chào bạn";
        apply_perspective_tags_into(input, &tags, &mut tbuf, &mut scratch, &mut out);
        assert!(
            out.starts_with("{=42}{"),
            "extradata prefix must stay at start: {out}"
        );
        assert!(
            out.contains(r"\fnTiếng Việt"),
            "UTF-8 font name must not suffer mojibake: {out}"
        );
        assert_eq!(
            out.matches(r"\pos").count(),
            1,
            "whitespace after tag name must still match and replace \\pos: {out}"
        );
        assert!(out.ends_with("Chào bạn"), "{out}");
    }

    #[test]
    fn w14_p1_83_and_p2_164_flipped_quads_positive_fscy_and_zero_extra_alloc_perspective_tags() {
        let hw = 100.0;
        let hh = 50.0;
        let play_res_y = 1080.0;
        let screen_z = libass_screen_z(play_res_y);

        // Vertically flipped quad (TL/BL and TR/BR swapped -> CCW winding).
        let vflip = [
            Vec2::new(860.0, 590.0),
            Vec2::new(1060.0, 590.0),
            Vec2::new(1060.0, 490.0),
            Vec2::new(860.0, 490.0),
        ];
        let vtags = solve_perspective_quad(vflip, hw, hh, play_res_y).expect("vflip solve");
        assert!(vtags.fscx > 0.0 && vtags.fscy > 0.0, "{vtags:?}");
        let local_corners = [(-hw, -hh), (hw, -hh), (hw, hh), (-hw, hh)];
        for (i, &(lx, ly)) in local_corners.iter().enumerate() {
            let p = project_perspective_point(&vtags, lx, ly, screen_z).expect("proj");
            assert!((p.x - vflip[i].x).abs() < 1e-3 && (p.y - vflip[i].y).abs() < 1e-3);
        }

        // Horizontally flipped quad (TL/TR and BL/BR swapped).
        let hflip = [
            Vec2::new(1060.0, 490.0),
            Vec2::new(860.0, 490.0),
            Vec2::new(860.0, 590.0),
            Vec2::new(1060.0, 590.0),
        ];
        let htags = solve_perspective_quad(hflip, hw, hh, play_res_y).expect("hflip solve");
        assert!(htags.fscx > 0.0 && htags.fscy > 0.0, "{htags:?}");
        for (i, &(lx, ly)) in local_corners.iter().enumerate() {
            let p = project_perspective_point(&htags, lx, ly, screen_z).expect("proj");
            assert!((p.x - hflip[i].x).abs() < 1e-3 && (p.y - hflip[i].y).abs() < 1e-3);
        }

        // 1-pass apply_perspective_tags_into reuses warmed `out` without extra reallocations.
        let mut tbuf = String::with_capacity(64);
        let mut scratch = String::with_capacity(256);
        let mut out = String::with_capacity(256);
        let base = r"{\pos(10,20)\fr45\fscx200\fnArial\t(0,500,\frz90)}Hello";
        apply_perspective_tags_into(base, &vtags, &mut tbuf, &mut scratch, &mut out);
        let out_cap = out.capacity();
        apply_perspective_tags_into(base, &htags, &mut tbuf, &mut scratch, &mut out);
        assert_eq!(out.capacity(), out_cap);
        assert!(out.contains(r"\fnArial"));
        assert!(out.contains(r"\t(0,500,\frz90)"));
        assert_eq!(out.matches(r"\pos(").count(), 1);
        assert_eq!(out.matches(r"\frz").count(), 2); // 1 top-level + 1 inside \t
    }
}
