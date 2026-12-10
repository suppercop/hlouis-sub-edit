//! After Effects & Mocha Pro motion data parser, exporter, and ASS script applier.
//!
//! Supports `Adobe After Effects 6.0 / 7.0 / 8.0 / 9.0+ Keyframe Data` (`Transform` properties
//! and `Corner Pin` / `CC Power Pin` / Mocha Pro 4-corner pin exports) cleanly in pure Rust.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::ops::Bound;

use ass_core::{AssEvent, EditCommand, ScriptFile};

use crate::perspective::{
    PerspectiveTags, PlanarHomography, apply_perspective_tags_into, is_valid_perspective_quad,
    solve_perspective_quad, solve_planar_homography,
};
use crate::sign_tracker::{
    TrackedFramePose, frame_time_window_cs, parse_leading_pos_tag, parse_leading_scalar_tag,
    play_res_from_script, transform_clip_tags_with, validate_and_sort_rows,
};
use crate::{Vec2, round_2dec, upsert_leading_tag};

/// Detected motion clipboard/text format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MotionDataFormat {
    /// Adobe After Effects `Transform` (`Position`, `Anchor Point`, `Scale`, `Rotation`).
    AfterEffectsTransform,
    /// Mocha Pro / AE `Corner Pin` (`Upper Left`, `Upper Right`, `Lower Left`, `Lower Right`).
    MochaCornerPin,
}

/// Single keyframe sample parsed from motion tracking data.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MotionKeyframe {
    pub frame: u32,
    pub time_ms: i64,
    /// Feature center position in source video pixels.
    pub position: Vec2,
    pub anchor: Option<Vec2>,
    /// Horizontal scale percentage (`100.0` = 1x).
    pub scale_x: f64,
    /// Vertical scale percentage (`100.0` = 1x).
    pub scale_y: f64,
    /// Counter-clockwise screen Z rotation in degrees (ASS `\frz` sign convention).
    pub rotation_z: f64,
    pub rotation_x: f64,
    pub rotation_y: f64,
    pub opacity: Option<f64>,
    /// Perspective corners `[TL, TR, BR, BL]` in source video pixels for corner-pin data.
    pub corner_quad: Option<[Vec2; 4]>,
}

/// Parsed motion stream returned by [`parse_motion_data`].
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedMotionData {
    pub format: MotionDataFormat,
    pub units_per_second: f64,
    pub source_width: Option<u32>,
    pub source_height: Option<u32>,
    pub keyframes: Vec<MotionKeyframe>,
}

/// Options controlling [`apply_motion_data_to_script`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct MotionApplyOptions {
    pub apply_position: bool,
    pub apply_scale: bool,
    pub apply_rotation: bool,
    pub apply_perspective: bool,
    pub track_clip_tags: bool,
    /// Shift/transform relative to the first keyframe when the line already defines base tags.
    pub relative_to_first_keyframe: bool,
    /// Optional video width override (`0` uses `source_width` or `PlayResX`).
    pub video_width: u32,
    /// Optional video height override (`0` uses `source_height` or `PlayResY`).
    pub video_height: u32,
}

impl Default for MotionApplyOptions {
    fn default() -> Self {
        Self {
            apply_position: true,
            apply_scale: true,
            apply_rotation: true,
            apply_perspective: true,
            track_clip_tags: true,
            relative_to_first_keyframe: true,
            video_width: 0,
            video_height: 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveSection {
    Position,
    AnchorPoint,
    Scale,
    RotationZ,
    RotationX,
    RotationY,
    Opacity,
    Corner(usize),
}

#[derive(Debug, Clone, Default)]
struct ScalarTrack {
    static_val: Option<f64>,
    keys: BTreeMap<u32, f64>,
}

impl ScalarTrack {
    fn insert(&mut self, frame: Option<u32>, val: f64) {
        if let Some(f) = frame {
            self.keys.insert(f, val);
        } else {
            self.static_val = Some(val);
        }
    }

    fn is_empty(&self) -> bool {
        self.static_val.is_none() && self.keys.is_empty()
    }

    fn sample(&self, frame: u32, default_val: f64) -> f64 {
        if let Some(&exact) = self.keys.get(&frame) {
            return exact;
        }
        let prev = self.keys.range(..frame).next_back();
        let next = self
            .keys
            .range((Bound::Excluded(frame), Bound::Unbounded))
            .next();
        match (prev, next) {
            (Some((&f0, &v0)), Some((&f1, &v1))) if f1 > f0 => {
                let t = f64::from(frame - f0) / f64::from(f1 - f0);
                v0 + (v1 - v0) * t
            }
            (Some((_, &v0)), None) => v0,
            (None, Some((_, &v1))) => v1,
            _ => self.static_val.unwrap_or(default_val),
        }
    }
}

#[derive(Debug, Clone, Default)]
struct Vec2Track {
    static_val: Option<Vec2>,
    keys: BTreeMap<u32, Vec2>,
}

impl Vec2Track {
    fn insert(&mut self, frame: Option<u32>, val: Vec2) {
        if let Some(f) = frame {
            self.keys.insert(f, val);
        } else {
            self.static_val = Some(val);
        }
    }

    fn is_empty(&self) -> bool {
        self.static_val.is_none() && self.keys.is_empty()
    }

    fn sample(&self, frame: u32, default_val: Vec2) -> Vec2 {
        if let Some(&exact) = self.keys.get(&frame) {
            return exact;
        }
        let prev = self.keys.range(..frame).next_back();
        let next = self
            .keys
            .range((Bound::Excluded(frame), Bound::Unbounded))
            .next();
        match (prev, next) {
            (Some((&f0, &v0)), Some((&f1, &v1))) if f1 > f0 => {
                let t = f64::from(frame - f0) / f64::from(f1 - f0);
                Vec2::new(v0.x + (v1.x - v0.x) * t, v0.y + (v1.y - v0.y) * t)
            }
            (Some((_, &v0)), None) => v0,
            (None, Some((_, &v1))) => v1,
            _ => self.static_val.unwrap_or(default_val),
        }
    }
}

#[derive(Debug, Default)]
struct ParseAccum {
    units_per_second: Option<f64>,
    source_width: Option<u32>,
    source_height: Option<u32>,
    position: Vec2Track,
    anchor: Vec2Track,
    scale: Vec2Track,
    rot_z: ScalarTrack,
    rot_x: ScalarTrack,
    rot_y: ScalarTrack,
    opacity: ScalarTrack,
    corners: [Vec2Track; 4],
}

fn classify_section(line: &str) -> Option<ActiveSection> {
    let lower = line.trim().to_ascii_lowercase();
    if lower.is_empty()
        || lower.starts_with("adobe after effects")
        || lower.starts_with("end of keyframe data")
    {
        return None;
    }

    // AE/Mocha Corner Pin ordering: 0=UL(TL), 1=UR(TR), 2=LR(BR), 3=LL(BL).
    if lower.contains("corner pin") || lower.contains("power pin") {
        if lower.contains("upper left") || lower.contains("top left") || lower.contains("0001") {
            return Some(ActiveSection::Corner(0));
        }
        if lower.contains("upper right") || lower.contains("top right") || lower.contains("0002") {
            return Some(ActiveSection::Corner(1));
        }
        if lower.contains("lower right") || lower.contains("bottom right") || lower.contains("0004")
        {
            return Some(ActiveSection::Corner(2));
        }
        if lower.contains("lower left") || lower.contains("bottom left") || lower.contains("0003") {
            return Some(ActiveSection::Corner(3));
        }
    }

    let last_part = lower.rsplit('\t').next().unwrap_or(&lower).trim();
    match last_part {
        "position" => Some(ActiveSection::Position),
        "anchor point" => Some(ActiveSection::AnchorPoint),
        "scale" => Some(ActiveSection::Scale),
        "rotation" | "z rotation" => Some(ActiveSection::RotationZ),
        "x rotation" => Some(ActiveSection::RotationX),
        "y rotation" => Some(ActiveSection::RotationY),
        "opacity" => Some(ActiveSection::Opacity),
        _ => None,
    }
}

fn parse_metadata_line(line: &str, acc: &mut ParseAccum) -> bool {
    let lower = line.trim().to_ascii_lowercase();
    if lower.contains("after effects") && lower.contains("keyframe data") {
        return true;
    }
    let val_tok = line.trim().rsplit(['\t', ' ']).find(|s| !s.is_empty());
    let Some(raw_val) = val_tok else {
        return false;
    };
    if lower.starts_with("units per second") {
        if let Ok(v) = raw_val.parse::<f64>()
            && v.is_finite()
            && v > 0.0
        {
            acc.units_per_second = Some(v);
        }
        return true;
    }
    if lower.starts_with("source width") {
        if let Ok(v) = raw_val.parse::<f64>()
            && v.is_finite()
        {
            let rounded = v.round();
            if (1.0..=65_536.0).contains(&rounded) {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                {
                    acc.source_width = Some(rounded as u32);
                }
            }
        }
        return true;
    }
    if lower.starts_with("source height") {
        if let Ok(v) = raw_val.parse::<f64>()
            && v.is_finite()
        {
            let rounded = v.round();
            if (1.0..=65_536.0).contains(&rounded) {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                {
                    acc.source_height = Some(rounded as u32);
                }
            }
        }
        return true;
    }
    lower.starts_with("source pixel aspect ratio") || lower.starts_with("comp pixel aspect ratio")
}

fn parse_frame_num(tok: &str) -> Option<u32> {
    let trimmed = tok.trim();
    if trimmed.is_empty() {
        return None;
    }
    let val = trimmed.parse::<f64>().ok()?;
    if !val.is_finite() || val < 0.0 {
        return None;
    }
    let rounded = val.round();
    if !rounded.is_finite() || rounded < 0.0 || rounded > f64::from(u32::MAX) {
        return None;
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    Some(rounded as u32)
}

fn parse_data_row(
    line: &str,
    frame_col_idx: Option<usize>,
    saw_frame_header: Option<bool>,
    arity: usize,
) -> Option<(Option<u32>, Vec<f64>)> {
    if line.contains('\t') {
        let cols: Vec<&str> = line.split('\t').collect();
        if saw_frame_header == Some(false) {
            let mut vals = Vec::with_capacity(arity);
            for tok in &cols {
                let trimmed = tok.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Ok(v) = trimmed.parse::<f64>()
                    && v.is_finite()
                {
                    vals.push(v);
                }
            }
            return (vals.len() >= arity).then_some((None, vals));
        }
        let f_col = frame_col_idx.unwrap_or(1);
        if cols.len() <= f_col + arity {
            return None;
        }
        let frame_str = cols[f_col].trim();
        let frame = if frame_str.is_empty() {
            None
        } else {
            Some(parse_frame_num(frame_str)?)
        };
        let mut vals = Vec::with_capacity(arity);
        for tok in cols.iter().skip(f_col + 1) {
            let trimmed = tok.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(v) = trimmed.parse::<f64>()
                && v.is_finite()
            {
                vals.push(v);
            }
        }
        return (vals.len() >= arity).then_some((frame, vals));
    }

    let tokens: Vec<&str> = line.split_whitespace().collect();
    if tokens.len() < arity {
        return None;
    }
    if saw_frame_header == Some(false) || tokens.len() == arity {
        let vals: Option<Vec<f64>> = tokens
            .iter()
            .map(|t| t.parse::<f64>().ok().filter(|v| v.is_finite()))
            .collect();
        return vals.filter(|v| v.len() >= arity).map(|v| (None, v));
    }
    let frame = parse_frame_num(tokens[0])?;
    let vals: Option<Vec<f64>> = tokens[1..]
        .iter()
        .take(arity.max(3))
        .map(|t| t.parse::<f64>().ok().filter(|v| v.is_finite()))
        .collect();
    let v = vals?;
    (v.len() >= arity).then_some((Some(frame), v))
}

fn section_arity(sec: ActiveSection) -> usize {
    match sec {
        ActiveSection::Position
        | ActiveSection::AnchorPoint
        | ActiveSection::Scale
        | ActiveSection::Corner(_) => 2,
        ActiveSection::RotationZ
        | ActiveSection::RotationX
        | ActiveSection::RotationY
        | ActiveSection::Opacity => 1,
    }
}

fn record_row(acc: &mut ParseAccum, sec: ActiveSection, frame: Option<u32>, vals: &[f64]) {
    match sec {
        ActiveSection::Position => acc.position.insert(frame, Vec2::new(vals[0], vals[1])),
        ActiveSection::AnchorPoint => acc.anchor.insert(frame, Vec2::new(vals[0], vals[1])),
        ActiveSection::Scale => acc.scale.insert(frame, Vec2::new(vals[0], vals[1])),
        // After Effects clockwise 2D rotation is negated for ASS counter-clockwise \frz.
        ActiveSection::RotationZ => acc.rot_z.insert(frame, -vals[0]),
        ActiveSection::RotationX => acc.rot_x.insert(frame, vals[0]),
        ActiveSection::RotationY => acc.rot_y.insert(frame, vals[0]),
        ActiveSection::Opacity => acc.opacity.insert(frame, vals[0]),
        ActiveSection::Corner(idx) => acc.corners[idx].insert(frame, Vec2::new(vals[0], vals[1])),
    }
}

fn corner_quad_metrics(anchor_quad: [Vec2; 4], quad: [Vec2; 4]) -> (Vec2, f64, f64, f64) {
    let center = Vec2::new(
        (quad[0].x + quad[1].x + quad[2].x + quad[3].x) * 0.25,
        (quad[0].y + quad[1].y + quad[2].y + quad[3].y) * 0.25,
    );
    let anc_u = Vec2::new(
        anchor_quad[1].x - anchor_quad[0].x,
        anchor_quad[1].y - anchor_quad[0].y,
    );
    let anc_v = Vec2::new(
        anchor_quad[3].x - anchor_quad[0].x,
        anchor_quad[3].y - anchor_quad[0].y,
    );
    let cur_u = Vec2::new(quad[1].x - quad[0].x, quad[1].y - quad[0].y);
    let cur_v = Vec2::new(quad[3].x - quad[0].x, quad[3].y - quad[0].y);
    let scale_x = 100.0 * cur_u.x.hypot(cur_u.y) / anc_u.x.hypot(anc_u.y).max(1e-6);
    let scale_y = 100.0 * cur_v.x.hypot(cur_v.y) / anc_v.x.hypot(anc_v.y).max(1e-6);
    let mut deg = ((-cur_u.y).atan2(cur_u.x) - (-anc_u.y).atan2(anc_u.x)).to_degrees();
    while deg <= -180.0 {
        deg += 360.0;
    }
    while deg > 180.0 {
        deg -= 360.0;
    }
    (center, scale_x, scale_y, deg)
}

fn collect_all_frames(acc: &ParseAccum) -> BTreeSet<u32> {
    let mut frames = BTreeSet::new();
    for track in [&acc.position, &acc.anchor, &acc.scale] {
        frames.extend(track.keys.keys().copied());
    }
    for track in [&acc.rot_z, &acc.rot_x, &acc.rot_y, &acc.opacity] {
        frames.extend(track.keys.keys().copied());
    }
    for track in &acc.corners {
        frames.extend(track.keys.keys().copied());
    }
    if frames.is_empty() {
        frames.insert(0);
    }
    frames
}

fn assemble_keyframes(
    acc: &ParseAccum,
    has_corners: bool,
    origin_frame: u32,
    start_time_ms: i64,
    effective_fps: f64,
) -> Vec<MotionKeyframe> {
    let frames = collect_all_frames(acc);
    let mut keyframes = Vec::with_capacity(frames.len());
    let first_raw = *frames.iter().next().unwrap_or(&0);
    let anchor_quad = has_corners.then(|| {
        [
            acc.corners[0].sample(first_raw, Vec2::new(0.0, 0.0)),
            acc.corners[1].sample(first_raw, Vec2::new(0.0, 0.0)),
            acc.corners[2].sample(first_raw, Vec2::new(0.0, 0.0)),
            acc.corners[3].sample(first_raw, Vec2::new(0.0, 0.0)),
        ]
    });

    for raw_f in frames {
        let rel_f = raw_f.saturating_sub(first_raw);
        #[allow(clippy::cast_possible_truncation)]
        let time_offset = (f64::from(rel_f) * 1000.0 / effective_fps).round() as i64;
        let frame = origin_frame.saturating_add(rel_f);
        let time_ms = start_time_ms.saturating_add(time_offset);

        let anchor =
            (!acc.anchor.is_empty()).then(|| acc.anchor.sample(raw_f, Vec2::new(0.0, 0.0)));
        let opacity = (!acc.opacity.is_empty()).then(|| acc.opacity.sample(raw_f, 100.0));

        if let Some(anc_q) = anchor_quad {
            let quad = [
                acc.corners[0].sample(raw_f, anc_q[0]),
                acc.corners[1].sample(raw_f, anc_q[1]),
                acc.corners[2].sample(raw_f, anc_q[2]),
                acc.corners[3].sample(raw_f, anc_q[3]),
            ];
            let (position, scale_x, scale_y, rotation_z) = corner_quad_metrics(anc_q, quad);
            keyframes.push(MotionKeyframe {
                frame,
                time_ms,
                position,
                anchor,
                scale_x,
                scale_y,
                rotation_z,
                rotation_x: 0.0,
                rotation_y: 0.0,
                opacity,
                corner_quad: Some(quad),
            });
        } else {
            let pos = acc.position.sample(raw_f, Vec2::new(0.0, 0.0));
            let sc = acc.scale.sample(raw_f, Vec2::new(100.0, 100.0));
            let rz = acc.rot_z.sample(raw_f, 0.0);
            let rx = acc.rot_x.sample(raw_f, 0.0);
            let ry = acc.rot_y.sample(raw_f, 0.0);
            keyframes.push(MotionKeyframe {
                frame,
                time_ms,
                position: pos,
                anchor,
                scale_x: sc.x,
                scale_y: sc.y,
                rotation_z: rz,
                rotation_x: rx,
                rotation_y: ry,
                opacity,
                corner_quad: None,
            });
        }
    }
    keyframes
}

/// Parses Adobe After Effects 6.0-9.0+ Keyframe Data or Mocha Pro Corner Pin clipboard text.
pub fn parse_motion_data(
    input: &str,
    fps: f64,
    origin_frame: u32,
    start_time_ms: i64,
) -> Result<ParsedMotionData, String> {
    let mut acc = ParseAccum::default();
    let mut current_section: Option<ActiveSection> = None;
    let mut frame_col_idx: Option<usize> = None;
    let mut saw_frame_header: Option<bool> = None;

    for raw_line in input.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            current_section = None;
            frame_col_idx = None;
            saw_frame_header = None;
            continue;
        }
        if parse_metadata_line(raw_line, &mut acc) {
            continue;
        }
        if let Some(sec) = classify_section(raw_line) {
            current_section = Some(sec);
            frame_col_idx = None;
            saw_frame_header = None;
            continue;
        }
        if let Some(sec) = current_section {
            let lower = trimmed.to_ascii_lowercase();
            if lower.contains("pixel") || lower.contains("percent") || lower.contains("degree") {
                let has_frame_col = if raw_line.contains('\t') {
                    let pos = raw_line
                        .split('\t')
                        .position(|c| c.trim().eq_ignore_ascii_case("frame"));
                    frame_col_idx = pos;
                    pos.is_some()
                } else {
                    lower.split_whitespace().any(|w| w == "frame")
                };
                saw_frame_header = Some(has_frame_col);
                continue;
            }
            if let Some((frame, vals)) = parse_data_row(
                raw_line,
                frame_col_idx,
                saw_frame_header,
                section_arity(sec),
            ) {
                record_row(&mut acc, sec, frame, &vals);
            }
        }
    }

    let has_corners = acc.corners.iter().all(|c| !c.is_empty());
    let has_transform = !acc.position.is_empty()
        || !acc.scale.is_empty()
        || !acc.rot_z.is_empty()
        || !acc.anchor.is_empty();
    if !has_corners && !has_transform {
        return Err("no supported After Effects or Mocha Corner Pin motion data found".to_owned());
    }

    let format = if has_corners {
        MotionDataFormat::MochaCornerPin
    } else {
        MotionDataFormat::AfterEffectsTransform
    };

    let units_per_second = acc.units_per_second.unwrap_or_else(|| {
        if fps.is_finite() && fps > 0.0 {
            fps
        } else {
            24.0
        }
    });
    let effective_fps = if fps.is_finite() && fps > 0.0 {
        fps
    } else {
        units_per_second
    };
    let keyframes = assemble_keyframes(
        &acc,
        has_corners,
        origin_frame,
        start_time_ms,
        effective_fps,
    );

    Ok(ParsedMotionData {
        format,
        units_per_second,
        source_width: acc.source_width,
        source_height: acc.source_height,
        keyframes,
    })
}

/// Exports tracked sign poses into Adobe After Effects 8.0 Keyframe Data clipboard text.
#[must_use]
pub fn export_after_effects_keyframe_data(
    poses: &[TrackedFramePose],
    video_w: u32,
    video_h: u32,
    fps: f64,
) -> String {
    let valid_fps = if fps.is_finite() && fps > 0.0 {
        fps
    } else {
        23.976
    };
    let mut out = String::with_capacity(poses.len() * 64 + 256);
    let _ = writeln!(out, "Adobe After Effects 8.0 Keyframe Data\n");
    let _ = writeln!(out, "\tUnits Per Second\t{valid_fps:.3}");
    let _ = writeln!(out, "\tSource Width\t{video_w}");
    let _ = writeln!(out, "\tSource Height\t{video_h}");
    let _ = writeln!(out, "\tSource Pixel Aspect Ratio\t1");
    let _ = writeln!(out, "\tComp Pixel Aspect Ratio\t1\n");

    let active: Vec<&TrackedFramePose> = poses
        .iter()
        .filter(|p| !p.confidence.is_occluded())
        .collect();
    if !active.is_empty() {
        let _ = writeln!(out, "Transform\tPosition");
        let _ = writeln!(out, "\tFrame\tX pixels\tY pixels\tZ pixels");
        for p in &active {
            let _ = writeln!(
                out,
                "\t{}\t{:.3}\t{:.3}\t0",
                p.frame, p.center.x, p.center.y
            );
        }
        out.push('\n');

        let _ = writeln!(out, "Transform\tScale");
        let _ = writeln!(out, "\tFrame\tX percent\tY percent\tZ percent");
        for p in &active {
            let _ = writeln!(
                out,
                "\t{}\t{:.3}\t{:.3}\t100",
                p.frame,
                p.scale_x * 100.0,
                p.scale_y * 100.0
            );
        }
        out.push('\n');

        let _ = writeln!(out, "Transform\tRotation");
        let _ = writeln!(out, "\tFrame\tdegrees");
        for p in &active {
            let _ = writeln!(out, "\t{}\t{:.3}", p.frame, -p.rotation_deg);
        }
        out.push('\n');
    }

    let _ = writeln!(out, "End of Keyframe Data");
    out
}

#[inline]
fn scale_motion_quad(q: [Vec2; 4], sx: f64, sy: f64) -> [Vec2; 4] {
    [
        Vec2::new(q[0].x * sx, q[0].y * sy),
        Vec2::new(q[1].x * sx, q[1].y * sy),
        Vec2::new(q[2].x * sx, q[2].y * sy),
        Vec2::new(q[3].x * sx, q[3].y * sy),
    ]
}

struct AnchorMotionPersp {
    anc_h: Option<PlanarHomography>,
    half_w: f64,
    half_h: f64,
}

impl AnchorMotionPersp {
    fn from_ref_kf(ref_kf: &MotionKeyframe, sx: f64, sy: f64) -> Option<Self> {
        let ref_q_raw = ref_kf.corner_quad?;
        let anc_q = scale_motion_quad(ref_q_raw, sx, sy);
        let anc_w = f64::midpoint(
            (anc_q[1].x - anc_q[0].x).hypot(anc_q[1].y - anc_q[0].y),
            (anc_q[2].x - anc_q[3].x).hypot(anc_q[2].y - anc_q[3].y),
        );
        let anc_hh = f64::midpoint(
            (anc_q[3].x - anc_q[0].x).hypot(anc_q[3].y - anc_q[0].y),
            (anc_q[2].x - anc_q[1].x).hypot(anc_q[2].y - anc_q[1].y),
        );
        Some(Self {
            anc_h: solve_planar_homography(anc_q, 1.0, 1.0),
            half_w: (anc_w * 0.5).max(1.0),
            half_h: (anc_hh * 0.5).max(1.0),
        })
    }
}

struct KfMotionPersp {
    cur_h: Option<PlanarHomography>,
    tags: PerspectiveTags,
}

impl KfMotionPersp {
    fn from_kf(
        kf: &MotionKeyframe,
        anchor: &AnchorMotionPersp,
        sx: f64,
        sy: f64,
        play_res_y: f64,
    ) -> Option<Self> {
        let cur_q = scale_motion_quad(kf.corner_quad?, sx, sy);
        if !is_valid_perspective_quad(cur_q) {
            return None;
        }
        let tags = solve_perspective_quad(cur_q, anchor.half_w, anchor.half_h, play_res_y)?;
        let cur_h = solve_planar_homography(cur_q, 1.0, 1.0);
        Some(Self { cur_h, tags })
    }
}

#[cfg(test)]
fn apply_motion_kf_to_text(
    base_text: &str,
    kf: &MotionKeyframe,
    ref_kf: &MotionKeyframe,
    scale: (f64, f64),
    play_res_y: f64,
    opts: &MotionApplyOptions,
    scratch: &mut String,
) -> String {
    let (sx, sy) = scale;
    let anchor_persp = opts
        .apply_perspective
        .then(|| AnchorMotionPersp::from_ref_kf(ref_kf, sx, sy))
        .flatten();
    let kf_persp = anchor_persp
        .as_ref()
        .and_then(|anc| KfMotionPersp::from_kf(kf, anc, sx, sy, play_res_y));
    let mut tag_buf = String::new();
    let mut tmp_buf = String::new();
    let mut out_buf = String::new();
    apply_motion_kf_to_text_into(
        base_text,
        kf,
        ref_kf,
        scale,
        anchor_persp.as_ref(),
        kf_persp.as_ref(),
        opts,
        scratch,
        &mut tag_buf,
        &mut tmp_buf,
        &mut out_buf,
    );
    out_buf
}

#[allow(clippy::too_many_arguments)]
fn apply_motion_kf_to_text_into(
    base_text: &str,
    kf: &MotionKeyframe,
    ref_kf: &MotionKeyframe,
    scale: (f64, f64),
    anchor_persp: Option<&AnchorMotionPersp>,
    kf_persp: Option<&KfMotionPersp>,
    opts: &MotionApplyOptions,
    scratch: &mut String,
    tag_buf: &mut String,
    tmp_buf: &mut String,
    out_buf: &mut String,
) {
    let (sx, sy) = scale;
    if opts.apply_perspective
        && let (Some(anchor), Some(cur)) = (anchor_persp, kf_persp)
    {
        let warp_pt = |pt: Vec2| -> Vec2 {
            if let (Some(ah), Some(ch)) = (anchor.anc_h.as_ref(), cur.cur_h.as_ref())
                && let Some(uv) = ah.unproject(pt.x, pt.y)
                && let Some(proj) = ch.project(uv.x, uv.y)
            {
                return proj;
            }
            pt
        };
        let mut composed = cur.tags;
        if opts.relative_to_first_keyframe {
            let horz_scale = parse_leading_scalar_tag(base_text, "fscx").unwrap_or(100.0);
            let vert_scale = parse_leading_scalar_tag(base_text, "fscy").unwrap_or(100.0);
            let orig_rz_deg = parse_leading_scalar_tag(base_text, "frz").unwrap_or(0.0);
            composed.fscx *= horz_scale / 100.0;
            composed.fscy *= vert_scale / 100.0;
            composed.frz += orig_rz_deg;
            if let Some(bp) = parse_leading_pos_tag(base_text) {
                let mapped = warp_pt(bp);
                let dx = mapped.x - composed.pos.x;
                let dy = mapped.y - composed.pos.y;
                composed.pos = mapped;
                composed.org.x += dx;
                composed.org.y += dy;
            }
        }
        if opts.track_clip_tags {
            let clipped = transform_clip_tags_with(base_text, warp_pt, scratch);
            apply_perspective_tags_into(&clipped, &composed, tag_buf, tmp_buf, out_buf);
        } else {
            apply_perspective_tags_into(base_text, &composed, tag_buf, tmp_buf, out_buf);
        }
        return;
    }

    let affine = apply_affine_motion_tags(base_text, kf, ref_kf, sx, sy, opts, scratch);
    out_buf.clear();
    out_buf.push_str(&affine);
}

fn apply_affine_motion_tags(
    base_text: &str,
    kf: &MotionKeyframe,
    ref_kf: &MotionKeyframe,
    sx: f64,
    sy: f64,
    opts: &MotionApplyOptions,
    scratch: &mut String,
) -> String {
    let ref_pos = Vec2::new(ref_kf.position.x * sx, ref_kf.position.y * sy);
    let cur_pos = Vec2::new(kf.position.x * sx, kf.position.y * sy);
    let scale_ratio_x = if ref_kf.scale_x.abs() > 1e-6 {
        kf.scale_x / ref_kf.scale_x
    } else {
        1.0
    };
    let scale_ratio_y = if ref_kf.scale_y.abs() > 1e-6 {
        kf.scale_y / ref_kf.scale_y
    } else {
        1.0
    };
    let rel_rot_deg = kf.rotation_z - ref_kf.rotation_z;
    let map_pt = |pt: Vec2| -> Vec2 {
        let dx = (pt.x - ref_pos.x) * if opts.apply_scale { scale_ratio_x } else { 1.0 };
        let dy = (pt.y - ref_pos.y) * if opts.apply_scale { scale_ratio_y } else { 1.0 };
        let rad = if opts.apply_rotation {
            (-rel_rot_deg).to_radians()
        } else {
            0.0
        };
        let (s, c) = rad.sin_cos();
        let rx = c * dx - s * dy;
        let ry = s * dx + c * dy;
        if opts.apply_position {
            Vec2::new(cur_pos.x + rx, cur_pos.y + ry)
        } else {
            Vec2::new(ref_pos.x + rx, ref_pos.y + ry)
        }
    };

    let mut out = if opts.track_clip_tags {
        transform_clip_tags_with(base_text, map_pt, scratch)
    } else {
        base_text.to_owned()
    };

    if opts.apply_position {
        let target_pos = if opts.relative_to_first_keyframe {
            parse_leading_pos_tag(base_text).map_or(cur_pos, map_pt)
        } else {
            cur_pos
        };
        scratch.clear();
        let _ = write!(
            scratch,
            r"\pos({:.2},{:.2})",
            round_2dec(target_pos.x),
            round_2dec(target_pos.y)
        );
        out = upsert_leading_tag(&out, "pos", scratch);
    }

    if opts.apply_scale {
        let out_scale_x = if opts.relative_to_first_keyframe {
            parse_leading_scalar_tag(base_text, "fscx").unwrap_or(100.0) * scale_ratio_x
        } else {
            kf.scale_x
        };
        let out_scale_y = if opts.relative_to_first_keyframe {
            parse_leading_scalar_tag(base_text, "fscy").unwrap_or(100.0) * scale_ratio_y
        } else {
            kf.scale_y
        };
        if (out_scale_x - 100.0).abs() > 1e-3
            || parse_leading_scalar_tag(base_text, "fscx").is_some()
        {
            scratch.clear();
            let _ = write!(scratch, r"\fscx{:.2}", round_2dec(out_scale_x));
            out = upsert_leading_tag(&out, "fscx", scratch);
        }
        if (out_scale_y - 100.0).abs() > 1e-3
            || parse_leading_scalar_tag(base_text, "fscy").is_some()
        {
            scratch.clear();
            let _ = write!(scratch, r"\fscy{:.2}", round_2dec(out_scale_y));
            out = upsert_leading_tag(&out, "fscy", scratch);
        }
    }

    if opts.apply_rotation {
        let target_rz = if opts.relative_to_first_keyframe {
            parse_leading_scalar_tag(base_text, "frz").unwrap_or(0.0) + rel_rot_deg
        } else {
            kf.rotation_z
        };
        if target_rz.abs() > 1e-3 || parse_leading_scalar_tag(base_text, "frz").is_some() {
            scratch.clear();
            let _ = write!(scratch, r"\frz{:.2}", round_2dec(target_rz));
            out = upsert_leading_tag(&out, "frz", scratch);
        }
        if kf.rotation_x.abs() > 1e-3 {
            scratch.clear();
            let _ = write!(scratch, r"\frx{:.2}", round_2dec(kf.rotation_x));
            out = upsert_leading_tag(&out, "frx", scratch);
        }
        if kf.rotation_y.abs() > 1e-3 {
            scratch.clear();
            let _ = write!(scratch, r"\fry{:.2}", round_2dec(kf.rotation_y));
            out = upsert_leading_tag(&out, "fry", scratch);
        }
    }

    out
}

/// Applies parsed [`ParsedMotionData`] keyframes onto `selected_rows` as one atomic [`EditCommand`].
#[allow(clippy::too_many_lines)]
pub fn apply_motion_data_to_script(
    script: &ScriptFile,
    selected_rows: &[usize],
    data: &ParsedMotionData,
    frame_times_ms: &[(u32, i64, i64)],
    opts: &MotionApplyOptions,
) -> Result<(EditCommand, usize), String> {
    const MAX_EMITTED_EVENTS: usize = 500_000;
    if data.keyframes.is_empty() {
        return Err("motion data contains no keyframes".to_owned());
    }
    let rows = validate_and_sort_rows(script, selected_rows)?;
    let (play_res_x, play_res_y) = play_res_from_script(script);
    let video_w = if opts.video_width > 0 {
        f64::from(opts.video_width)
    } else if let Some(sw) = data.source_width
        && sw > 0
    {
        f64::from(sw)
    } else {
        play_res_x
    };
    let video_h = if opts.video_height > 0 {
        f64::from(opts.video_height)
    } else if let Some(sh) = data.source_height
        && sh > 0
    {
        f64::from(sh)
    } else {
        play_res_y
    };
    let sx = play_res_x / video_w;
    let sy = play_res_y / video_h;

    let sec = script
        .events_section()
        .ok_or_else(|| "script has no [Events] section".to_owned())?;
    let source_events: Vec<(usize, AssEvent)> = rows
        .iter()
        .filter_map(|&idx| sec.get_event(idx).cloned().map(|ev| (idx, ev)))
        .collect();

    #[allow(clippy::cast_possible_truncation)]
    let fallback_dur = if data.units_per_second.is_finite() && data.units_per_second > 0.0 {
        (1000.0 / data.units_per_second).round() as i64
    } else {
        42
    };

    let ref_kf = &data.keyframes[0];
    let frame_times_sorted = frame_times_ms.windows(2).all(|w| w[0].0 <= w[1].0);
    let expected_emitted = data
        .keyframes
        .len()
        .checked_mul(source_events.len())
        .filter(|&n| n <= MAX_EMITTED_EVENTS)
        .ok_or_else(|| {
            format!(
                "motion data emission ({} keyframes * {} rows) exceeds maximum {MAX_EMITTED_EVENTS} events",
                data.keyframes.len(),
                source_events.len()
            )
        })?;
    let mut emitted = Vec::with_capacity(expected_emitted);
    let mut scratch = String::with_capacity(128);
    let mut tag_buf = String::with_capacity(128);
    let mut tmp_buf = String::with_capacity(128);
    let mut out_buf = String::with_capacity(256);

    let anchor_persp = opts
        .apply_perspective
        .then(|| AnchorMotionPersp::from_ref_kf(ref_kf, sx, sy))
        .flatten();

    for kf in &data.keyframes {
        let (start, end) = frame_time_window_cs(
            kf.frame,
            kf.time_ms,
            frame_times_ms,
            frame_times_sorted,
            fallback_dur,
        );
        let kf_persp = anchor_persp
            .as_ref()
            .and_then(|anc| KfMotionPersp::from_kf(kf, anc, sx, sy, play_res_y));
        for (_, src_ev) in &source_events {
            apply_motion_kf_to_text_into(
                src_ev.text(),
                kf,
                ref_kf,
                (sx, sy),
                anchor_persp.as_ref(),
                kf_persp.as_ref(),
                opts,
                &mut scratch,
                &mut tag_buf,
                &mut tmp_buf,
                &mut out_buf,
            );
            let mut ev = src_ev.clone_with_new_id();
            ev.set_start(start);
            ev.set_end(end);
            ev.set_text(out_buf.clone());
            emitted.push(ev);
        }
    }

    let insert_base = rows[0];
    let emitted_count = emitted.len();
    let cmd_cap = emitted_count
        .checked_add(1)
        .filter(|&n| n <= MAX_EMITTED_EVENTS + 1)
        .ok_or_else(|| {
            format!(
                "motion data command count {emitted_count} exceeds maximum {MAX_EMITTED_EVENTS}"
            )
        })?;
    let mut cmds = Vec::with_capacity(cmd_cap);
    cmds.push(EditCommand::DeleteEvents(source_events));
    for (offset, ev) in emitted.into_iter().enumerate() {
        cmds.push(EditCommand::InsertEvent {
            index: insert_base + offset,
            event: ev,
        });
    }

    Ok((EditCommand::Batch(cmds), emitted_count))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn w14_motion_data_frame_overflow_u32_max_sample_and_static_ae() {
        // Overflowing frame index (> u32::MAX) must be rejected cleanly instead of truncating.
        let overflow_ae = "\
Adobe After Effects 6.0 Keyframe Data\n\
\tFrame\tX pixels\tY pixels\n\
\t4294967296\t100\t200\n\
End of Keyframe Data\n";
        assert!(parse_motion_data(overflow_ae, 24.0, 0, 0).is_err());

        // Static 3-col X Y Z AE data without Frame header must parse as frame 0 at (100, 200),
        // NOT mistake X=100 for frame 100 and (200, 0) for (X, Y).
        let static_xyz = "\
Adobe After Effects 6.0 Keyframe Data\n\
Transform\tPosition\n\
\tX pixels\tY pixels\tZ pixels\n\
\t100\t200\t0\n\
End of Keyframe Data\n";
        let parsed = parse_motion_data(static_xyz, 24.0, 0, 0).expect("static 3-col AE");
        assert_eq!(parsed.keyframes.len(), 1);
        assert_eq!(parsed.keyframes[0].frame, 0);
        assert_eq!(parsed.keyframes[0].position, Vec2::new(100.0, 200.0));
    }

    #[test]
    fn w14_motion_data_track_u32_max_and_perspective_fallback() {
        // ScalarTrack::sample & Vec2Track::sample must not overflow at frame == u32::MAX.
        let mut st = ScalarTrack::default();
        st.keys.insert(u32::MAX, 42.0);
        assert_eq!(st.sample(u32::MAX, 0.0), 42.0);
        let mut vt = Vec2Track::default();
        vt.keys.insert(u32::MAX, Vec2::new(7.0, 9.0));
        assert_eq!(
            vt.sample(u32::MAX, Vec2::new(0.0, 0.0)),
            Vec2::new(7.0, 9.0)
        );

        // Perspective fallback to affine uses `base_text` (never transformed `text`).
        let ref_kf = MotionKeyframe {
            frame: 0,
            time_ms: 0,
            position: Vec2::new(100.0, 100.0),
            anchor: None,
            scale_x: 100.0,
            scale_y: 100.0,
            rotation_z: 0.0,
            rotation_x: 0.0,
            rotation_y: 0.0,
            opacity: None,
            corner_quad: Some([
                Vec2::new(0.0, 0.0),
                Vec2::new(100.0, 0.0),
                Vec2::new(100.0, 100.0),
                Vec2::new(0.0, 100.0),
            ]),
        };
        let cur_kf = MotionKeyframe {
            frame: 1,
            time_ms: 42,
            position: Vec2::new(150.0, 150.0),
            anchor: None,
            scale_x: 100.0,
            scale_y: 100.0,
            rotation_z: 0.0,
            rotation_x: 0.0,
            rotation_y: 0.0,
            opacity: None,
            corner_quad: Some([
                Vec2::new(100.0, 100.0),
                Vec2::new(100.001, 100.0),
                Vec2::new(100.0, 100.001),
                Vec2::new(99.999, 100.0),
            ]),
        };
        let mut scratch = String::new();
        let fallback_out = apply_motion_kf_to_text(
            r"{\clip(m 0 0 l 10 0 10 10)}Line",
            &cur_kf,
            &ref_kf,
            (1.0, 1.0),
            1080.0,
            &MotionApplyOptions {
                apply_perspective: true,
                track_clip_tags: true,
                ..MotionApplyOptions::default()
            },
            &mut scratch,
        );
        assert!(fallback_out.contains(r"\clip(m "), "{fallback_out}");
        assert!(fallback_out.ends_with("Line"), "{fallback_out}");

        // Unsorted `frame_times_ms` still resolves exact window in `apply_motion_data_to_script`.
        let mut script = ass_core::ScriptFile::new_default();
        script
            .ensure_events_section_mut()
            .push_event(ass_core::AssEvent::dialogue(
                ass_core::AssTime::ZERO,
                ass_core::AssTime::from_cs(200),
                "Motion",
            ));
        let pdata = ParsedMotionData {
            format: MotionDataFormat::AfterEffectsTransform,
            units_per_second: 24.0,
            source_width: None,
            source_height: None,
            keyframes: vec![ref_kf, cur_kf],
        };
        let unsorted = [(1u32, 42i64, 83i64), (0u32, 0i64, 42i64)];
        let (cmd, n) = apply_motion_data_to_script(
            &script,
            &[0],
            &pdata,
            &unsorted,
            &MotionApplyOptions::default(),
        )
        .expect("unsorted apply");
        assert_eq!(n, 2);
        cmd.apply(&mut script).expect("apply");
        assert_eq!(script.events().next().expect("e0").start().as_cs(), 0);
        assert_eq!(script.events().next().expect("e0").end().as_cs(), 4);
    }

    #[test]
    fn w14_p0_21_motion_data_rejects_oversized_emission_product_without_oom() {
        let mut script = ass_core::ScriptFile::new_default();
        let ev_sec = script.ensure_events_section_mut();
        for _ in 0..501 {
            ev_sec.push_event(ass_core::AssEvent::dialogue(
                ass_core::AssTime::ZERO,
                ass_core::AssTime::from_cs(100),
                "Line",
            ));
        }
        let rows: Vec<usize> = (0..501).collect();
        let base_kf = MotionKeyframe {
            frame: 0,
            time_ms: 0,
            position: Vec2::new(10.0, 20.0),
            anchor: None,
            scale_x: 100.0,
            scale_y: 100.0,
            rotation_z: 0.0,
            rotation_x: 0.0,
            rotation_y: 0.0,
            opacity: None,
            corner_quad: None,
        };
        let pdata = ParsedMotionData {
            format: MotionDataFormat::AfterEffectsTransform,
            units_per_second: 24.0,
            source_width: None,
            source_height: None,
            keyframes: vec![base_kf; 1_001],
        };
        let err = apply_motion_data_to_script(
            &script,
            &rows,
            &pdata,
            &[],
            &MotionApplyOptions::default(),
        )
        .expect_err("501 * 1001 > 500_000 must fail cleanly");
        assert!(err.contains("500000"), "{err}");
    }

    #[test]
    fn w14_p2_165_motion_data_rejects_huge_source_dimensions_and_avoids_move_overflow() {
        let bad_ae = "\
Adobe After Effects 6.0 Keyframe Data\n\
\tSource Width\t1000000000000\n\
\tSource Height\t0.1\n\
Transform\tPosition\n\
\tFrame\tX pixels\tY pixels\n\
\t0\t100\t200\n\
End of Keyframe Data\n";
        let parsed = parse_motion_data(bad_ae, 24.0, 0, 0).expect("parse bad source dims");
        assert_eq!(parsed.source_width, None);
        assert_eq!(parsed.source_height, None);

        let mv = crate::MoveTag {
            p1: Vec2::new(0.0, 0.0),
            p2: Vec2::new(100.0, 200.0),
            t1: Some(i64::MIN),
            t2: Some(i64::MAX),
        };
        let pos = crate::interpolate_move_pos(&mv, 0, 1000);
        assert!(pos.x.is_finite() && pos.y.is_finite());
        assert!((pos.x - 50.0).abs() < 1e-6);
        assert!((pos.y - 100.0).abs() < 1e-6);
    }

    #[test]
    fn h08_05_nonzero_first_frame_does_not_double_shift_origin() {
        let ae_abs = "\
Adobe After Effects 6.0 Keyframe Data\n\
\tUnits Per Second\t23.976\n\
Transform\tPosition\n\
\tFrame\tX pixels\tY pixels\n\
\t120\t320\t240\n\
\t121\t325\t244\n\
End of Keyframe Data\n";
        let parsed = parse_motion_data(ae_abs, 23.976, 120, 5005).expect("parse abs AE data");
        assert_eq!(parsed.keyframes.len(), 2);
        assert_eq!(parsed.keyframes[0].frame, 120);
        assert_eq!(parsed.keyframes[0].time_ms, 5005);
        assert!((parsed.keyframes[0].position.x - 320.0).abs() < 1e-6);
        assert_eq!(parsed.keyframes[1].frame, 121);
        assert!(parsed.keyframes[1].time_ms > 5005 && parsed.keyframes[1].time_ms < 5100);
        assert!((parsed.keyframes[1].position.x - 325.0).abs() < 1e-6);

        // Zero-based AE data stays unchanged relative to origin_frame.
        let ae_zero = "\
Adobe After Effects 6.0 Keyframe Data\n\
\tUnits Per Second\t24\n\
Transform\tPosition\n\
\tFrame\tX pixels\tY pixels\n\
\t0\t100\t200\n\
\t1\t104\t208\n\
End of Keyframe Data\n";
        let p0 = parse_motion_data(ae_zero, 24.0, 120, 5000).expect("parse zero-based AE data");
        assert_eq!(p0.keyframes[0].frame, 120);
        assert_eq!(p0.keyframes[0].time_ms, 5000);
        assert_eq!(p0.keyframes[1].frame, 121);
        assert_eq!(p0.keyframes[1].time_ms, 5042);
    }
}
