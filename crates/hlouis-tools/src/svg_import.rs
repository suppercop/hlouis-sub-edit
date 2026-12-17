//! Pure-Rust zero-dependency SVG parser and ASS `\p<scale>` vector drawing importer.

use ass_core::{AssEvent, AssTime};
use std::collections::HashMap;
use std::f64::consts::PI;
use std::fmt::Write as _;

use crate::tag_util::{write_ass_color_rgb, write_f32_compact};

/// Configuration for [`import_svg_to_ass_events`].
#[derive(Debug, Clone, PartialEq)]
pub struct SvgImportConfig {
    pub pos_x: f32,
    pub pos_y: f32,
    pub scale_pct: f32,
    pub subpixel_scale: u8,
    pub merge_same_color: bool,
    pub start_cs: u32,
    pub end_cs: u32,
    pub layer: i32,
    pub style: String,
}

impl Default for SvgImportConfig {
    fn default() -> Self {
        Self {
            pos_x: 0.0,
            pos_y: 0.0,
            scale_pct: 100.0,
            subpixel_scale: 1,
            merge_same_color: true,
            start_cs: 0,
            end_cs: 500,
            layer: 0,
            style: "Default".to_owned(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Affine2D([f64; 6]);

impl Affine2D {
    const IDENTITY: Self = Self([1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);

    fn mul(self, rhs: Self) -> Self {
        let [a1, b1, c1, d1, e1, f1] = self.0;
        let [a2, b2, c2, d2, e2, f2] = rhs.0;
        Self([
            a1 * a2 + c1 * b2,
            b1 * a2 + d1 * b2,
            a1 * c2 + c1 * d2,
            b1 * c2 + d1 * d2,
            a1 * e2 + c1 * f2 + e1,
            b1 * e2 + d1 * f2 + f1,
        ])
    }

    fn apply(self, px: f64, py: f64) -> (f64, f64) {
        let [m0, m1, m2, m3, m4, m5] = self.0;
        (m0 * px + m2 * py + m4, m1 * px + m3 * py + m5)
    }

    fn avg_scale(self) -> f64 {
        let sx = self.0[0].hypot(self.0[1]);
        let sy = self.0[2].hypot(self.0[3]);
        f64::midpoint(sx, sy)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct PaintStyle {
    fill: Option<([u8; 3], u8)>, // (rgb, ass_alpha where 0 = opaque)
    fill_opacity: f64,
    stroke: Option<([u8; 3], u8)>,
    stroke_opacity: f64,
    stroke_width: f64,
    opacity: f64,
    hidden: bool,
}

impl Default for PaintStyle {
    fn default() -> Self {
        Self {
            fill: Some(([0, 0, 0], 0)),
            fill_opacity: 1.0,
            stroke: None,
            stroke_opacity: 1.0,
            stroke_width: 1.0,
            opacity: 1.0,
            hidden: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct PaintKey {
    fill_rgb: Option<[u8; 3]>,
    fill_alpha: u8,
    stroke_rgb: Option<[u8; 3]>,
    stroke_alpha: u8,
    stroke_w_centis: u32,
}

impl PaintStyle {
    fn resolved_key(self, scale: f64) -> Option<PaintKey> {
        if self.hidden {
            return None;
        }
        let fill = self.fill.map(|(rgb, a)| {
            let eff_op = (1.0 - f64::from(a) / 255.0) * self.fill_opacity * self.opacity;
            let ass_a = opacity_to_ass_alpha(eff_op);
            (rgb, ass_a)
        });
        let stroke = self
            .stroke
            .filter(|_| self.stroke_width > 0.0)
            .map(|(rgb, a)| {
                let eff_op = (1.0 - f64::from(a) / 255.0) * self.stroke_opacity * self.opacity;
                let ass_a = opacity_to_ass_alpha(eff_op);
                (rgb, ass_a)
            });
        if fill.is_none() && stroke.is_none() {
            return None;
        }
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let stroke_w_centis = if stroke.is_some() {
            ((self.stroke_width * scale.abs().max(0.01)) * 100.0)
                .round()
                .clamp(1.0, 100_000.0) as u32
        } else {
            0
        };
        Some(PaintKey {
            fill_rgb: fill.map(|x| x.0),
            fill_alpha: fill.map_or(255, |x| x.1),
            stroke_rgb: stroke.map(|x| x.0),
            stroke_alpha: stroke.map_or(255, |x| x.1),
            stroke_w_centis,
        })
    }
}

fn opacity_to_ass_alpha(op: f64) -> u8 {
    let alpha = (1.0 - op.clamp(0.0, 1.0)) * 255.0;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let out = alpha.round().clamp(0.0, 255.0) as u8;
    out
}

#[derive(Debug, Clone, Copy)]
enum PathOp {
    Move(f64, f64),
    Line(f64, f64),
    Cubic(f64, f64, f64, f64, f64, f64),
}

struct RenderedShape {
    key: PaintKey,
    ass_path: String,
}

fn push_coord(out: &mut String, x: f64, y: f64, scale_mul: f64) {
    #[allow(clippy::cast_possible_truncation)]
    let sx = ((x * scale_mul) * 100.0).round() as f32 / 100.0;
    #[allow(clippy::cast_possible_truncation)]
    let sy = ((y * scale_mul) * 100.0).round() as f32 / 100.0;
    out.push(' ');
    write_f32_compact(out, sx);
    out.push(' ');
    write_f32_compact(out, sy);
}

fn ops_to_ass_path(ops: &[PathOp], xf: Affine2D, scale_mul: f64) -> String {
    let mut out = String::with_capacity(ops.len() * 16);
    let mut last_op = 0u8;
    for &op in ops {
        match op {
            PathOp::Move(x, y) => {
                let (tx, ty) = xf.apply(x, y);
                if !out.is_empty() {
                    out.push(' ');
                }
                out.push('m');
                push_coord(&mut out, tx, ty, scale_mul);
                last_op = b'm';
            }
            PathOp::Line(x, y) => {
                let (tx, ty) = xf.apply(x, y);
                if last_op != b'l' {
                    if !out.is_empty() {
                        out.push(' ');
                    }
                    out.push('l');
                    last_op = b'l';
                }
                push_coord(&mut out, tx, ty, scale_mul);
            }
            PathOp::Cubic(x1, y1, x2, y2, x3, y3) => {
                let (tx1, ty1) = xf.apply(x1, y1);
                let (tx2, ty2) = xf.apply(x2, y2);
                let (tx3, ty3) = xf.apply(x3, y3);
                if last_op != b'b' {
                    if !out.is_empty() {
                        out.push(' ');
                    }
                    out.push('b');
                    last_op = b'b';
                }
                push_coord(&mut out, tx1, ty1, scale_mul);
                push_coord(&mut out, tx2, ty2, scale_mul);
                push_coord(&mut out, tx3, ty3, scale_mul);
            }
        }
    }
    out
}

fn next_svg_number(s: &str, pos: &mut usize) -> Option<f64> {
    let bytes = s.as_bytes();
    let len = bytes.len();
    while *pos < len && (bytes[*pos].is_ascii_whitespace() || bytes[*pos] == b',') {
        *pos += 1;
    }
    if *pos >= len {
        return None;
    }
    let start = *pos;
    if bytes[*pos] == b'+' || bytes[*pos] == b'-' {
        *pos += 1;
    }
    let mut digits = false;
    while *pos < len && bytes[*pos].is_ascii_digit() {
        digits = true;
        *pos += 1;
    }
    if *pos < len && bytes[*pos] == b'.' {
        *pos += 1;
        while *pos < len && bytes[*pos].is_ascii_digit() {
            digits = true;
            *pos += 1;
        }
    }
    if !digits {
        *pos = start;
        return None;
    }
    if *pos < len && (bytes[*pos] == b'e' || bytes[*pos] == b'E') {
        let exp_saved = *pos;
        *pos += 1;
        if *pos < len && (bytes[*pos] == b'+' || bytes[*pos] == b'-') {
            *pos += 1;
        }
        let mut exp_digits = false;
        while *pos < len && bytes[*pos].is_ascii_digit() {
            exp_digits = true;
            *pos += 1;
        }
        if !exp_digits {
            *pos = exp_saved;
        }
    }
    s[start..*pos].parse::<f64>().ok()
}

fn next_arc_flag(s: &str, pos: &mut usize) -> Option<bool> {
    let bytes = s.as_bytes();
    while *pos < bytes.len() && (bytes[*pos].is_ascii_whitespace() || bytes[*pos] == b',') {
        *pos += 1;
    }
    match bytes.get(*pos).copied() {
        Some(b'0') => {
            *pos += 1;
            Some(false)
        }
        Some(b'1') => {
            *pos += 1;
            Some(true)
        }
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn push_arc_cubics(
    ops: &mut Vec<PathOp>,
    x1: f64,
    y1: f64,
    mut rx: f64,
    mut ry: f64,
    phi_deg: f64,
    large_arc: bool,
    sweep: bool,
    x2: f64,
    y2: f64,
) {
    if (x1 - x2).abs() < 1e-9 && (y1 - y2).abs() < 1e-9 {
        return;
    }
    rx = rx.abs();
    ry = ry.abs();
    if rx < 1e-9 || ry < 1e-9 {
        ops.push(PathOp::Line(x2, y2));
        return;
    }
    let phi = phi_deg.to_radians();
    let (sin_phi, cos_phi) = phi.sin_cos();
    let dx2 = 0.5 * (x1 - x2);
    let dy2 = 0.5 * (y1 - y2);
    let x1p = cos_phi * dx2 + sin_phi * dy2;
    let y1p = -sin_phi * dx2 + cos_phi * dy2;

    let rx_sq = rx * rx;
    let ry_squared = ry * ry;
    let x1p_sq = x1p * x1p;
    let y1p_sq = y1p * y1p;
    let lambda = x1p_sq / rx_sq + y1p_sq / ry_squared;
    if lambda > 1.0 {
        let s = lambda.sqrt();
        rx *= s;
        ry *= s;
    }
    let rx2 = rx * rx;
    let ry2 = ry * ry;
    let num = (rx2 * ry2 - rx2 * y1p_sq - ry2 * x1p_sq).max(0.0);
    let den = (rx2 * y1p_sq + ry2 * x1p_sq).max(1e-12);
    let sign = if large_arc == sweep { -1.0 } else { 1.0 };
    let coef = sign * (num / den).sqrt();
    let cxp = coef * ((rx * y1p) / ry);
    let cyp = coef * (-(ry * x1p) / rx);

    let cx = cos_phi * cxp - sin_phi * cyp + f64::midpoint(x1, x2);
    let cy = sin_phi * cxp + cos_phi * cyp + f64::midpoint(y1, y2);

    let ux = (x1p - cxp) / rx;
    let uy = (y1p - cyp) / ry;
    let vx = (-x1p - cxp) / rx;
    let vy = (-y1p - cyp) / ry;

    let vec_angle = |ax: f64, ay: f64, bx: f64, by: f64| -> f64 {
        let dot = ax * bx + ay * by;
        let len = (ax * ax + ay * ay).sqrt() * (bx * bx + by * by).sqrt();
        let ratio = if len > 1e-12 {
            (dot / len).clamp(-1.0, 1.0)
        } else {
            1.0
        };
        let ang = ratio.acos();
        if ax * by - ay * bx < 0.0 { -ang } else { ang }
    };

    let theta1 = vec_angle(1.0, 0.0, ux, uy);
    let mut dtheta = vec_angle(ux, uy, vx, vy);
    if !sweep && dtheta > 0.0 {
        dtheta -= 2.0 * PI;
    } else if sweep && dtheta < 0.0 {
        dtheta += 2.0 * PI;
    }

    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let segs = (dtheta.abs() / (PI * 0.5)).ceil().clamp(1.0, 8.0) as usize;
    #[allow(clippy::cast_precision_loss)]
    let delta = dtheta / (segs as f64);
    let k = (4.0 / 3.0) * (delta * 0.25).tan();

    for i in 0..segs {
        let t0 = theta1 + (i as f64) * delta;
        let t1 = t0 + delta;
        let (s0, c0) = t0.sin_cos();
        let (s1, c1) = t1.sin_cos();
        let p1x = c0 - k * s0;
        let p1y = s0 + k * c0;
        let p2x = c1 + k * s1;
        let p2y = s1 - k * c1;
        let map_pt = |px: f64, py: f64| -> (f64, f64) {
            let ex = rx * px;
            let ey = ry * py;
            (
                cos_phi * ex - sin_phi * ey + cx,
                sin_phi * ex + cos_phi * ey + cy,
            )
        };
        let (c1x, c1y) = map_pt(p1x, p1y);
        let (c2x, c2y) = map_pt(p2x, p2y);
        let (ex, ey) = map_pt(c1, s1);
        ops.push(PathOp::Cubic(c1x, c1y, c2x, c2y, ex, ey));
    }
}

#[allow(clippy::too_many_lines)]
fn parse_svg_path_data(d: &str) -> Vec<PathOp> {
    let mut ops = Vec::new();
    let bytes = d.as_bytes();
    let len = bytes.len();
    let mut pos = 0usize;
    let mut cmd = b'M';
    let mut cx = 0.0_f64;
    let mut cy = 0.0_f64;
    let mut sx = 0.0_f64;
    let mut sy = 0.0_f64;
    let mut last_cubic_ctrl: Option<(f64, f64)> = None;
    let mut last_quad_ctrl: Option<(f64, f64)> = None;

    loop {
        while pos < len && (bytes[pos].is_ascii_whitespace() || bytes[pos] == b',') {
            pos += 1;
        }
        if pos >= len {
            break;
        }
        if bytes[pos].is_ascii_alphabetic() {
            cmd = bytes[pos];
            pos += 1;
            if cmd == b'Z' || cmd == b'z' {
                if (cx - sx).abs() > 1e-6 || (cy - sy).abs() > 1e-6 {
                    ops.push(PathOp::Line(sx, sy));
                }
                cx = sx;
                cy = sy;
                last_cubic_ctrl = None;
                last_quad_ctrl = None;
                continue;
            }
        }

        let rel = cmd.is_ascii_lowercase();
        let upper = cmd.to_ascii_uppercase();
        match upper {
            b'M' | b'L' => {
                let (Some(mut x), Some(mut y)) =
                    (next_svg_number(d, &mut pos), next_svg_number(d, &mut pos))
                else {
                    break;
                };
                if rel {
                    x += cx;
                    y += cy;
                }
                if upper == b'M' {
                    ops.push(PathOp::Move(x, y));
                    sx = x;
                    sy = y;
                    cmd = if rel { b'l' } else { b'L' };
                } else {
                    ops.push(PathOp::Line(x, y));
                }
                cx = x;
                cy = y;
                last_cubic_ctrl = None;
                last_quad_ctrl = None;
            }
            b'H' => {
                let Some(mut x) = next_svg_number(d, &mut pos) else {
                    break;
                };
                if rel {
                    x += cx;
                }
                ops.push(PathOp::Line(x, cy));
                cx = x;
                last_cubic_ctrl = None;
                last_quad_ctrl = None;
            }
            b'V' => {
                let Some(mut y) = next_svg_number(d, &mut pos) else {
                    break;
                };
                if rel {
                    y += cy;
                }
                ops.push(PathOp::Line(cx, y));
                cy = y;
                last_cubic_ctrl = None;
                last_quad_ctrl = None;
            }
            b'C' => {
                let (
                    Some(mut x1),
                    Some(mut y1),
                    Some(mut x2),
                    Some(mut y2),
                    Some(mut x),
                    Some(mut y),
                ) = (
                    next_svg_number(d, &mut pos),
                    next_svg_number(d, &mut pos),
                    next_svg_number(d, &mut pos),
                    next_svg_number(d, &mut pos),
                    next_svg_number(d, &mut pos),
                    next_svg_number(d, &mut pos),
                )
                else {
                    break;
                };
                if rel {
                    x1 += cx;
                    y1 += cy;
                    x2 += cx;
                    y2 += cy;
                    x += cx;
                    y += cy;
                }
                ops.push(PathOp::Cubic(x1, y1, x2, y2, x, y));
                last_cubic_ctrl = Some((x2, y2));
                last_quad_ctrl = None;
                cx = x;
                cy = y;
            }
            b'S' => {
                let (Some(mut x2), Some(mut y2), Some(mut x), Some(mut y)) = (
                    next_svg_number(d, &mut pos),
                    next_svg_number(d, &mut pos),
                    next_svg_number(d, &mut pos),
                    next_svg_number(d, &mut pos),
                ) else {
                    break;
                };
                if rel {
                    x2 += cx;
                    y2 += cy;
                    x += cx;
                    y += cy;
                }
                let (x1, y1) =
                    last_cubic_ctrl.map_or((cx, cy), |(px, py)| (2.0 * cx - px, 2.0 * cy - py));
                ops.push(PathOp::Cubic(x1, y1, x2, y2, x, y));
                last_cubic_ctrl = Some((x2, y2));
                last_quad_ctrl = None;
                cx = x;
                cy = y;
            }
            b'Q' => {
                let (Some(mut qx), Some(mut qy), Some(mut x), Some(mut y)) = (
                    next_svg_number(d, &mut pos),
                    next_svg_number(d, &mut pos),
                    next_svg_number(d, &mut pos),
                    next_svg_number(d, &mut pos),
                ) else {
                    break;
                };
                if rel {
                    qx += cx;
                    qy += cy;
                    x += cx;
                    y += cy;
                }
                let c1x = cx + (2.0 / 3.0) * (qx - cx);
                let c1y = cy + (2.0 / 3.0) * (qy - cy);
                let c2x = x + (2.0 / 3.0) * (qx - x);
                let c2y = y + (2.0 / 3.0) * (qy - y);
                ops.push(PathOp::Cubic(c1x, c1y, c2x, c2y, x, y));
                last_quad_ctrl = Some((qx, qy));
                last_cubic_ctrl = None;
                cx = x;
                cy = y;
            }
            b'T' => {
                let (Some(mut x), Some(mut y)) =
                    (next_svg_number(d, &mut pos), next_svg_number(d, &mut pos))
                else {
                    break;
                };
                if rel {
                    x += cx;
                    y += cy;
                }
                let (qx, qy) =
                    last_quad_ctrl.map_or((cx, cy), |(px, py)| (2.0 * cx - px, 2.0 * cy - py));
                let c1x = cx + (2.0 / 3.0) * (qx - cx);
                let c1y = cy + (2.0 / 3.0) * (qy - cy);
                let c2x = x + (2.0 / 3.0) * (qx - x);
                let c2y = y + (2.0 / 3.0) * (qy - y);
                ops.push(PathOp::Cubic(c1x, c1y, c2x, c2y, x, y));
                last_quad_ctrl = Some((qx, qy));
                last_cubic_ctrl = None;
                cx = x;
                cy = y;
            }
            b'A' => {
                let (Some(rx), Some(ry), Some(rot), Some(la), Some(sw), Some(mut x), Some(mut y)) = (
                    next_svg_number(d, &mut pos),
                    next_svg_number(d, &mut pos),
                    next_svg_number(d, &mut pos),
                    next_arc_flag(d, &mut pos),
                    next_arc_flag(d, &mut pos),
                    next_svg_number(d, &mut pos),
                    next_svg_number(d, &mut pos),
                ) else {
                    break;
                };
                if rel {
                    x += cx;
                    y += cy;
                }
                push_arc_cubics(&mut ops, cx, cy, rx, ry, rot, la, sw, x, y);
                last_cubic_ctrl = None;
                last_quad_ctrl = None;
                cx = x;
                cy = y;
            }
            _ => break,
        }
    }
    ops
}

fn ellipse_ops(cx: f64, cy: f64, rx: f64, ry: f64) -> Vec<PathOp> {
    const KAPPA: f64 = 0.552_284_749_8;
    if rx <= 0.0 || ry <= 0.0 {
        return Vec::new();
    }
    let kx = rx * KAPPA;
    let ky = ry * KAPPA;
    vec![
        PathOp::Move(cx, cy - ry),
        PathOp::Cubic(cx + kx, cy - ry, cx + rx, cy - ky, cx + rx, cy),
        PathOp::Cubic(cx + rx, cy + ky, cx + kx, cy + ry, cx, cy + ry),
        PathOp::Cubic(cx - kx, cy + ry, cx - rx, cy + ky, cx - rx, cy),
        PathOp::Cubic(cx - rx, cy - ky, cx - kx, cy - ry, cx, cy - ry),
    ]
}

fn rect_ops(x: f64, y: f64, w: f64, h: f64, mut rx: f64, mut ry: f64) -> Vec<PathOp> {
    const KAPPA: f64 = 0.552_284_749_8;
    if w <= 0.0 || h <= 0.0 {
        return Vec::new();
    }
    if rx <= 0.0 && ry > 0.0 {
        rx = ry;
    } else if ry <= 0.0 && rx > 0.0 {
        ry = rx;
    }
    rx = rx.min(w * 0.5);
    ry = ry.min(h * 0.5);
    if rx <= 1e-6 || ry <= 1e-6 {
        return vec![
            PathOp::Move(x, y),
            PathOp::Line(x + w, y),
            PathOp::Line(x + w, y + h),
            PathOp::Line(x, y + h),
            PathOp::Line(x, y),
        ];
    }
    let kx = rx * KAPPA;
    let ky = ry * KAPPA;
    vec![
        PathOp::Move(x + rx, y),
        PathOp::Line(x + w - rx, y),
        PathOp::Cubic(x + w - rx + kx, y, x + w, y + ry - ky, x + w, y + ry),
        PathOp::Line(x + w, y + h - ry),
        PathOp::Cubic(
            x + w,
            y + h - ry + ky,
            x + w - rx + kx,
            y + h,
            x + w - rx,
            y + h,
        ),
        PathOp::Line(x + rx, y + h),
        PathOp::Cubic(x + rx - kx, y + h, x, y + h - ry + ky, x, y + h - ry),
        PathOp::Line(x, y + ry),
        PathOp::Cubic(x, y + ry - ky, x + rx - kx, y, x + rx, y),
    ]
}

fn points_ops(raw: &str, close: bool) -> Vec<PathOp> {
    let mut ops = Vec::new();
    let mut pos = 0usize;
    let mut first = None;
    while let (Some(x), Some(y)) = (
        next_svg_number(raw, &mut pos),
        next_svg_number(raw, &mut pos),
    ) {
        if first.is_none() {
            ops.push(PathOp::Move(x, y));
            first = Some((x, y));
        } else {
            ops.push(PathOp::Line(x, y));
        }
    }
    if close && let Some((fx, fy)) = first {
        ops.push(PathOp::Line(fx, fy));
    }
    ops
}

fn parse_transform_attr(raw: &str) -> Affine2D {
    let mut acc = Affine2D::IDENTITY;
    let mut rem = raw.trim();
    while !rem.is_empty() {
        let Some(open) = rem.find('(') else {
            break;
        };
        let Some(close_rel) = rem[open + 1..].find(')') else {
            break;
        };
        let name = rem[..open].trim().trim_start_matches([',', ' ']);
        let args_str = &rem[open + 1..open + 1 + close_rel];
        rem = rem[open + 1 + close_rel + 1..].trim();

        let mut args = Vec::with_capacity(6);
        let mut p = 0usize;
        while let Some(v) = next_svg_number(args_str, &mut p) {
            args.push(v);
        }
        let step = match name {
            "matrix" if args.len() >= 6 => {
                Affine2D([args[0], args[1], args[2], args[3], args[4], args[5]])
            }
            "translate" if !args.is_empty() => {
                let ty = args.get(1).copied().unwrap_or(0.0);
                Affine2D([1.0, 0.0, 0.0, 1.0, args[0], ty])
            }
            "scale" if !args.is_empty() => {
                let sy = args.get(1).copied().unwrap_or(args[0]);
                Affine2D([args[0], 0.0, 0.0, sy, 0.0, 0.0])
            }
            "rotate" if !args.is_empty() => {
                let (s, c) = args[0].to_radians().sin_cos();
                if args.len() >= 3 {
                    let (cx, cy) = (args[1], args[2]);
                    let t1 = Affine2D([1.0, 0.0, 0.0, 1.0, cx, cy]);
                    let r = Affine2D([c, s, -s, c, 0.0, 0.0]);
                    let t2 = Affine2D([1.0, 0.0, 0.0, 1.0, -cx, -cy]);
                    t1.mul(r).mul(t2)
                } else {
                    Affine2D([c, s, -s, c, 0.0, 0.0])
                }
            }
            "skewX" if !args.is_empty() => {
                Affine2D([1.0, 0.0, args[0].to_radians().tan(), 1.0, 0.0, 0.0])
            }
            "skewY" if !args.is_empty() => {
                Affine2D([1.0, args[0].to_radians().tan(), 0.0, 1.0, 0.0, 0.0])
            }
            _ => Affine2D::IDENTITY,
        };
        acc = acc.mul(step);
    }
    acc
}

fn parse_svg_color(raw: &str) -> Option<([u8; 3], u8)> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("none")
        || trimmed.eq_ignore_ascii_case("transparent")
    {
        return None;
    }
    if let Some(hex) = trimmed.strip_prefix('#') {
        let bytes = hex.as_bytes();
        let hex_digit = |b: u8| -> Option<u8> {
            match b {
                b'0'..=b'9' => Some(b - b'0'),
                b'a'..=b'f' => Some(10 + b - b'a'),
                b'A'..=b'F' => Some(10 + b - b'A'),
                _ => None,
            }
        };
        let hex_byte =
            |hi: u8, lo: u8| -> Option<u8> { Some((hex_digit(hi)? << 4) | hex_digit(lo)?) };
        if bytes.len() == 3 || bytes.len() == 4 {
            let red = hex_digit(bytes[0])? * 17;
            let green = hex_digit(bytes[1])? * 17;
            let blue = hex_digit(bytes[2])? * 17;
            let alpha = if bytes.len() == 4 {
                255 - hex_digit(bytes[3])? * 17
            } else {
                0
            };
            return Some(([red, green, blue], alpha));
        }
        if bytes.len() == 6 || bytes.len() == 8 {
            let red = hex_byte(bytes[0], bytes[1])?;
            let green = hex_byte(bytes[2], bytes[3])?;
            let blue = hex_byte(bytes[4], bytes[5])?;
            let alpha = if bytes.len() == 8 {
                255 - hex_byte(bytes[6], bytes[7])?
            } else {
                0
            };
            return Some(([red, green, blue], alpha));
        }
    }
    if let Some(inner) = trimmed
        .strip_prefix("rgb(")
        .or_else(|| trimmed.strip_prefix("rgba("))
        .and_then(|s| s.strip_suffix(')'))
    {
        let mut cursor = 0usize;
        let red = next_svg_number(inner, &mut cursor)?;
        let green = next_svg_number(inner, &mut cursor)?;
        let blue = next_svg_number(inner, &mut cursor)?;
        let op = next_svg_number(inner, &mut cursor).unwrap_or(1.0);
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let rgb = [
            red.round().clamp(0.0, 255.0) as u8,
            green.round().clamp(0.0, 255.0) as u8,
            blue.round().clamp(0.0, 255.0) as u8,
        ];
        return Some((rgb, opacity_to_ass_alpha(op)));
    }
    let named = match trimmed.to_ascii_lowercase().as_str() {
        "black" => [0, 0, 0],
        "white" => [255, 255, 255],
        "red" => [255, 0, 0],
        "lime" => [0, 255, 0],
        "green" => [0, 128, 0],
        "blue" => [0, 0, 255],
        "yellow" => [255, 255, 0],
        "cyan" | "aqua" => [0, 255, 255],
        "magenta" | "fuchsia" => [255, 0, 255],
        "gray" | "grey" => [128, 128, 128],
        "silver" => [192, 192, 192],
        "orange" => [255, 165, 0],
        "purple" => [128, 0, 128],
        "pink" => [255, 192, 203],
        "navy" => [0, 0, 128],
        _ => return None,
    };
    Some((named, 0))
}

fn parse_len_attr(raw: &str) -> f64 {
    let mut p = 0usize;
    next_svg_number(raw, &mut p).unwrap_or(0.0)
}

fn apply_style_prop(style: &mut PaintStyle, key: &str, val: &str) {
    match key.trim().to_ascii_lowercase().as_str() {
        "fill" => style.fill = parse_svg_color(val),
        "fill-opacity" => {
            if let Some(op) = next_svg_number(val, &mut 0usize) {
                style.fill_opacity = op.clamp(0.0, 1.0);
            }
        }
        "stroke" => style.stroke = parse_svg_color(val),
        "stroke-opacity" => {
            if let Some(op) = next_svg_number(val, &mut 0usize) {
                style.stroke_opacity = op.clamp(0.0, 1.0);
            }
        }
        "stroke-width" => {
            style.stroke_width = parse_len_attr(val).max(0.0);
        }
        "opacity" => {
            if let Some(op) = next_svg_number(val, &mut 0usize) {
                style.opacity = op.clamp(0.0, 1.0);
            }
        }
        "display" if val.trim().eq_ignore_ascii_case("none") => style.hidden = true,
        "visibility" if val.trim().eq_ignore_ascii_case("hidden") => style.hidden = true,
        _ => {}
    }
}

fn parse_attrs(tag_body: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let bytes = tag_body.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    while i < len {
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let name_start = i;
        while i < len && !bytes[i].is_ascii_whitespace() && bytes[i] != b'=' && bytes[i] != b'/' {
            i += 1;
        }
        if i == name_start {
            i += 1;
            continue;
        }
        let name = tag_body[name_start..i].to_ascii_lowercase();
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i < len && bytes[i] == b'=' {
            i += 1;
            while i < len && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < len && (bytes[i] == b'"' || bytes[i] == b'\'') {
                let q = bytes[i];
                i += 1;
                let val_start = i;
                while i < len && bytes[i] != q {
                    i += 1;
                }
                map.insert(name, tag_body[val_start..i].to_owned());
                if i < len {
                    i += 1;
                }
            }
        }
    }
    map
}

fn update_style_from_attrs(style: &mut PaintStyle, attrs: &HashMap<String, String>) {
    for k in [
        "display",
        "visibility",
        "opacity",
        "fill",
        "fill-opacity",
        "stroke",
        "stroke-opacity",
        "stroke-width",
    ] {
        if let Some(v) = attrs.get(k) {
            apply_style_prop(style, k, v);
        }
    }
    if let Some(inline_style) = attrs.get("style") {
        for decl in inline_style.split(';') {
            if let Some((prop, val)) = decl.split_once(':') {
                apply_style_prop(style, prop, val);
            }
        }
    }
}

fn shape_to_event(key: PaintKey, path: &str, cfg: &SvgImportConfig) -> AssEvent {
    let mut text = String::with_capacity(path.len() + 96);
    text.push_str("{\\an7\\pos(");
    write_f32_compact(&mut text, cfg.pos_x);
    text.push(',');
    write_f32_compact(&mut text, cfg.pos_y);
    text.push(')');

    if let Some(fill_rgb) = key.fill_rgb {
        text.push_str("\\1c");
        write_ass_color_rgb(&mut text, fill_rgb);
        if key.fill_alpha > 0 {
            let _ = write!(text, "\\1a&H{:02X}&", key.fill_alpha);
        }
    } else {
        text.push_str("\\1a&HFF&");
    }

    if let Some(stroke_rgb) = key.stroke_rgb {
        let bw = f32::from(u16::try_from(key.stroke_w_centis.min(65_535)).unwrap_or(100)) / 100.0;
        text.push_str("\\bord");
        write_f32_compact(&mut text, bw);
        text.push_str("\\3c");
        write_ass_color_rgb(&mut text, stroke_rgb);
        if key.stroke_alpha > 0 {
            let _ = write!(text, "\\3a&H{:02X}&", key.stroke_alpha);
        }
    } else {
        text.push_str("\\bord0");
    }

    let p_scale = cfg.subpixel_scale.clamp(1, 4);
    let _ = write!(text, "\\shad0\\p{p_scale}}}{path}");

    let end_cs = cfg.end_cs.max(cfg.start_cs.saturating_add(1));
    let mut ev = AssEvent::dialogue(
        AssTime::from_cs(cfg.start_cs),
        AssTime::from_cs(end_cs),
        text,
    );
    ev.set_layer(cfg.layer);
    if !cfg.style.trim().is_empty() {
        ev.set_style(cfg.style.as_str());
    }
    ev
}

fn extract_shape_ops(tag: &str, attrs: &HashMap<String, String>) -> Vec<PathOp> {
    match tag {
        "path" => attrs
            .get("d")
            .map_or_else(Vec::new, |d| parse_svg_path_data(d)),
        "rect" => {
            let x = attrs.get("x").map_or(0.0, |s| parse_len_attr(s));
            let y = attrs.get("y").map_or(0.0, |s| parse_len_attr(s));
            let w = attrs.get("width").map_or(0.0, |s| parse_len_attr(s));
            let h = attrs.get("height").map_or(0.0, |s| parse_len_attr(s));
            let rx = attrs.get("rx").map_or(0.0, |s| parse_len_attr(s));
            let ry = attrs.get("ry").map_or(0.0, |s| parse_len_attr(s));
            rect_ops(x, y, w, h, rx, ry)
        }
        "circle" => {
            let cx = attrs.get("cx").map_or(0.0, |s| parse_len_attr(s));
            let cy = attrs.get("cy").map_or(0.0, |s| parse_len_attr(s));
            let r = attrs.get("r").map_or(0.0, |s| parse_len_attr(s));
            ellipse_ops(cx, cy, r, r)
        }
        "ellipse" => {
            let cx = attrs.get("cx").map_or(0.0, |s| parse_len_attr(s));
            let cy = attrs.get("cy").map_or(0.0, |s| parse_len_attr(s));
            let rx = attrs.get("rx").map_or(0.0, |s| parse_len_attr(s));
            let ry = attrs.get("ry").map_or(0.0, |s| parse_len_attr(s));
            ellipse_ops(cx, cy, rx, ry)
        }
        "polygon" => attrs
            .get("points")
            .map_or_else(Vec::new, |p| points_ops(p, true)),
        "polyline" => attrs
            .get("points")
            .map_or_else(Vec::new, |p| points_ops(p, false)),
        "line" => {
            let x1 = attrs.get("x1").map_or(0.0, |s| parse_len_attr(s));
            let y1 = attrs.get("y1").map_or(0.0, |s| parse_len_attr(s));
            let x2 = attrs.get("x2").map_or(0.0, |s| parse_len_attr(s));
            let y2 = attrs.get("y2").map_or(0.0, |s| parse_len_attr(s));
            vec![PathOp::Move(x1, y1), PathOp::Line(x2, y2)]
        }
        _ => Vec::new(),
    }
}

fn collect_svg_shapes(trimmed: &str, user_scale: f64, subpixel: f64) -> Vec<RenderedShape> {
    let mut stack: Vec<(String, Affine2D, PaintStyle)> = vec![(
        "root".to_owned(),
        Affine2D([user_scale, 0.0, 0.0, user_scale, 0.0, 0.0]),
        PaintStyle::default(),
    )];
    let mut skip_depth = 0usize;
    let mut shapes: Vec<RenderedShape> = Vec::new();
    let mut pos = 0usize;

    while let Some(rel_lt) = trimmed[pos..].find('<') {
        let start = pos + rel_lt;
        if trimmed[start..].starts_with("<!--") {
            let Some(end_c) = trimmed[start + 4..].find("-->") else {
                break;
            };
            pos = start + 4 + end_c + 3;
            continue;
        }
        if trimmed[start..].starts_with("<?") || trimmed[start..].starts_with("<!") {
            let Some(end_p) = trimmed[start + 2..].find('>') else {
                break;
            };
            pos = start + 2 + end_p + 1;
            continue;
        }
        let Some(rel_gt) = trimmed[start + 1..].find('>') else {
            break;
        };
        let raw_tag = trimmed[start + 1..start + 1 + rel_gt].trim();
        pos = start + 1 + rel_gt + 1;

        if let Some(closing) = raw_tag.strip_prefix('/') {
            let cname = closing.trim().to_ascii_lowercase();
            if skip_depth > 0 {
                skip_depth -= 1;
                continue;
            }
            if stack.len() > 1 && stack.last().is_some_and(|(t, _, _)| t == &cname) {
                let _ = stack.pop();
            }
            continue;
        }

        let self_closing = raw_tag.ends_with('/');
        let body = raw_tag.strip_suffix('/').unwrap_or(raw_tag).trim();
        let (tag_name_raw, attr_str) = body
            .split_once(|c: char| c.is_ascii_whitespace())
            .unwrap_or((body, ""));
        let tag = tag_name_raw.to_ascii_lowercase();

        if skip_depth > 0 || matches!(tag.as_str(), "defs" | "clippath" | "mask" | "style") {
            if !self_closing {
                skip_depth += 1;
            }
            continue;
        }

        let attrs = parse_attrs(attr_str);
        let (_, parent_xf, parent_style) = stack.last().cloned().unwrap_or((
            String::new(),
            Affine2D::IDENTITY,
            PaintStyle::default(),
        ));

        let mut xf = parent_xf;
        if tag == "svg"
            && let Some(vb) = attrs.get("viewbox")
        {
            let mut p = 0usize;
            if let (Some(vbx), Some(vby)) =
                (next_svg_number(vb, &mut p), next_svg_number(vb, &mut p))
            {
                xf = xf.mul(Affine2D([1.0, 0.0, 0.0, 1.0, -vbx, -vby]));
            }
        }
        if let Some(tr) = attrs.get("transform") {
            xf = xf.mul(parse_transform_attr(tr));
        }
        let mut style = parent_style;
        update_style_from_attrs(&mut style, &attrs);

        let ops = extract_shape_ops(&tag, &attrs);
        if !ops.is_empty()
            && let Some(key) = style.resolved_key(xf.avg_scale())
        {
            let ass_path = ops_to_ass_path(&ops, xf, subpixel);
            if !ass_path.is_empty() {
                shapes.push(RenderedShape { key, ass_path });
            }
        }

        if !self_closing {
            stack.push((tag, xf, style));
        }
    }
    shapes
}

/// Parses `svg_source` into z-ordered or color-merged ASS `\p<scale>` [`AssEvent`] drawing rows.
pub fn import_svg_to_ass_events(
    svg_source: &str,
    cfg: &SvgImportConfig,
) -> Result<Vec<AssEvent>, String> {
    let trimmed = svg_source.trim_start_matches('\u{FEFF}').trim();
    if !trimmed.contains("<svg") {
        return Err("Input does not contain a valid <svg> root element.".to_owned());
    }

    let user_scale = if cfg.scale_pct.is_finite() && cfg.scale_pct > 0.0 {
        f64::from(cfg.scale_pct) / 100.0
    } else {
        1.0
    };
    let subpixel = f64::from(1u16 << u32::from(cfg.subpixel_scale.clamp(1, 4) - 1));

    let shapes = collect_svg_shapes(trimmed, user_scale, subpixel);
    if shapes.is_empty() {
        return Err("No drawable SVG shapes (<path>, <rect>, <circle>, <ellipse>, <polygon>, <line>) were found.".to_owned());
    }

    if cfg.merge_same_color {
        // Merge only adjacent shapes with identical PaintKey so interleaved colors keep painter z-order.
        let mut events = Vec::with_capacity(shapes.len());
        let mut current: Option<(PaintKey, String)> = None;
        for shape in shapes {
            match current {
                Some((key, ref mut path)) if key == shape.key => {
                    path.push(' ');
                    path.push_str(&shape.ass_path);
                }
                Some((prev_key, prev_path)) => {
                    events.push(shape_to_event(prev_key, &prev_path, cfg));
                    current = Some((shape.key, shape.ass_path));
                }
                None => {
                    current = Some((shape.key, shape.ass_path));
                }
            }
        }
        if let Some((key, path)) = current {
            events.push(shape_to_event(key, &path, cfg));
        }
        Ok(events)
    } else {
        Ok(shapes
            .into_iter()
            .map(|s| shape_to_event(s.key, &s.ass_path, cfg))
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_viewbox_group_transform_path_arc_rect_circle_and_merges_same_color() {
        let svg = r##"<svg viewBox="10 20 100 100" xmlns="http://www.w3.org/2000/svg">
            <g transform="translate(10, 20)" fill="#ff0000" stroke="#00ff00" stroke-width="2">
                <path d="M0 0 L20 0 Q30 0 30 10 A10 10 0 0120 20 Z"/>
                <rect x="40" y="0" width="20" height="10"/>
            </g>
            <circle cx="50" cy="50" r="10" fill="blue"/>
        </svg>"##;

        let merged = import_svg_to_ass_events(svg, &SvgImportConfig::default()).expect("svg");
        assert_eq!(
            merged.len(),
            2,
            "two red+green shapes merged, one blue circle"
        );
        assert!(merged[0].text().contains(r"\1c&H0000FF&"));
        assert!(merged[0].text().contains(r"\3c&H00FF00&"));
        assert!(merged[0].text().contains(r"\shad0\p1}"));
        assert!(merged[0].text().contains(" b ")); // quadratic + arc converted to ASS cubic `b`
        assert!(merged[1].text().contains(r"\1c&HFF0000&"));

        let separate = import_svg_to_ass_events(
            svg,
            &SvgImportConfig {
                merge_same_color: false,
                subpixel_scale: 2,
                pos_x: 100.0,
                pos_y: 200.0,
                ..SvgImportConfig::default()
            },
        )
        .expect("svg unmerged");
        assert_eq!(separate.len(), 3);
        assert!(separate[0].text().starts_with(r"{\an7\pos(100,200)"));
        assert!(separate[0].text().contains(r"\p2}"));
    }

    #[test]
    fn parse_svg_color_non_ascii_6_and_8_bytes_do_not_panic() {
        assert_eq!(parse_svg_color("#aébcd"), None);
        assert_eq!(parse_svg_color("#ữ12345"), None);
        assert_eq!(parse_svg_color("#112233"), Some(([0x11, 0x22, 0x33], 0)));
        assert_eq!(parse_svg_color("#112233FF"), Some(([0x11, 0x22, 0x33], 0)));

        let svg = r##"<svg viewBox="0 0 100 100" xmlns="http://www.w3.org/2000/svg">
            <rect x="0" y="0" width="10" height="10" fill="#aébcd" stroke="#ữ12345" stroke-width="1"/>
        </svg>"##;
        let _ = import_svg_to_ass_events(svg, &SvgImportConfig::default());
    }

    #[test]
    fn auto06_merge_same_color_merges_adjacent_only_preserving_painter_order() {
        let svg = r##"<svg viewBox="0 0 100 100" xmlns="http://www.w3.org/2000/svg">
            <rect x="0" y="0" width="40" height="40" fill="#ff0000"/>
            <rect x="5" y="5" width="30" height="30" fill="#ff0000"/>
            <circle cx="20" cy="20" r="10" fill="#0000ff"/>
            <rect x="15" y="15" width="10" height="10" fill="#ff0000"/>
        </svg>"##;
        let events = import_svg_to_ass_events(svg, &SvgImportConfig::default()).expect("svg");
        assert_eq!(
            events.len(),
            3,
            "adjacent red pair merges, but interleaved red after blue stays on top: {events:?}"
        );
        assert!(events[0].text().contains(r"\1c&H0000FF&"));
        assert!(events[0].text().contains("m 0 0"));
        assert!(events[0].text().contains("m 5 5"));
        assert!(!events[0].text().contains("m 15 15"));
        assert!(events[1].text().contains(r"\1c&HFF0000&"));
        assert!(events[2].text().contains(r"\1c&H0000FF&"));
        assert!(events[2].text().contains("m 15 15"));
    }
}
