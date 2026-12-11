//! Aegisub 3.5.1 Vector Clip tool (`src/visual_tool_vector_clip.cpp` & `src/spline.cpp`).
//!
//! Supports all Aegisub vector-clip sub-modes:
//! - Drag point / control handle
//! - Append line (`l`)
//! - Append bicubic bezier (`b`)
//! - Convert line <-> bezier & bezier <-> B-spline
//! - Insert point on segment
//! - Remove point
//! - Freehand draw + Ramer-Douglas-Peucker freehand smoothing

use crate::Vec2;

/// Sub-mode for the Vector Clip tool (matches Aegisub `VisualToolVectorClip` toolbar).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VectorClipMode {
    Drag,
    Line,
    Bicubic,
    Convert,
    Insert,
    Remove,
    Freehand,
    FreehandSmooth,
}

/// Kind of vertex inside a vector clip contour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VectorVertexKind {
    /// Contour start (`m x y`).
    Move,
    /// Straight line endpoint (`l x y`).
    Line,
    /// Cubic bezier control point 1 (first pair of `b x1 y1 x2 y2 x3 y3`).
    BezierCtrl1,
    /// Cubic bezier control point 2 (second pair of `b`).
    BezierCtrl2,
    /// Cubic bezier endpoint (third pair of `b`).
    BezierEnd,
    /// Cubic B-spline control point (`s x1 y1 x2 y2 x3 y3 ...`).
    Spline,
    /// Extended B-spline control point (`p x y`).
    SplineExtend,
    /// Closes an open B-spline (`c` — no coordinates, `pos` unused).
    SplineClose,
}

/// A single editable vertex in a vector clip path.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VectorVertex {
    pub kind: VectorVertexKind,
    pub pos: Vec2,
}

/// Editable vector clip geometry (flat vertex array for L1-cache-resident hit-testing & drag).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct VectorClipPath {
    pub inverted: bool,
    pub scale: u32,
    pub vertices: Vec<VectorVertex>,
    /// Preserved verbatim input payload so untouched clips round-trip byte-identically.
    raw_original: Option<String>,
}

#[inline]
fn is_cmd_token(tok: &str) -> bool {
    if tok.len() != 1 {
        return false;
    }
    matches!(
        tok.as_bytes()[0].to_ascii_lowercase(),
        b'm' | b'n' | b'l' | b'b' | b's' | b'p' | b'c'
    )
}

#[inline]
fn parse_finite_f64(tok: &str) -> Option<f64> {
    let v = tok.parse::<f64>().ok()?;
    v.is_finite().then_some(v)
}

impl VectorClipPath {
    /// Coordinate scale factor (`2^(scale - 1)` when `scale > 1`, otherwise `1.0`) per ASS spec.
    #[inline]
    #[must_use]
    pub fn coord_scale(&self) -> f64 {
        if self.scale > 1 {
            f64::from(1u32 << (self.scale - 1).min(30))
        } else {
            1.0
        }
    }

    /// Converts a script-space coordinate to this clip's internal coordinate space.
    #[inline]
    #[must_use]
    pub fn script_to_clip(&self, p: Vec2) -> Vec2 {
        let s = self.coord_scale();
        Vec2::new(p.x * s, p.y * s)
    }

    /// Converts a coordinate in this clip's internal space to script space.
    #[inline]
    #[must_use]
    pub fn clip_to_script(&self, p: Vec2) -> Vec2 {
        let inv = 1.0 / self.coord_scale();
        Vec2::new(p.x * inv, p.y * inv)
    }

    /// Parses an ASS vector drawing payload (the interior of `\clip(...)` or `\iclip(...)`).
    #[must_use]
    #[allow(clippy::too_many_lines)]
    pub fn parse(payload: &str, inverted: bool) -> Self {
        let trimmed = payload.trim();
        let (scale, body) = if let Some((first, rest)) = trimmed.split_once(',') {
            if let Ok(sc) = first.trim().parse::<u32>() {
                (sc.max(1), rest.trim())
            } else {
                (1, trimmed)
            }
        } else {
            (1, trimmed)
        };

        let mut vertices = Vec::new();
        let mut tokens = body.split_whitespace().peekable();
        let mut cmd = 'm';

        while let Some(tok) = tokens.next() {
            if is_cmd_token(tok) {
                let c = tok.as_bytes()[0].to_ascii_lowercase() as char;
                if c == 'c' {
                    vertices.push(VectorVertex {
                        kind: VectorVertexKind::SplineClose,
                        pos: Vec2::new(0.0, 0.0),
                    });
                }
                cmd = c;
                continue;
            }
            let Some(x) = parse_finite_f64(tok) else {
                continue;
            };
            if tokens.peek().is_some_and(|&next| is_cmd_token(next)) {
                continue;
            }
            let Some(y_tok) = tokens.next() else {
                break;
            };
            let Some(y) = parse_finite_f64(y_tok) else {
                continue;
            };

            match cmd {
                'm' | 'n' => {
                    vertices.push(VectorVertex {
                        kind: VectorVertexKind::Move,
                        pos: Vec2::new(x, y),
                    });
                    cmd = 'l';
                }
                'l' => {
                    vertices.push(VectorVertex {
                        kind: VectorVertexKind::Line,
                        pos: Vec2::new(x, y),
                    });
                }
                'b' => {
                    let mut coords = [0.0f64; 4];
                    let mut ok = true;
                    for slot in &mut coords {
                        if tokens.peek().is_some_and(|&next| is_cmd_token(next)) {
                            ok = false;
                            break;
                        }
                        let Some(t) = tokens.next() else {
                            ok = false;
                            break;
                        };
                        let Some(v) = parse_finite_f64(t) else {
                            ok = false;
                            break;
                        };
                        *slot = v;
                    }
                    if !ok {
                        continue;
                    }
                    vertices.push(VectorVertex {
                        kind: VectorVertexKind::BezierCtrl1,
                        pos: Vec2::new(x, y),
                    });
                    vertices.push(VectorVertex {
                        kind: VectorVertexKind::BezierCtrl2,
                        pos: Vec2::new(coords[0], coords[1]),
                    });
                    vertices.push(VectorVertex {
                        kind: VectorVertexKind::BezierEnd,
                        pos: Vec2::new(coords[2], coords[3]),
                    });
                }
                's' => {
                    vertices.push(VectorVertex {
                        kind: VectorVertexKind::Spline,
                        pos: Vec2::new(x, y),
                    });
                }
                'p' => {
                    vertices.push(VectorVertex {
                        kind: VectorVertexKind::SplineExtend,
                        pos: Vec2::new(x, y),
                    });
                }
                _ => {}
            }
        }

        Self {
            inverted,
            scale,
            vertices,
            raw_original: Some(payload.to_owned()),
        }
    }

    /// Hit-tests `query` against all vertices within `radius_sq` (`radius * radius`).
    /// Zero allocations; 4-wide unrolled scan over contiguous `Vec<VectorVertex>`.
    #[inline]
    #[must_use]
    pub fn hit_test_vertex(&self, query: Vec2, radius: f64) -> Option<usize> {
        if !radius.is_finite() || radius < 0.0 || !query.x.is_finite() || !query.y.is_finite() {
            return None;
        }
        let mut best_d2 = radius * radius;
        let mut best_idx = None;
        let verts = self.vertices.as_slice();
        let len = verts.len();
        let mut i = 0usize;
        while i + 4 <= len {
            let d0 = verts[i].pos.dist_sq(query);
            let d1 = verts[i + 1].pos.dist_sq(query);
            let d2 = verts[i + 2].pos.dist_sq(query);
            let d3 = verts[i + 3].pos.dist_sq(query);
            if d0.min(d1).min(d2).min(d3) <= best_d2 {
                for (off, d) in [(0, d0), (1, d1), (2, d2), (3, d3)] {
                    let idx = i + off;
                    if d <= best_d2 && verts[idx].kind != VectorVertexKind::SplineClose {
                        best_d2 = d;
                        best_idx = Some(idx);
                    }
                }
            }
            i += 4;
        }
        while i < len {
            let d = verts[i].pos.dist_sq(query);
            if d <= best_d2 && verts[i].kind != VectorVertexKind::SplineClose {
                best_d2 = d;
                best_idx = Some(i);
            }
            i += 1;
        }
        best_idx
    }

    /// Moves vertex `index` to `new_pos` in O(1) with zero heap allocations.
    #[inline]
    pub fn drag_vertex(&mut self, index: usize, new_pos: Vec2) {
        self.drag_vertex_with_mods(index, new_pos, false);
    }

    /// Moves vertex `index` to `new_pos` in O(1) with zero heap allocations.
    ///
    /// When `mirror_tangent` is true and `index` is a cubic Bezier control handle
    /// (`BezierCtrl1` or `BezierCtrl2`), the paired opposite tangent handle sharing the same
    /// anchor is smoothly mirrored collinearly across the anchor (preserving the opposite
    /// handle's arm length). Pass `mirror_tangent = false` (e.g. `Alt` held) to break the tangent
    /// into a sharp corner.
    #[inline]
    pub fn drag_vertex_with_mods(&mut self, index: usize, new_pos: Vec2, mirror_tangent: bool) {
        if !new_pos.x.is_finite() || !new_pos.y.is_finite() {
            return;
        }
        let Some(kind) = self.vertices.get(index).map(|v| v.kind) else {
            return;
        };
        if kind == VectorVertexKind::SplineClose {
            return;
        }
        self.vertices[index].pos = new_pos;
        if mirror_tangent {
            self.mirror_opposite_bezier_handle(index, new_pos);
        }
        self.raw_original = None;
    }

    /// Invalidates any cached verbatim raw clip string after direct vertex mutations.
    #[inline]
    pub fn invalidate_raw_original(&mut self) {
        self.raw_original = None;
    }

    /// Returns `(anchor_idx, opposite_handle_idx)` if `index` is a cubic Bezier tangent handle
    /// (`BezierCtrl1` or `BezierCtrl2`) sharing a smooth anchor with a paired opposite handle.
    #[inline]
    #[must_use]
    pub fn paired_bezier_handle(&self, index: usize) -> Option<(usize, usize)> {
        let len = self.vertices.len();
        let kind = self.vertices.get(index)?.kind;
        match kind {
            VectorVertexKind::BezierCtrl1 if index >= 1 => {
                let a = index - 1;
                let a_kind = self.vertices[a].kind;
                if a_kind == VectorVertexKind::BezierEnd
                    && a >= 1
                    && self.vertices[a - 1].kind == VectorVertexKind::BezierCtrl2
                {
                    Some((a, a - 1))
                } else if a_kind == VectorVertexKind::Move {
                    let (_, ctrl2) = self.find_closed_contour_bezier_tail(a)?;
                    Some((a, ctrl2))
                } else {
                    None
                }
            }
            VectorVertexKind::BezierCtrl2 if index + 1 < len => {
                let a = index + 1;
                let a_kind = self.vertices[a].kind;
                if a_kind == VectorVertexKind::BezierEnd {
                    if a + 1 < len && self.vertices[a + 1].kind == VectorVertexKind::BezierCtrl1 {
                        Some((a, a + 1))
                    } else {
                        let ctrl1 = self.find_closed_contour_move_ctrl1(a)?;
                        Some((a, ctrl1))
                    }
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    #[inline]
    fn mirror_opposite_bezier_handle(&mut self, index: usize, new_pos: Vec2) {
        let Some((anchor_idx, opp_idx)) = self.paired_bezier_handle(index) else {
            return;
        };

        let anchor = self.vertices[anchor_idx].pos;
        let vx = new_pos.x - anchor.x;
        let vy = new_pos.y - anchor.y;
        let v_len = vx.hypot(vy);
        if v_len <= 1e-6 || !v_len.is_finite() {
            return;
        }
        let opp_pos = self.vertices[opp_idx].pos;
        let opp_len = (opp_pos.x - anchor.x).hypot(opp_pos.y - anchor.y);
        if opp_len <= 1e-6 || !opp_len.is_finite() {
            return;
        }
        let ux = vx / v_len;
        let uy = vy / v_len;
        let mirrored = Vec2::new(anchor.x - ux * opp_len, anchor.y - uy * opp_len);
        if mirrored.x.is_finite() && mirrored.y.is_finite() {
            self.vertices[opp_idx].pos = mirrored;
        }
    }

    fn find_closed_contour_bezier_tail(&self, move_idx: usize) -> Option<(usize, usize)> {
        let mpos = self.vertices.get(move_idx)?.pos;
        let mut end = move_idx + 1;
        while end < self.vertices.len() && self.vertices[end].kind != VectorVertexKind::Move {
            end += 1;
        }
        let ce = end.checked_sub(1)?;
        if ce >= move_idx + 3
            && self.vertices[ce].kind == VectorVertexKind::BezierEnd
            && self.vertices[ce - 1].kind == VectorVertexKind::BezierCtrl2
            && self.vertices[ce].pos.dist_sq(mpos) <= 1e-4
        {
            Some((ce, ce - 1))
        } else {
            None
        }
    }

    fn find_closed_contour_move_ctrl1(&self, end_idx: usize) -> Option<usize> {
        let epos = self.vertices.get(end_idx)?.pos;
        let is_contour_end = end_idx + 1 >= self.vertices.len()
            || self.vertices[end_idx + 1].kind == VectorVertexKind::Move;
        if !is_contour_end {
            return None;
        }
        let mut cs = end_idx;
        while cs > 0 && self.vertices[cs].kind != VectorVertexKind::Move {
            cs -= 1;
        }
        if self.vertices.get(cs)?.kind == VectorVertexKind::Move
            && self.vertices.get(cs + 1)?.kind == VectorVertexKind::BezierCtrl1
            && self.vertices[cs].pos.dist_sq(epos) <= 1e-4
        {
            Some(cs + 1)
        } else {
            None
        }
    }

    /// Appends a line vertex (or `Move` if path is empty).
    pub fn append_line(&mut self, pos: Vec2) {
        if !pos.x.is_finite() || !pos.y.is_finite() {
            return;
        }
        let kind = if self.vertices.is_empty()
            || self
                .vertices
                .last()
                .is_some_and(|v| v.kind == VectorVertexKind::SplineClose)
        {
            VectorVertexKind::Move
        } else {
            VectorVertexKind::Line
        };
        self.vertices.push(VectorVertex { kind, pos });
        self.raw_original = None;
    }

    /// Appends a cubic bezier segment from the previous vertex to `end_pos` with 1/3 & 2/3
    /// default control handles (matching Aegisub's Bicubic tool).
    pub fn append_bicubic(&mut self, end_pos: Vec2) {
        if !end_pos.x.is_finite() || !end_pos.y.is_finite() {
            return;
        }
        if self
            .vertices
            .last()
            .is_some_and(|v| v.kind == VectorVertexKind::SplineClose)
        {
            self.vertices.push(VectorVertex {
                kind: VectorVertexKind::Move,
                pos: end_pos,
            });
            self.raw_original = None;
            return;
        }
        let Some(prev) = self
            .vertices
            .iter()
            .rev()
            .find(|v| v.kind != VectorVertexKind::SplineClose)
            .map(|v| v.pos)
        else {
            self.vertices.push(VectorVertex {
                kind: VectorVertexKind::Move,
                pos: end_pos,
            });
            self.raw_original = None;
            return;
        };
        let c1 = lerp_vec2(prev, end_pos, 1.0 / 3.0);
        let c2 = lerp_vec2(prev, end_pos, 2.0 / 3.0);
        self.vertices.push(VectorVertex {
            kind: VectorVertexKind::BezierCtrl1,
            pos: c1,
        });
        self.vertices.push(VectorVertex {
            kind: VectorVertexKind::BezierCtrl2,
            pos: c2,
        });
        self.vertices.push(VectorVertex {
            kind: VectorVertexKind::BezierEnd,
            pos: end_pos,
        });
        self.raw_original = None;
    }

    /// Converts a `Line` vertex at `index` into a cubic bezier (`Ctrl1, Ctrl2, End`), or a
    /// `BezierEnd` at `index` back into a `Line` (removing its two preceding control points),
    /// or a `Spline` run into cubic beziers.
    pub fn convert_segment_at(&mut self, index: usize) -> bool {
        let Some(v) = self.vertices.get(index).copied() else {
            return false;
        };
        match v.kind {
            VectorVertexKind::Line if index > 0 => {
                if self.vertices[index - 1].kind == VectorVertexKind::SplineClose {
                    return false;
                }
                let prev = self.vertices[index - 1].pos;
                let end = v.pos;
                let c1 = lerp_vec2(prev, end, 1.0 / 3.0);
                let c2 = lerp_vec2(prev, end, 2.0 / 3.0);
                self.vertices[index].kind = VectorVertexKind::BezierEnd;
                self.vertices.insert(
                    index,
                    VectorVertex {
                        kind: VectorVertexKind::BezierCtrl2,
                        pos: c2,
                    },
                );
                self.vertices.insert(
                    index,
                    VectorVertex {
                        kind: VectorVertexKind::BezierCtrl1,
                        pos: c1,
                    },
                );
                self.raw_original = None;
                true
            }
            VectorVertexKind::BezierEnd if index >= 2 => {
                if self.vertices[index - 1].kind == VectorVertexKind::BezierCtrl2
                    && self.vertices[index - 2].kind == VectorVertexKind::BezierCtrl1
                {
                    self.vertices[index].kind = VectorVertexKind::Line;
                    self.vertices.drain(index - 2..index);
                    self.raw_original = None;
                    return true;
                }
                false
            }
            VectorVertexKind::Spline | VectorVertexKind::SplineExtend => {
                self.convert_spline_to_bezier_at(index)
            }
            _ => false,
        }
    }

    /// Converts a cubic Bezier segment (`b c1 c2 end`, whose endpoint is at `index`) into an
    /// equivalent uniform cubic B-spline segment (`s s1 s2 s3` starting from `Move`/`prev` = `s0`),
    /// matching Aegisub `src/visual_tool_vector_clip.cpp` / `src/spline.cpp`.
    ///
    /// Uses the exact inverse of the uniform cubic B-spline basis matrix:
    /// - `S0 = 6*B0 - 7*B1 + 2*B2`
    /// - `S1 = 2*B1 - B2`
    /// - `S2 = -B1 + 2*B2`
    /// - `S3 = 2*B1 - 7*B2 + 6*B3`
    pub fn convert_bezier_to_spline_at(&mut self, index: usize) -> bool {
        if index < 3 || index >= self.vertices.len() {
            return false;
        }
        if self.vertices[index].kind != VectorVertexKind::BezierEnd
            || self.vertices[index - 1].kind != VectorVertexKind::BezierCtrl2
            || self.vertices[index - 2].kind != VectorVertexKind::BezierCtrl1
            || self.vertices[index - 3].kind == VectorVertexKind::SplineClose
        {
            return false;
        }
        let b0 = self.vertices[index - 3].pos;
        let b1 = self.vertices[index - 2].pos;
        let b2 = self.vertices[index - 1].pos;
        let b3 = self.vertices[index].pos;

        let s0 = Vec2::new(
            6.0 * b0.x - 7.0 * b1.x + 2.0 * b2.x,
            6.0 * b0.y - 7.0 * b1.y + 2.0 * b2.y,
        );
        let s1 = Vec2::new(2.0 * b1.x - b2.x, 2.0 * b1.y - b2.y);
        let s2 = Vec2::new(-b1.x + 2.0 * b2.x, -b1.y + 2.0 * b2.y);
        let s3 = Vec2::new(
            2.0 * b1.x - 7.0 * b2.x + 6.0 * b3.x,
            2.0 * b1.y - 7.0 * b2.y + 6.0 * b3.y,
        );

        let prev_is_move = self.vertices[index - 3].kind == VectorVertexKind::Move;
        self.vertices[index - 2] = VectorVertex {
            kind: VectorVertexKind::Spline,
            pos: s1,
        };
        self.vertices[index - 1] = VectorVertex {
            kind: VectorVertexKind::Spline,
            pos: s2,
        };
        self.vertices[index] = VectorVertex {
            kind: VectorVertexKind::Spline,
            pos: s3,
        };
        if prev_is_move {
            self.vertices[index - 3].pos = s0;
        } else {
            // Preserve the preceding segment's endpoint by starting a new Move at `s0`.
            self.vertices.insert(
                index - 2,
                VectorVertex {
                    kind: VectorVertexKind::Move,
                    pos: s0,
                },
            );
        }
        self.raw_original = None;
        true
    }

    /// Converts a uniform cubic B-spline run (`s s1 s2 s3 ...` following `s0`) into equivalent
    /// cubic Bezier segments (`b b1 b2 b3` starting at `b0`), matching Aegisub `src/spline.cpp`.
    ///
    /// For each consecutive 4-control-point window `(s0, s1, s2, s3)` in the spline run:
    /// - `B0 = (S0 + 4*S1 + S2) / 6`
    /// - `B1 = (2*S1 + S2) / 3`
    /// - `B2 = (S1 + 2*S2) / 3`
    /// - `B3 = (S1 + 4*S2 + S3) / 6`
    pub fn convert_spline_to_bezier_at(&mut self, index: usize) -> bool {
        if index >= self.vertices.len()
            || !matches!(
                self.vertices[index].kind,
                VectorVertexKind::Spline | VectorVertexKind::SplineExtend
            )
        {
            return false;
        }
        let mut run_start = index;
        while run_start > 0
            && matches!(
                self.vertices[run_start - 1].kind,
                VectorVertexKind::Spline | VectorVertexKind::SplineExtend
            )
        {
            run_start -= 1;
        }
        if run_start == 0 || self.vertices[run_start - 1].kind == VectorVertexKind::SplineClose {
            return false;
        }
        let mut run_end = run_start;
        while run_end < self.vertices.len()
            && matches!(
                self.vertices[run_end].kind,
                VectorVertexKind::Spline | VectorVertexKind::SplineExtend
            )
        {
            run_end += 1;
        }
        let spline_count = run_end - run_start;
        if spline_count < 3 {
            return false;
        }
        let closed = self
            .vertices
            .get(run_end)
            .is_some_and(|v| v.kind == VectorVertexKind::SplineClose);
        let span_cap = if closed {
            1 + spline_count
        } else {
            spline_count - 2
        };
        let mut first_b0 = None;
        let mut replacement = Vec::with_capacity(span_cap * 3);
        visit_bspline_spans(
            &self.vertices,
            run_start - 1,
            run_start,
            run_end,
            closed,
            |span| {
                if first_b0.is_none() {
                    first_b0 = Some(span.bezier[0]);
                }
                replacement.push(VectorVertex {
                    kind: VectorVertexKind::BezierCtrl1,
                    pos: span.bezier[1],
                });
                replacement.push(VectorVertex {
                    kind: VectorVertexKind::BezierCtrl2,
                    pos: span.bezier[2],
                });
                replacement.push(VectorVertex {
                    kind: VectorVertexKind::BezierEnd,
                    pos: span.bezier[3],
                });
            },
        );
        let Some(b0) = first_b0 else {
            return false;
        };
        let splice_end = if closed { run_end + 1 } else { run_end };

        if self.vertices[run_start - 1].kind == VectorVertexKind::Move {
            self.vertices[run_start - 1].pos = b0;
        }
        self.vertices.splice(run_start..splice_end, replacement);
        self.raw_original = None;
        true
    }

    /// Inserts a new vertex on the nearest segment to `pos` (splitting a cubic Bezier or
    /// extending a uniform cubic B-spline `s`/`p`/`c` run when a spline span is closest).
    #[allow(clippy::too_many_lines)]
    pub fn insert_on_nearest_segment(&mut self, pos: Vec2) -> Option<usize> {
        #[derive(Clone, Copy)]
        enum InsertKind {
            Line,
            BezierSplit { t: f64 },
            Spline { run_start: usize },
        }

        if !pos.x.is_finite() || !pos.y.is_finite() {
            return None;
        }
        if self.vertices.len() < 2 {
            self.append_line(pos);
            return Some(self.vertices.len() - 1);
        }
        let mut best_i = None;
        let mut best_d2 = f64::INFINITY;
        let mut best_kind = InsertKind::Line;
        let mut contour_start: Option<usize> =
            (self.vertices[0].kind == VectorVertexKind::Move).then_some(0);
        let mut last_contour_end: Option<usize> = contour_start;
        let mut contour_closed_by_spline = false;

        let mut i = 1usize;
        while i < self.vertices.len() {
            let kind = self.vertices[i].kind;
            match kind {
                VectorVertexKind::Move => {
                    if !contour_closed_by_spline
                        && let (Some(cs), Some(ce)) = (contour_start, last_contour_end)
                        && ce > cs
                    {
                        let d2 = point_to_segment_dist_sq(
                            pos,
                            self.vertices[ce].pos,
                            self.vertices[cs].pos,
                        );
                        if d2 < best_d2 {
                            best_d2 = d2;
                            best_i = Some(ce + 1);
                            best_kind = InsertKind::Line;
                        }
                    }
                    contour_start = Some(i);
                    last_contour_end = Some(i);
                    contour_closed_by_spline = false;
                    i += 1;
                }
                VectorVertexKind::Spline | VectorVertexKind::SplineExtend => {
                    let run_start = i;
                    let anchor_idx = (self.vertices[i - 1].kind != VectorVertexKind::SplineClose)
                        .then_some(i - 1);
                    let mut run_end = i + 1;
                    while run_end < self.vertices.len()
                        && matches!(
                            self.vertices[run_end].kind,
                            VectorVertexKind::Spline | VectorVertexKind::SplineExtend
                        )
                    {
                        run_end += 1;
                    }
                    let closed = self
                        .vertices
                        .get(run_end)
                        .is_some_and(|v| v.kind == VectorVertexKind::SplineClose);
                    if let Some(anc) = anchor_idx {
                        let tail_len = run_end - run_start;
                        let total = 1 + tail_len;
                        if total >= 4 {
                            let mut first_b0 = None;
                            let mut last_b3 = None;
                            visit_bspline_spans(
                                &self.vertices,
                                anc,
                                run_start,
                                run_end,
                                closed,
                                |span| {
                                    if first_b0.is_none() {
                                        first_b0 = Some(span.bezier[0]);
                                    }
                                    last_b3 = Some(span.bezier[3]);
                                    let (d2, _t) = nearest_on_cubic_bezier(
                                        pos,
                                        span.bezier[0],
                                        span.bezier[1],
                                        span.bezier[2],
                                        span.bezier[3],
                                    );
                                    if d2 < best_d2 {
                                        best_d2 = d2;
                                        best_i = Some(span.insert_idx);
                                        best_kind = InsertKind::Spline { run_start };
                                    }
                                },
                            );
                            if !closed {
                                if let Some(b0) = first_b0 {
                                    let d2 =
                                        point_to_segment_dist_sq(pos, self.vertices[anc].pos, b0);
                                    if d2 < best_d2 {
                                        best_d2 = d2;
                                        best_i = Some(run_start);
                                        best_kind = InsertKind::Spline { run_start };
                                    }
                                }
                                if let Some(b3) = last_b3 {
                                    let d2 = point_to_segment_dist_sq(
                                        pos,
                                        b3,
                                        self.vertices[run_end - 1].pos,
                                    );
                                    if d2 < best_d2 {
                                        best_d2 = d2;
                                        best_i = Some(run_end);
                                        best_kind = InsertKind::Spline { run_start };
                                    }
                                }
                            }
                        } else {
                            // Fewer than 3 spline control points after anchor: fall back to polyline.
                            for k in run_start..run_end {
                                let d2 = point_to_segment_dist_sq(
                                    pos,
                                    self.vertices[k - 1].pos,
                                    self.vertices[k].pos,
                                );
                                if d2 < best_d2 {
                                    best_d2 = d2;
                                    best_i = Some(k);
                                    best_kind = InsertKind::Spline { run_start };
                                }
                            }
                        }
                    }
                    last_contour_end = Some(run_end - 1);
                    if closed {
                        contour_closed_by_spline = true;
                        i = run_end + 1;
                    } else {
                        contour_closed_by_spline = false;
                        i = run_end;
                    }
                }
                VectorVertexKind::SplineClose => {
                    contour_closed_by_spline = true;
                    i += 1;
                }
                VectorVertexKind::BezierEnd
                    if i >= 3
                        && self.vertices[i - 1].kind == VectorVertexKind::BezierCtrl2
                        && self.vertices[i - 2].kind == VectorVertexKind::BezierCtrl1
                        && self.vertices[i - 3].kind != VectorVertexKind::SplineClose =>
                {
                    let (d2, t) = nearest_on_cubic_bezier(
                        pos,
                        self.vertices[i - 3].pos,
                        self.vertices[i - 2].pos,
                        self.vertices[i - 1].pos,
                        self.vertices[i].pos,
                    );
                    if d2 < best_d2 {
                        best_d2 = d2;
                        best_i = Some(i);
                        best_kind = InsertKind::BezierSplit { t };
                    }
                    last_contour_end = Some(i);
                    contour_closed_by_spline = false;
                    i += 1;
                }
                VectorVertexKind::BezierCtrl1
                | VectorVertexKind::BezierCtrl2
                | VectorVertexKind::BezierEnd => {
                    last_contour_end = Some(i);
                    contour_closed_by_spline = false;
                    i += 1;
                }
                VectorVertexKind::Line => {
                    if self.vertices[i - 1].kind != VectorVertexKind::SplineClose {
                        let a = self.vertices[i - 1].pos;
                        let b = self.vertices[i].pos;
                        let d2 = point_to_segment_dist_sq(pos, a, b);
                        if d2 < best_d2 {
                            best_d2 = d2;
                            best_i = Some(i);
                            best_kind = InsertKind::Line;
                        }
                    }
                    last_contour_end = Some(i);
                    contour_closed_by_spline = false;
                    i += 1;
                }
            }
        }

        // Check final contour's closing segment (omitted when closed smoothly by `SplineClose`).
        if !contour_closed_by_spline
            && let (Some(cs), Some(ce)) = (contour_start, last_contour_end)
            && ce > cs
        {
            let d2 = point_to_segment_dist_sq(pos, self.vertices[ce].pos, self.vertices[cs].pos);
            if d2 < best_d2 {
                best_i = Some(ce + 1);
                best_kind = InsertKind::Line;
            }
        }

        if let Some(idx) = best_i {
            match best_kind {
                InsertKind::BezierSplit { t }
                    if self.vertices.get(idx).map(|v| v.kind)
                        == Some(VectorVertexKind::BezierEnd)
                        && idx >= 3
                        && self.vertices[idx - 1].kind == VectorVertexKind::BezierCtrl2
                        && self.vertices[idx - 2].kind == VectorVertexKind::BezierCtrl1 =>
                {
                    let p0 = self.vertices[idx - 3].pos;
                    let p1 = self.vertices[idx - 2].pos;
                    let p2 = self.vertices[idx - 1].pos;
                    let p3 = self.vertices[idx].pos;
                    let (q1, q2, m, r1, r2) = split_cubic_bezier(p0, p1, p2, p3, t);
                    self.vertices[idx - 2].pos = q1;
                    self.vertices[idx - 1].pos = q2;
                    self.vertices.splice(
                        idx..idx,
                        [
                            VectorVertex {
                                kind: VectorVertexKind::BezierEnd,
                                pos: m,
                            },
                            VectorVertex {
                                kind: VectorVertexKind::BezierCtrl1,
                                pos: r1,
                            },
                            VectorVertex {
                                kind: VectorVertexKind::BezierCtrl2,
                                pos: r2,
                            },
                        ],
                    );
                    self.raw_original = None;
                    return Some(idx);
                }
                InsertKind::Spline { run_start } => {
                    // ASS requires >= 3 `s` points before `p`; keep first 3 vertices in the run as
                    // `Spline` and insert `SplineExtend` from index `run_start + 3` onward (or after
                    // any existing `SplineExtend`), normalizing trailing `Spline` vertices to `p` so
                    // serialization emits valid `s ... p ...`.
                    let has_preceding_extend = idx > run_start
                        && self.vertices[idx - 1].kind == VectorVertexKind::SplineExtend;
                    let ins_kind = if idx >= run_start + 3 || has_preceding_extend {
                        VectorVertexKind::SplineExtend
                    } else {
                        VectorVertexKind::Spline
                    };
                    self.vertices.insert(
                        idx,
                        VectorVertex {
                            kind: ins_kind,
                            pos,
                        },
                    );
                    if ins_kind == VectorVertexKind::SplineExtend {
                        let mut k = idx + 1;
                        while k < self.vertices.len()
                            && matches!(
                                self.vertices[k].kind,
                                VectorVertexKind::Spline | VectorVertexKind::SplineExtend
                            )
                        {
                            self.vertices[k].kind = VectorVertexKind::SplineExtend;
                            k += 1;
                        }
                    }
                    self.raw_original = None;
                }
                InsertKind::Line | InsertKind::BezierSplit { .. } => {
                    if idx < self.vertices.len()
                        && matches!(
                            self.vertices[idx].kind,
                            VectorVertexKind::BezierCtrl2 | VectorVertexKind::BezierEnd
                        )
                    {
                        return None;
                    }
                    self.vertices.insert(
                        idx,
                        VectorVertex {
                            kind: VectorVertexKind::Line,
                            pos,
                        },
                    );
                    self.raw_original = None;
                }
            }
        }
        best_i
    }

    /// Removes the vertex at `index` (and its bezier control handles if `BezierEnd`).
    pub fn remove_vertex(&mut self, index: usize) -> bool {
        let Some(v) = self.vertices.get(index).copied() else {
            return false;
        };
        match v.kind {
            VectorVertexKind::BezierEnd
                if index >= 2
                    && self.vertices[index - 1].kind == VectorVertexKind::BezierCtrl2
                    && self.vertices[index - 2].kind == VectorVertexKind::BezierCtrl1 =>
            {
                self.vertices.drain(index - 2..=index);
                self.raw_original = None;
                true
            }
            VectorVertexKind::BezierCtrl1 | VectorVertexKind::BezierCtrl2 => false,
            _ => {
                let was_move = v.kind == VectorVertexKind::Move;
                self.vertices.remove(index);
                // If removal orphaned a following Bezier triplet (`Ctrl1, Ctrl2, End`), collapse
                // the control handles so `BezierEnd` becomes a valid `Move`/`Line` anchor.
                if self.vertices.get(index).map(|v| v.kind) == Some(VectorVertexKind::BezierCtrl1)
                    && self.vertices.get(index + 1).map(|v| v.kind)
                        == Some(VectorVertexKind::BezierCtrl2)
                    && self.vertices.get(index + 2).map(|v| v.kind)
                        == Some(VectorVertexKind::BezierEnd)
                {
                    self.vertices[index + 2].kind = VectorVertexKind::Line;
                    self.vertices.drain(index..index + 2);
                }
                if was_move
                    && let Some(next) = self.vertices.get_mut(index)
                    && !matches!(
                        next.kind,
                        VectorVertexKind::Move | VectorVertexKind::SplineClose
                    )
                {
                    next.kind = VectorVertexKind::Move;
                }
                if index == 0
                    && let Some(first) = self.vertices.first_mut()
                    && first.kind == VectorVertexKind::SplineClose
                {
                    self.vertices.remove(0);
                }
                self.normalize_spline_runs_near(index);
                self.raw_original = None;
                true
            }
        }
    }

    fn normalize_spline_runs_near(&mut self, index: usize) {
        let probe = [index.saturating_sub(1), index, index + 1]
            .into_iter()
            .find(|&p| {
                p < self.vertices.len()
                    && matches!(
                        self.vertices[p].kind,
                        VectorVertexKind::Spline | VectorVertexKind::SplineExtend
                    )
            });
        let Some(pos) = probe else {
            return;
        };
        let mut run_start = pos;
        while run_start > 0
            && matches!(
                self.vertices[run_start - 1].kind,
                VectorVertexKind::Spline | VectorVertexKind::SplineExtend
            )
        {
            run_start -= 1;
        }
        let mut run_end = pos + 1;
        while run_end < self.vertices.len()
            && matches!(
                self.vertices[run_end].kind,
                VectorVertexKind::Spline | VectorVertexKind::SplineExtend
            )
        {
            run_end += 1;
        }
        let has_anchor =
            run_start > 0 && self.vertices[run_start - 1].kind != VectorVertexKind::SplineClose;
        if !has_anchor || run_end - run_start < 3 {
            for (k, v) in self
                .vertices
                .iter_mut()
                .enumerate()
                .take(run_end)
                .skip(run_start)
            {
                v.kind = if k == 0 && !has_anchor {
                    VectorVertexKind::Move
                } else {
                    VectorVertexKind::Line
                };
            }
            if self
                .vertices
                .get(run_end)
                .is_some_and(|v| v.kind == VectorVertexKind::SplineClose)
            {
                self.vertices.remove(run_end);
            }
        } else {
            for v in self.vertices.iter_mut().skip(run_start).take(3) {
                v.kind = VectorVertexKind::Spline;
            }
        }
    }

    /// Appends a freehand polyline stroke, optionally simplifying with Ramer-Douglas-Peucker
    /// (`tolerance_px > 0.0`) and converting to smooth cubic beziers when `smooth == true`.
    pub fn append_freehand(&mut self, stroke: &[Vec2], tolerance_px: f64, smooth: bool) {
        let finite: Vec<Vec2> = stroke
            .iter()
            .copied()
            .filter(|p| p.x.is_finite() && p.y.is_finite())
            .collect();
        if finite.is_empty() {
            return;
        }
        let simplified = if tolerance_px.is_finite() && tolerance_px > 0.0 && finite.len() > 2 {
            rdp_simplify(&finite, tolerance_px)
        } else {
            finite
        };
        if simplified.is_empty() {
            return;
        }
        self.raw_original = None;
        self.vertices.push(VectorVertex {
            kind: VectorVertexKind::Move,
            pos: simplified[0],
        });
        if !smooth || simplified.len() < 3 {
            for &pt in &simplified[1..] {
                self.vertices.push(VectorVertex {
                    kind: VectorVertexKind::Line,
                    pos: pt,
                });
            }
            return;
        }
        // Catmull-Rom to cubic Bezier conversion for smooth freehand curves.
        for i in 0..simplified.len() - 1 {
            let p0 = simplified[i.saturating_sub(1)];
            let p1 = simplified[i];
            let p2 = simplified[i + 1];
            let p3 = simplified[(i + 2).min(simplified.len() - 1)];
            let c1 = Vec2::new(p1.x + (p2.x - p0.x) / 6.0, p1.y + (p2.y - p0.y) / 6.0);
            let c2 = Vec2::new(p2.x - (p3.x - p1.x) / 6.0, p2.y - (p3.y - p1.y) / 6.0);
            self.vertices.push(VectorVertex {
                kind: VectorVertexKind::BezierCtrl1,
                pos: c1,
            });
            self.vertices.push(VectorVertex {
                kind: VectorVertexKind::BezierCtrl2,
                pos: c2,
            });
            self.vertices.push(VectorVertex {
                kind: VectorVertexKind::BezierEnd,
                pos: p2,
            });
        }
    }

    /// Formats the vector clip tag payload into `out` (reusing `out`'s allocation).
    #[allow(clippy::too_many_lines)]
    pub fn write_tag_into(&self, out: &mut String) {
        out.clear();
        out.push_str(if self.inverted { r"\iclip(" } else { r"\clip(" });
        if let Some(ref raw) = self.raw_original {
            out.push_str(raw);
            out.push(')');
            return;
        }
        out.reserve(self.vertices.len().saturating_mul(12).saturating_add(16));

        let mut buf = [0u8; 256];
        let mut blen = 0usize;

        if self.scale > 1 {
            blen = push_u32_buf(&mut buf, blen, self.scale);
            buf[blen] = b',';
            blen += 1;
        }

        let mut last_cmd = '\0';
        let verts = self.vertices.as_slice();
        let len = verts.len();
        let mut i = 0usize;
        while i < len {
            // Worst-case single iteration is a cubic Bezier with 6 `i32::MIN` coords:
            // `" b"` (2) + 6 * `" -2147483648"` (72) + trailing `')'` (1) = 75 bytes <= 80.
            if blen > 176 {
                flush_buf(out, &buf[..blen]);
                blen = 0;
            }
            let v = verts[i];
            match v.kind {
                VectorVertexKind::Move => {
                    if last_cmd != '\0' {
                        buf[blen] = b' ';
                        blen += 1;
                    }
                    buf[blen] = b'm';
                    blen += 1;
                    blen = push_space_xy_buf(&mut buf, blen, v.pos);
                    last_cmd = 'm';
                    i += 1;
                }
                VectorVertexKind::Line => {
                    if last_cmd != 'l' {
                        if last_cmd != '\0' {
                            buf[blen] = b' ';
                            blen += 1;
                        }
                        buf[blen] = b'l';
                        blen += 1;
                        last_cmd = 'l';
                    }
                    blen = push_space_xy_buf(&mut buf, blen, v.pos);
                    i += 1;
                }
                VectorVertexKind::BezierCtrl1
                    if i + 2 < len
                        && verts[i + 1].kind == VectorVertexKind::BezierCtrl2
                        && verts[i + 2].kind == VectorVertexKind::BezierEnd =>
                {
                    let c2 = verts[i + 1].pos;
                    let end = verts[i + 2].pos;
                    if last_cmd != 'b' {
                        if last_cmd != '\0' {
                            buf[blen] = b' ';
                            blen += 1;
                        }
                        buf[blen] = b'b';
                        blen += 1;
                        last_cmd = 'b';
                    }
                    blen = push_space_xy_buf(&mut buf, blen, v.pos);
                    blen = push_space_xy_buf(&mut buf, blen, c2);
                    blen = push_space_xy_buf(&mut buf, blen, end);
                    i += 3;
                }
                VectorVertexKind::Spline => {
                    if last_cmd != 's' {
                        if last_cmd != '\0' {
                            buf[blen] = b' ';
                            blen += 1;
                        }
                        buf[blen] = b's';
                        blen += 1;
                        last_cmd = 's';
                    }
                    blen = push_space_xy_buf(&mut buf, blen, v.pos);
                    i += 1;
                }
                VectorVertexKind::SplineExtend => {
                    if last_cmd != 'p' {
                        if last_cmd != '\0' {
                            buf[blen] = b' ';
                            blen += 1;
                        }
                        buf[blen] = b'p';
                        blen += 1;
                        last_cmd = 'p';
                    }
                    blen = push_space_xy_buf(&mut buf, blen, v.pos);
                    i += 1;
                }
                VectorVertexKind::SplineClose => {
                    if last_cmd != '\0' {
                        buf[blen] = b' ';
                        blen += 1;
                    }
                    buf[blen] = b'c';
                    blen += 1;
                    last_cmd = 'c';
                    i += 1;
                }
                _ => {
                    i += 1;
                }
            }
        }
        buf[blen] = b')';
        blen += 1;
        flush_buf(out, &buf[..blen]);
    }
}

#[inline]
fn flush_buf(out: &mut String, bytes: &[u8]) {
    if let Ok(s) = std::str::from_utf8(bytes) {
        out.push_str(s);
    }
}

const DIGIT_PAIRS: &[u8; 200] = b"\
0001020304050607080910111213141516171819\
2021222324252627282930313233343536373839\
4041424344454647484950515253545556575859\
6061626364656667686970717273747576777879\
8081828384858687888990919293949596979899";

#[inline]
#[allow(clippy::cast_possible_truncation)]
fn push_u32_buf(buf: &mut [u8; 256], blen: usize, mut n: u32) -> usize {
    if n < 10 {
        buf[blen] = b'0' + (n as u8);
        return blen + 1;
    }
    if n < 100 {
        let idx = (n as usize) * 2;
        buf[blen] = DIGIT_PAIRS[idx];
        buf[blen + 1] = DIGIT_PAIRS[idx + 1];
        return blen + 2;
    }
    if n < 10_000 {
        let hi = (n / 100) as usize;
        let lo = (n % 100) as usize;
        if hi >= 10 {
            let hidx = hi * 2;
            let lidx = lo * 2;
            buf[blen] = DIGIT_PAIRS[hidx];
            buf[blen + 1] = DIGIT_PAIRS[hidx + 1];
            buf[blen + 2] = DIGIT_PAIRS[lidx];
            buf[blen + 3] = DIGIT_PAIRS[lidx + 1];
            return blen + 4;
        }
        let lidx = lo * 2;
        buf[blen] = b'0' + (hi as u8);
        buf[blen + 1] = DIGIT_PAIRS[lidx];
        buf[blen + 2] = DIGIT_PAIRS[lidx + 1];
        return blen + 3;
    }
    let mut tmp = [0u8; 10];
    let mut pos = tmp.len();
    while n >= 100 {
        let idx = ((n % 100) as usize) * 2;
        n /= 100;
        pos -= 2;
        tmp[pos] = DIGIT_PAIRS[idx];
        tmp[pos + 1] = DIGIT_PAIRS[idx + 1];
    }
    if n >= 10 {
        let idx = (n as usize) * 2;
        pos -= 2;
        tmp[pos] = DIGIT_PAIRS[idx];
        tmp[pos + 1] = DIGIT_PAIRS[idx + 1];
    } else {
        pos -= 1;
        tmp[pos] = b'0' + (n as u8);
    }
    let count = tmp.len() - pos;
    buf[blen..blen + count].copy_from_slice(&tmp[pos..]);
    blen + count
}

#[inline]
fn push_space_xy_buf(buf: &mut [u8; 256], blen: usize, pos: Vec2) -> usize {
    let blen = push_space_i32_buf(buf, blen, round_i32(pos.x));
    push_space_i32_buf(buf, blen, round_i32(pos.y))
}

#[inline]
fn push_space_i32_buf(buf: &mut [u8; 256], mut blen: usize, n: i32) -> usize {
    buf[blen] = b' ';
    blen += 1;
    if n < 0 {
        buf[blen] = b'-';
        blen += 1;
    }
    push_u32_buf(buf, blen, n.unsigned_abs())
}

#[inline]
#[allow(clippy::cast_possible_truncation)]
fn round_i32(v: f64) -> i32 {
    if (-1_000_000.0..=1_000_000.0).contains(&v) {
        // Exact round-half-away-from-zero without CRT/libm `round()` call;
        // `v - f64::from(t)` is rounding-error-free by Sterbenz's lemma for |v| <= 1e6.
        let t = v as i32;
        let frac = v - f64::from(t);
        return t + i32::from(frac >= 0.5) - i32::from(frac <= -0.5);
    }
    round_i32_edge(v)
}

#[cold]
#[inline(never)]
fn round_i32_edge(v: f64) -> i32 {
    if !v.is_finite() {
        0
    } else if v < 0.0 {
        -1_000_000
    } else {
        1_000_000
    }
}

#[inline]
fn lerp_vec2(a: Vec2, b: Vec2, t: f64) -> Vec2 {
    Vec2::new(a.x + (b.x - a.x) * t, a.y + (b.y - a.y) * t)
}

/// Converts a 4-control-point uniform cubic B-spline window `(s0, s1, s2, s3)` to cubic Bezier
/// `[b0, b1, b2, b3]`, matching Aegisub `src/spline.cpp` and `libass`.
#[inline]
#[must_use]
pub const fn uniform_bspline_to_bezier(s0: Vec2, s1: Vec2, s2: Vec2, s3: Vec2) -> [Vec2; 4] {
    let b0 = Vec2::new(
        (s0.x + 4.0 * s1.x + s2.x) / 6.0,
        (s0.y + 4.0 * s1.y + s2.y) / 6.0,
    );
    let b1 = Vec2::new((2.0 * s1.x + s2.x) / 3.0, (2.0 * s1.y + s2.y) / 3.0);
    let b2 = Vec2::new((s1.x + 2.0 * s2.x) / 3.0, (s1.y + 2.0 * s2.y) / 3.0);
    let b3 = Vec2::new(
        (s1.x + 4.0 * s2.x + s3.x) / 6.0,
        (s1.y + 4.0 * s2.y + s3.y) / 6.0,
    );
    [b0, b1, b2, b3]
}

/// Evaluated uniform cubic B-spline span as a cubic Bezier segment plus its split index.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BsplineSpan {
    /// Cubic Bezier control points `[b0, b1, b2, b3]`.
    pub bezier: [Vec2; 4],
    /// Index in `VectorClipPath::vertices` at which a point split on this span should be inserted.
    pub insert_idx: usize,
}

/// Evaluates all cubic Bezier spans of an ASS B-spline run (`s ... p ... c`) anchored at
/// `anchor_idx` followed by contiguous `Spline` / `SplineExtend` vertices `run_start..run_end`.
///
/// Zero heap allocations. When `closed` is `true` (`SplineClose` follows `run_end`), wraps
/// cyclically across all `N` points matching `libass`; otherwise emits the `N - 3` open spans.
pub fn visit_bspline_spans(
    verts: &[VectorVertex],
    anchor_idx: usize,
    run_start: usize,
    run_end: usize,
    closed: bool,
    mut f: impl FnMut(BsplineSpan),
) {
    let tail_len = run_end.saturating_sub(run_start);
    let total = 1 + tail_len;
    if total < 4 || anchor_idx >= verts.len() || run_end > verts.len() {
        return;
    }
    let pt = |k: usize| -> Vec2 {
        let idx = k % total;
        if idx == 0 {
            verts[anchor_idx].pos
        } else {
            verts[run_start + idx - 1].pos
        }
    };
    let span_count = if closed { total } else { total - 3 };
    for w in 0..span_count {
        let bezier = uniform_bspline_to_bezier(pt(w), pt(w + 1), pt(w + 2), pt(w + 3));
        let next_ctrl = (w + 2) % total;
        let insert_idx = if next_ctrl == 0 {
            run_end
        } else {
            run_start + next_ctrl - 1
        };
        f(BsplineSpan { bezier, insert_idx });
    }
}

fn split_cubic_bezier(
    p0: Vec2,
    p1: Vec2,
    p2: Vec2,
    p3: Vec2,
    t: f64,
) -> (Vec2, Vec2, Vec2, Vec2, Vec2) {
    let q1 = lerp_vec2(p0, p1, t);
    let p12 = lerp_vec2(p1, p2, t);
    let r2 = lerp_vec2(p2, p3, t);
    let q2 = lerp_vec2(q1, p12, t);
    let r1 = lerp_vec2(p12, r2, t);
    let m = lerp_vec2(q2, r1, t);
    (q1, q2, m, r1, r2)
}

fn nearest_on_cubic_bezier(p: Vec2, p0: Vec2, p1: Vec2, p2: Vec2, p3: Vec2) -> (f64, f64) {
    const STEPS: usize = 16;
    const PHI_INV: f64 = 0.618_033_988_749_894_9;
    let mut best_d2 = f64::INFINITY;
    let mut best_t = 0.5;
    for s in 0..=STEPS {
        let t = (s as f64) / (STEPS as f64);
        let (_, _, pt, _, _) = split_cubic_bezier(p0, p1, p2, p3, t);
        let d2 = p.dist_sq(pt);
        if d2 < best_d2 {
            best_d2 = d2;
            best_t = t;
        }
    }
    // Refine locally with golden-section search in [best_t - 1/STEPS, best_t + 1/STEPS].
    let step = 1.0 / (STEPS as f64);
    let mut lo = (best_t - step).max(0.0);
    let mut hi = (best_t + step).min(1.0);
    let mut x1 = hi - PHI_INV * (hi - lo);
    let mut x2 = lo + PHI_INV * (hi - lo);
    let mut f1 = p.dist_sq(split_cubic_bezier(p0, p1, p2, p3, x1).2);
    let mut f2 = p.dist_sq(split_cubic_bezier(p0, p1, p2, p3, x2).2);
    for _ in 0..8 {
        if f1 < f2 {
            hi = x2;
            x2 = x1;
            f2 = f1;
            x1 = hi - PHI_INV * (hi - lo);
            f1 = p.dist_sq(split_cubic_bezier(p0, p1, p2, p3, x1).2);
        } else {
            lo = x1;
            x1 = x2;
            f1 = f2;
            x2 = lo + PHI_INV * (hi - lo);
            f2 = p.dist_sq(split_cubic_bezier(p0, p1, p2, p3, x2).2);
        }
    }
    let refined_t = f64::midpoint(lo, hi);
    let refined_d2 = p.dist_sq(split_cubic_bezier(p0, p1, p2, p3, refined_t).2);
    if refined_d2 < best_d2 {
        (refined_d2, refined_t)
    } else {
        (best_d2, best_t)
    }
}

fn point_to_segment_dist_sq(p: Vec2, a: Vec2, b: Vec2) -> f64 {
    let abx = b.x - a.x;
    let aby = b.y - a.y;
    let len2 = abx * abx + aby * aby;
    if len2 < 1e-12 {
        return p.dist_sq(a);
    }
    let t = (((p.x - a.x) * abx + (p.y - a.y) * aby) / len2).clamp(0.0, 1.0);
    p.dist_sq(Vec2::new(a.x + t * abx, a.y + t * aby))
}

fn rdp_simplify(pts: &[Vec2], eps: f64) -> Vec<Vec2> {
    if pts.len() <= 2 {
        return pts.to_vec();
    }
    let eps2 = eps * eps;
    let mut keep = vec![false; pts.len()];
    keep[0] = true;
    keep[pts.len() - 1] = true;
    let mut stack = vec![(0usize, pts.len() - 1)];

    while let Some((start, end)) = stack.pop() {
        if end <= start + 1 {
            continue;
        }
        let a = pts[start];
        let b = pts[end];
        let mut max_d2 = 0.0;
        let mut max_i = 0usize;
        for (i, &p) in pts.iter().enumerate().take(end).skip(start + 1) {
            let d2 = point_to_segment_dist_sq(p, a, b);
            if d2.is_finite() && d2 > max_d2 {
                max_d2 = d2;
                max_i = i;
            }
        }
        if max_d2 > eps2 {
            keep[max_i] = true;
            stack.push((start, max_i));
            stack.push((max_i, end));
        }
    }

    pts.iter()
        .zip(keep.iter())
        .filter_map(|(&p, &k)| k.then_some(p))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_bezier_to_bspline_and_back_losslessly() {
        let mut path = VectorClipPath::parse("m 10 20 b 40 80 120 90 180 30", false);
        let orig: Vec<Vec2> = path.vertices.iter().map(|v| v.pos).collect();

        assert!(path.convert_bezier_to_spline_at(3));
        assert_eq!(path.vertices[1].kind, VectorVertexKind::Spline);
        assert_eq!(path.vertices[2].kind, VectorVertexKind::Spline);
        assert_eq!(path.vertices[3].kind, VectorVertexKind::Spline);

        let mut tag = String::new();
        path.write_tag_into(&mut tag);
        assert!(tag.contains(" s "), "expected s command in {tag}");

        assert!(path.convert_spline_to_bezier_at(2));
        assert_eq!(path.vertices[1].kind, VectorVertexKind::BezierCtrl1);
        assert_eq!(path.vertices[2].kind, VectorVertexKind::BezierCtrl2);
        assert_eq!(path.vertices[3].kind, VectorVertexKind::BezierEnd);

        for (i, want) in orig.iter().enumerate() {
            let got = path.vertices[i].pos;
            assert!(
                (got.x - want.x).abs() < 1e-6 && (got.y - want.y).abs() < 1e-6,
                "vertex {i} mismatch: got {got:?}, want {want:?}"
            );
        }
    }

    #[test]
    fn bezier_spline_multi_span_and_adjacent_segment_preservation() {
        // Preceding Line must not be warped when converting a following Bezier to Spline.
        let mut p = VectorClipPath::parse("m 0 0 l 10 20 b 40 80 120 90 180 30", false);
        assert!(p.convert_bezier_to_spline_at(4));
        assert_eq!(p.vertices[1].kind, VectorVertexKind::Line);
        assert_eq!(p.vertices[1].pos, Vec2::new(10.0, 20.0));

        // Multi-span spline (4 Spline vertices -> 2 cubic Bezier spans, no orphaned tail).
        let mut sp = VectorClipPath::parse("m 0 0 s 10 20 30 40 50 60 70 80", false);
        assert!(sp.convert_spline_to_bezier_at(1));
        assert!(
            !sp.vertices
                .iter()
                .any(|v| v.kind == VectorVertexKind::Spline)
        );
        assert_eq!(sp.vertices.len(), 7); // m + 2 * 3 bezier vertices
    }

    #[test]
    fn parser_rejects_nan_bezier_and_preserves_following_commands() {
        let p = VectorClipPath::parse("m 0 0 b 10 20 NaN inf 50 60 l 100 200", false);
        assert_eq!(p.vertices.len(), 2);
        assert_eq!(p.vertices[0].pos, Vec2::new(0.0, 0.0));
        assert_eq!(p.vertices[1].kind, VectorVertexKind::Line);
        assert_eq!(p.vertices[1].pos, Vec2::new(100.0, 200.0));

        // Malformed single coord before 'l' must not swallow 'l'.
        let p2 = VectorClipPath::parse("m 0 l 10 20", false);
        assert_eq!(p2.vertices.len(), 1);
        assert_eq!(p2.vertices[0].kind, VectorVertexKind::Line);
        assert_eq!(p2.vertices[0].pos, Vec2::new(10.0, 20.0));
    }

    #[test]
    fn closing_edge_insert_multi_contour_remove_and_guards() {
        let mut p = VectorClipPath::parse("m 0 0 l 100 0 100 100", false);
        // Click near closing edge (50, 50) vs (0,0)-(100,100)
        assert!(p.insert_on_nearest_segment(Vec2::new(50.0, 50.0)).is_some());
        assert_eq!(p.vertices.len(), 4);

        // Removing second contour's Move promotes next Line to Move.
        let mut mc = VectorClipPath::parse("m 0 0 l 10 0 m 50 50 l 60 50", false);
        assert!(mc.remove_vertex(2));
        assert_eq!(mc.vertices[2].kind, VectorVertexKind::Move);
        assert_eq!(mc.vertices[2].pos, Vec2::new(60.0, 50.0));

        // Negative radius / NaN guards.
        assert_eq!(p.hit_test_vertex(Vec2::new(0.0, 0.0), -5.0), None);
        assert_eq!(p.hit_test_vertex(Vec2::new(f64::NAN, 0.0), 5.0), None);

        // Long freehand stroke does not stack-overflow in iterative RDP.
        let long: Vec<Vec2> = (0..10_000)
            .map(|i| Vec2::new(f64::from(i), (f64::from(i) * 0.05).sin() * 20.0))
            .collect();
        let mut fh = VectorClipPath::default();
        fh.append_freehand(&long, 1.5, false);
        assert!(fh.vertices.len() > 2 && fh.vertices.len() < 10_000);
    }

    #[allow(clippy::cast_possible_truncation, clippy::too_many_lines)]
    fn write_tag_into_reference(path: &VectorClipPath, out: &mut String) {
        use std::fmt::Write as _;
        out.clear();
        out.push_str(if path.inverted { r"\iclip(" } else { r"\clip(" });
        if let Some(ref raw) = path.raw_original {
            out.push_str(raw);
            out.push(')');
            return;
        }
        if path.scale > 1 {
            let _ = write!(out, "{},", path.scale);
        }
        let mut last_cmd = '\0';
        let mut i = 0usize;
        let len = path.vertices.len();
        while i < len {
            let v = path.vertices[i];
            match v.kind {
                VectorVertexKind::Move => {
                    if last_cmd != '\0' {
                        out.push(' ');
                    }
                    let _ = write!(
                        out,
                        "m {} {}",
                        super::round_i32(v.pos.x),
                        super::round_i32(v.pos.y)
                    );
                    last_cmd = 'm';
                    i += 1;
                }
                VectorVertexKind::Line => {
                    if last_cmd != 'l' {
                        if last_cmd != '\0' {
                            out.push(' ');
                        }
                        out.push('l');
                        last_cmd = 'l';
                    }
                    let _ = write!(
                        out,
                        " {} {}",
                        super::round_i32(v.pos.x),
                        super::round_i32(v.pos.y)
                    );
                    i += 1;
                }
                VectorVertexKind::BezierCtrl1
                    if i + 2 < len
                        && path.vertices[i + 1].kind == VectorVertexKind::BezierCtrl2
                        && path.vertices[i + 2].kind == VectorVertexKind::BezierEnd =>
                {
                    let c2 = path.vertices[i + 1].pos;
                    let end = path.vertices[i + 2].pos;
                    if last_cmd != 'b' {
                        if last_cmd != '\0' {
                            out.push(' ');
                        }
                        out.push('b');
                        last_cmd = 'b';
                    }
                    let _ = write!(
                        out,
                        " {} {} {} {} {} {}",
                        super::round_i32(v.pos.x),
                        super::round_i32(v.pos.y),
                        super::round_i32(c2.x),
                        super::round_i32(c2.y),
                        super::round_i32(end.x),
                        super::round_i32(end.y),
                    );
                    i += 3;
                }
                VectorVertexKind::Spline => {
                    if last_cmd != 's' {
                        if last_cmd != '\0' {
                            out.push(' ');
                        }
                        out.push('s');
                        last_cmd = 's';
                    }
                    let _ = write!(
                        out,
                        " {} {}",
                        super::round_i32(v.pos.x),
                        super::round_i32(v.pos.y)
                    );
                    i += 1;
                }
                VectorVertexKind::SplineExtend => {
                    if last_cmd != 'p' {
                        if last_cmd != '\0' {
                            out.push(' ');
                        }
                        out.push('p');
                        last_cmd = 'p';
                    }
                    let _ = write!(
                        out,
                        " {} {}",
                        super::round_i32(v.pos.x),
                        super::round_i32(v.pos.y)
                    );
                    i += 1;
                }
                VectorVertexKind::SplineClose => {
                    if last_cmd != '\0' {
                        out.push(' ');
                    }
                    out.push('c');
                    last_cmd = 'c';
                    i += 1;
                }
                _ => {
                    i += 1;
                }
            }
        }
        out.push(')');
    }

    #[test]
    fn write_tag_into_matches_reference_formatter_byte_for_byte() {
        let coords: &[f64] = &[
            0.0,
            -0.0,
            0.499_999_999_999_999_94,
            -0.499_999_999_999_999_94,
            0.5,
            -0.5,
            1.5,
            -1.5,
            9.9,
            -9.9,
            99.4,
            -100.6,
            9999.5,
            -123_456.7,
            f64::from(i32::MAX),
            f64::from(i32::MIN),
            1e15,
            -1e15,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
        ];
        for &inverted in &[false, true] {
            for &scale in &[1u32, 2, 4] {
                let mut vertices = Vec::new();
                for (idx, &x) in coords.iter().enumerate() {
                    let y = coords[(idx * 7 + 3) % coords.len()];
                    let kind = match idx % 6 {
                        0 => VectorVertexKind::Move,
                        2 => VectorVertexKind::Spline,
                        3 => VectorVertexKind::SplineExtend,
                        4 => VectorVertexKind::SplineClose,
                        _ => VectorVertexKind::Line,
                    };
                    vertices.push(VectorVertex {
                        kind,
                        pos: Vec2::new(x, y),
                    });
                }
                // Also include a cubic bezier triple.
                vertices.push(VectorVertex {
                    kind: VectorVertexKind::BezierCtrl1,
                    pos: Vec2::new(-12.5, 0.5),
                });
                vertices.push(VectorVertex {
                    kind: VectorVertexKind::BezierCtrl2,
                    pos: Vec2::new(1_000_000.4, -999_999.6),
                });
                vertices.push(VectorVertex {
                    kind: VectorVertexKind::BezierEnd,
                    pos: Vec2::new(f64::from(i32::MIN), f64::from(i32::MAX)),
                });

                let path = VectorClipPath {
                    inverted,
                    scale,
                    vertices,
                    raw_original: None,
                };
                let mut got = String::new();
                let mut want = String::new();
                path.write_tag_into(&mut got);
                write_tag_into_reference(&path, &mut want);
                assert_eq!(got, want, "mismatch for inverted={inverted} scale={scale}");
            }
        }
    }

    #[test]
    fn write_tag_into_extreme_bezier_near_flush_boundary_does_not_overflow_buf() {
        // Fill the internal 256-byte buffer to various lengths around 176..=196 before emitting
        // a 74-byte cubic Bezier of all `i32::MIN` coordinates.
        for pad_lines in 1..=64usize {
            let mut vertices = Vec::with_capacity(pad_lines + 4);
            vertices.push(VectorVertex {
                kind: VectorVertexKind::Move,
                pos: Vec2::new(0.0, 0.0),
            });
            for _ in 0..pad_lines {
                vertices.push(VectorVertex {
                    kind: VectorVertexKind::Line,
                    pos: Vec2::new(1.0, 2.0),
                });
            }
            let min_pt = Vec2::new(f64::from(i32::MIN), f64::from(i32::MIN));
            vertices.push(VectorVertex {
                kind: VectorVertexKind::BezierCtrl1,
                pos: min_pt,
            });
            vertices.push(VectorVertex {
                kind: VectorVertexKind::BezierCtrl2,
                pos: min_pt,
            });
            vertices.push(VectorVertex {
                kind: VectorVertexKind::BezierEnd,
                pos: min_pt,
            });
            let path = VectorClipPath {
                inverted: false,
                scale: 1,
                vertices,
                raw_original: None,
            };
            let mut got = String::new();
            let mut want = String::new();
            path.write_tag_into(&mut got);
            write_tag_into_reference(&path, &mut want);
            assert_eq!(got, want, "pad_lines={pad_lines}");
        }
    }

    #[test]
    fn bezier_tangent_mirroring_smooth_vs_alt_break() {
        let mut path = VectorClipPath::parse("m 0 0 b 20 0 80 0 100 0 b 130 0 180 0 200 0", false);
        // Indices: 0:Move(0,0), 1:Ctrl1, 2:Ctrl2(80,0), 3:End(100,0), 4:Ctrl1(130,0), 5:Ctrl2, 6:End(200,0)
        // Dragging index 4 (Ctrl1 after End at 3) upward to (100, 40) with mirror_tangent=true
        // must mirror index 2 (Ctrl2 before End at 3) downward to (100, -20) preserving arm len 20!
        path.drag_vertex_with_mods(4, Vec2::new(100.0, 40.0), true);
        let opp = path.vertices[2].pos;
        assert!(
            (opp.x - 100.0).abs() < 1e-6,
            "expected opp.x=100, got {}",
            opp.x
        );
        assert!(
            (opp.y - (-20.0)).abs() < 1e-6,
            "expected opp.y=-20, got {}",
            opp.y
        );

        // Dragging index 2 (Ctrl2) to (80, 0) with mirror_tangent=false (Alt held) breaks tangent:
        // index 4 must remain undisturbed at (100, 40).
        path.drag_vertex_with_mods(2, Vec2::new(80.0, 0.0), false);
        assert!((path.vertices[4].pos.x - 100.0).abs() < 1e-6);
        assert!((path.vertices[4].pos.y - 40.0).abs() < 1e-6);

        // Closed contour wrap-around across Move: last BezierEnd equals Move(100,100).
        let mut closed = VectorClipPath::parse(
            "m 100 100 b 120 100 180 100 200 100 b 180 140 80 100 100 100",
            false,
        );
        // Index 1 is Ctrl1 after Move(100,100); Index 5 is Ctrl2 before final BezierEnd(100,100)
        closed.drag_vertex_with_mods(1, Vec2::new(100.0, 70.0), true);
        let wrapped_opp = closed.vertices[5].pos;
        assert!((wrapped_opp.x - 100.0).abs() < 1e-6);
        assert!((wrapped_opp.y - 120.0).abs() < 1e-6);
    }

    #[test]
    fn h08_07_bspline_insert_on_nearest_segment_hits_curve_and_suppresses_straight_close() {
        // Closed square cubic B-spline: Span 2 lies along x ~ 108..133, y = 200 (midpoint (108.33, 200)).
        // Clicking (108.0, 200.0) hits closing Span 2 and inserts `SplineExtend` before `SplineClose`.
        let mut loop_path = VectorClipPath::parse("m 100 100 s 300 100 300 300 100 300 c", false);
        let ins = loop_path
            .insert_on_nearest_segment(Vec2::new(108.0, 200.0))
            .expect("must hit closing B-spline span");
        assert_eq!(ins, 4);
        assert_eq!(loop_path.vertices[ins].kind, VectorVertexKind::SplineExtend);
        assert_eq!(
            loop_path.vertices.last().map(|v| v.kind),
            Some(VectorVertexKind::SplineClose)
        );
        let mut tag = String::new();
        loop_path.write_tag_into(&mut tag);
        assert!(
            tag.contains(" s ") && tag.contains(" p ") && tag.ends_with(" c)"),
            "{tag}"
        );

        // S-curve closed B-spline from H08-07: m 100 100 s 200 50 300 150 400 100 c
        // Span 0: b0=(200,75), b1=(233.33,83.33), b2=(266.67,116.67), b3=(300,125).
        // Querying near Span 0 at (225, 83) hits Span 0 (`ins = 2`) and keeps `SplineClose` last.
        let mut s_path = VectorClipPath::parse("m 100 100 s 200 50 300 150 400 100 c", false);
        let ins0 = s_path
            .insert_on_nearest_segment(Vec2::new(225.0, 83.0))
            .expect("must hit interior B-spline span");
        assert_eq!(ins0, 2);
        assert!(matches!(
            s_path.vertices[ins0].kind,
            VectorVertexKind::Spline | VectorVertexKind::SplineExtend
        ));
        assert_eq!(s_path.vertices.len(), 6);
        assert_eq!(
            s_path.vertices.last().map(|v| v.kind),
            Some(VectorVertexKind::SplineClose),
            "must never insert Line after SplineClose"
        );
    }

    #[test]
    fn opus48_convert_mode_handles_spline_extend_and_spline_close_without_orphans() {
        let src = "m 0 0 s 100 0 100 100 0 100 p -50 50 c";
        let orig = VectorClipPath::parse(src, false);
        assert_eq!(orig.vertices.len(), 6);
        assert_eq!(orig.vertices[4].kind, VectorVertexKind::SplineExtend);
        assert_eq!(orig.vertices[5].kind, VectorVertexKind::SplineClose);

        // Collect all reference B-spline Bezier spans (5 cyclic closed spans).
        let mut expected_spans = Vec::new();
        visit_bspline_spans(&orig.vertices, 0, 1, 5, true, |span| {
            expected_spans.push(span.bezier);
        });
        assert_eq!(expected_spans.len(), 5);

        // Clicking EITHER a `SplineExtend` vertex (index 4) OR a `Spline` vertex (index 2) must
        // convert the entire `s ... p ... c` run cleanly into 5 Bezier segments with zero orphan `p`/`c`.
        for click_idx in [4usize, 2usize] {
            let mut path = orig.clone();
            assert!(
                path.convert_segment_at(click_idx),
                "convert_segment_at({click_idx}) must succeed"
            );
            assert!(
                !path.vertices.iter().any(|v| matches!(
                    v.kind,
                    VectorVertexKind::Spline
                        | VectorVertexKind::SplineExtend
                        | VectorVertexKind::SplineClose
                )),
                "orphaned spline vertex remained: {:?}",
                path.vertices
            );
            let mut tag = String::new();
            path.write_tag_into(&mut tag);
            assert!(
                !tag.contains(" p ") && !tag.ends_with(" c)") && !tag.contains(" c "),
                "orphaned p/c token in {tag}"
            );
            // Move + 5 * 3 Bezier vertices = 16 vertices total, closing back onto Move.
            assert_eq!(path.vertices.len(), 16);
            assert_eq!(path.vertices[0].kind, VectorVertexKind::Move);
            assert!((path.vertices[0].pos.x - expected_spans[0][0].x).abs() < 1e-9);
            assert!((path.vertices[0].pos.y - expected_spans[0][0].y).abs() < 1e-9);
            assert!((path.vertices[15].pos.x - expected_spans[4][3].x).abs() < 1e-9);
            assert!((path.vertices[15].pos.y - expected_spans[4][3].y).abs() < 1e-9);
            for (s_idx, span) in expected_spans.iter().enumerate() {
                let base = 1 + s_idx * 3;
                assert!((path.vertices[base].pos.x - span[1].x).abs() < 1e-9);
                assert!((path.vertices[base + 1].pos.x - span[2].x).abs() < 1e-9);
                assert!((path.vertices[base + 2].pos.x - span[3].x).abs() < 1e-9);
            }
        }
    }
}
