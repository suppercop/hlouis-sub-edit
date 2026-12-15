//! Aegisub 3.5.1 video display geometry, aspect-ratio modes, zoom/pan, rotation/flip, `HiDPI`
//! scaling, stream SAR, and Dummy Video provider (`src/video_display.cpp`,
//! `src/video_controller.cpp`, `src/video_provider_dummy.cpp`).

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

pub mod dummy;

pub use dummy::{DummyVideoConfig, DummyVideoError, render_dummy_frame_rgba};
use visual_tools::{CoordTransform, Vec2};

/// Minimum allowed zoom multiplier (`25%`).
pub const MIN_ZOOM_FACTOR: f64 = 0.25;

/// Maximum allowed zoom multiplier (`100%`).
pub const MAX_ZOOM_FACTOR: f64 = 1.0;

/// Minimum allowed zoom preset in tenths of a percent (`25%`).
pub const MIN_ZOOM_TENTHS: u16 = 250;

/// Maximum allowed zoom preset in tenths of a percent (`100%`).
pub const MAX_ZOOM_TENTHS: u16 = 1000;

/// Standard zoom percentage presets (`25% ..= 100%`).
pub const AEGISUB_ZOOM_PERCENTAGES: &[f64] = &[25.0, 37.5, 50.0, 62.5, 75.0, 87.5, 100.0];

/// Primary zoom presets in tenths of a percent (`25%` ..= `100%`).
pub const AEGISUB_ZOOM_TENTHS: &[u16] = &[250, 375, 500, 750, 1000];

/// Converts tenths of a percent (`250..=1000`) to zoom multiplier (`0.25..=1.0`).
#[inline]
#[must_use]
pub fn tenths_to_zoom_factor(tenths: u16) -> f64 {
    (f64::from(tenths.clamp(MIN_ZOOM_TENTHS, MAX_ZOOM_TENTHS)) / 1000.0)
        .clamp(MIN_ZOOM_FACTOR, MAX_ZOOM_FACTOR)
}

/// Converts a zoom multiplier (`0.25..=1.0`) to clamped tenths of a percent (`250..=1000`).
#[inline]
#[must_use]
pub fn zoom_factor_to_tenths(zoom: f64) -> u16 {
    if !zoom.is_finite() {
        return 1000;
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    {
        (zoom.clamp(MIN_ZOOM_FACTOR, MAX_ZOOM_FACTOR) * 1000.0)
            .round()
            .clamp(f64::from(MIN_ZOOM_TENTHS), f64::from(MAX_ZOOM_TENTHS)) as u16
    }
}

/// Steps `current` zoom (in tenths of a percent, `250..=1000`) to the next preset up or down.
#[inline]
#[must_use]
pub fn step_zoom_tenths(current: u16, zoom_in: bool) -> u16 {
    if zoom_in {
        AEGISUB_ZOOM_TENTHS
            .iter()
            .copied()
            .find(|&z| z > current)
            .unwrap_or(MAX_ZOOM_TENTHS)
    } else {
        AEGISUB_ZOOM_TENTHS
            .iter()
            .rev()
            .copied()
            .find(|&z| z < current)
            .unwrap_or(MIN_ZOOM_TENTHS)
    }
}

/// Display aspect-ratio override modes (`src/video_controller.cpp` `AspectRatio`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AspectRatioMode {
    Default,
    Fullscreen4x3,
    Widescreen16x9,
    Cinematic235,
    Custom(f64),
}

/// Quarter-turn display rotation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Rotation {
    #[default]
    Deg0,
    Deg90,
    Deg180,
    Deg270,
}

/// Axis-aligned rectangle in logical screen pixels.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct DisplayRect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

/// Video viewport state supporting aspect-ratio overrides, stream SAR, zoom, pan (Aegisub 3.4+),
/// `HiDPI` scale, and rotation/flip.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VideoDisplayState {
    pub video_w: f64,
    pub video_h: f64,
    pub viewport_w: f64,
    pub viewport_h: f64,
    pub dpi_scale: f64,
    pub aspect_mode: AspectRatioMode,
    /// Zoom factor (`1.0 == 100%`).
    pub zoom: f64,
    /// Pan offset in logical viewport pixels relative to centered position.
    pub pan: Vec2,
    pub rotation: Rotation,
    pub flip_h: bool,
    pub flip_v: bool,
    /// Pre-validated positive finite stream sample aspect ratio (`num / den`, default `1.0`).
    sar: f64,
}

impl VideoDisplayState {
    /// Creates a default 100%-zoom centered state with 1:1 stream SAR.
    #[must_use]
    pub const fn new(video_w: f64, video_h: f64, viewport_w: f64, viewport_h: f64) -> Self {
        Self {
            video_w,
            video_h,
            viewport_w,
            viewport_h,
            dpi_scale: 1.0,
            aspect_mode: AspectRatioMode::Default,
            zoom: 1.0,
            pan: Vec2::new(0.0, 0.0),
            rotation: Rotation::Deg0,
            flip_h: false,
            flip_v: false,
            sar: 1.0,
        }
    }

    /// Sets the stream sample aspect ratio (`num / den`), defaulting to `1:1` if non-finite or
    /// non-positive (used for Aegisub `AspectRatio::Default` container DAR).
    #[must_use]
    pub const fn with_sar(mut self, num: f64, den: f64) -> Self {
        if num.is_finite() && num > 0.0 && den.is_finite() && den > 0.0 {
            let ratio = num / den;
            self.sar = if ratio.is_finite() && ratio > 0.0 {
                ratio
            } else {
                1.0
            };
        } else {
            self.sar = 1.0;
        }
        self
    }

    /// Upright square-pixel ASS target for a coded frame. Do not apply viewport
    /// zoom, pan, temporary aspect overrides or a second pixel-aspect correction.
    #[must_use]
    pub fn script_dimensions(&self, width: u32, height: u32) -> (u32, u32) {
        let corrected = (f64::from(width) * self.sar).round();
        // Only accept representable, positive targets; zero remains a missing dimension.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let w = if (1.0..=f64::from(u32::MAX)).contains(&corrected) {
            corrected as u32
        } else {
            width
        };
        match self.rotation {
            Rotation::Deg0 | Rotation::Deg180 => (w, height),
            Rotation::Deg90 | Rotation::Deg270 => (height, w),
        }
    }

    #[inline]
    fn sanitize_dim(v: f64) -> f64 {
        if v.is_finite() && v > 0.0 { v } else { 1.0 }
    }

    #[inline]
    fn sanitize_viewport(v: f64) -> f64 {
        if v.is_finite() && v >= 0.0 { v } else { 0.0 }
    }

    #[inline]
    fn sanitize_zoom(&self) -> f64 {
        if self.zoom.is_finite() && self.zoom > 0.0 {
            self.zoom
        } else {
            1.0
        }
    }

    #[inline]
    fn unrotated_base_dimensions_sanitized(&self) -> (f64, f64) {
        let vw = Self::sanitize_dim(self.video_w);
        let vh = Self::sanitize_dim(self.video_h);
        match self.aspect_mode {
            AspectRatioMode::Default => (vw * self.sar, vh),
            AspectRatioMode::Fullscreen4x3 => (vh * (4.0 / 3.0), vh),
            AspectRatioMode::Widescreen16x9 => (vh * (16.0 / 9.0), vh),
            AspectRatioMode::Cinematic235 => (vh * 2.35, vh),
            AspectRatioMode::Custom(r) => {
                let ar = if r.is_finite() && r > 0.0 {
                    r.max(0.1)
                } else {
                    (vw * self.sar) / vh
                };
                (vh * ar, vh)
            }
        }
    }

    #[inline]
    fn base_dimensions(&self) -> (f64, f64) {
        let (uw, uh) = self.unrotated_base_dimensions_sanitized();
        match self.rotation {
            Rotation::Deg0 | Rotation::Deg180 => (uw, uh),
            Rotation::Deg90 | Rotation::Deg270 => (uh, uw),
        }
    }

    /// Effective display aspect ratio (accounting for [`AspectRatioMode`], stream SAR, and
    /// 90°/270° rotation).
    #[inline]
    #[must_use]
    pub fn effective_aspect(&self) -> f64 {
        let (bw, bh) = self.base_dimensions();
        bw / bh
    }

    /// Cold fallback for [`Self::video_rect_fast`] when any public field is non-finite or out of
    /// domain.
    #[cold]
    #[inline(never)]
    fn video_rect_sanitized(&self) -> (DisplayRect, f64, f64, f64, f64, f64) {
        let vw = Self::sanitize_dim(self.video_w);
        let vh = Self::sanitize_dim(self.video_h);
        let (base_w, base_h) = self.base_dimensions();
        let scale = self.sanitize_zoom();
        let draw_w = base_w * scale;
        let draw_h = base_h * scale;
        let vp_w = Self::sanitize_viewport(self.viewport_w);
        let vp_h = Self::sanitize_viewport(self.viewport_h);
        let pan_x = if self.pan.x.is_finite() {
            self.pan.x
        } else {
            0.0
        };
        let pan_y = if self.pan.y.is_finite() {
            self.pan.y
        } else {
            0.0
        };
        let rect = DisplayRect {
            x: (vp_w - draw_w) * 0.5 + pan_x,
            y: (vp_h - draw_h) * 0.5 + pan_y,
            w: draw_w,
            h: draw_h,
        };
        (rect, vp_w, vp_h, vw, vh, scale)
    }

    #[cold]
    #[inline(never)]
    fn override_aspect_dimensions(&self, vh: f64) -> (f64, f64, bool) {
        match self.aspect_mode {
            AspectRatioMode::Default => (self.video_w * self.sar, vh, true),
            AspectRatioMode::Fullscreen4x3 => (vh * (4.0 / 3.0), vh, true),
            AspectRatioMode::Widescreen16x9 => (vh * (16.0 / 9.0), vh, true),
            AspectRatioMode::Cinematic235 => (vh * 2.35, vh, true),
            AspectRatioMode::Custom(r) => (vh * r.max(0.1), vh, r > 0.0 && r.is_finite()),
        }
    }

    /// Branch-free fast path returning `(video_rect, vp_w, vp_h, video_w, video_h, scale)`.
    /// Falls back to [`Self::video_rect_sanitized`] only when any input is non-finite or invalid.
    #[inline(always)]
    #[allow(clippy::inline_always, clippy::needless_bitwise_bool)]
    fn video_rect_fast(&self) -> (DisplayRect, f64, f64, f64, f64, f64) {
        let vw = self.video_w;
        let vh = self.video_h;
        let (uw, uh, custom_ok) = if matches!(self.aspect_mode, AspectRatioMode::Default) {
            (vw * self.sar, vh, true)
        } else {
            self.override_aspect_dimensions(vh)
        };
        let (base_w, base_h) = if matches!(self.rotation, Rotation::Deg90 | Rotation::Deg270) {
            (uh, uw)
        } else {
            (uw, uh)
        };
        let scale = self.zoom;
        let draw_w = base_w * scale;
        let draw_h = base_h * scale;
        let vp_w = self.viewport_w;
        let vp_h = self.viewport_h;
        let x = (vp_w - draw_w) * 0.5 + self.pan.x;
        let y = (vp_h - draw_h) * 0.5 + self.pan.y;

        // Combine all domain checks with bitwise `&` so there is only one predicted-taken branch.
        // Tree-reduce the finiteness sum to minimize FP add latency.
        let finite_sum = ((draw_w + draw_h) + (x + y)) + (vw + vh);
        let valid = custom_ok
            & (vw > 0.0)
            & (vh > 0.0)
            & (self.zoom > 0.0)
            & (vp_w >= 0.0)
            & (vp_h >= 0.0)
            & finite_sum.is_finite();
        if valid {
            (
                DisplayRect {
                    x,
                    y,
                    w: draw_w,
                    h: draw_h,
                },
                vp_w,
                vp_h,
                vw,
                vh,
                scale,
            )
        } else {
            self.video_rect_sanitized()
        }
    }

    /// Computes only the rendered video rectangle without letterbox/pillarbox bars.
    #[inline]
    fn video_rect(&self) -> DisplayRect {
        self.video_rect_fast().0
    }

    /// Computes the rendered video rectangle inside the viewport (logical pixels) and optional
    /// non-overlapping letterbox/pillarbox bars (up to 4 when margins exist on both axes).
    #[inline]
    #[must_use]
    pub fn layout(&self) -> VideoLayout {
        let (video_rect, vp_w, vp_h, _, _, _) = self.video_rect_fast();

        let mut bars = [DisplayRect::default(); 4];
        let mut bar_count = 0usize;

        if vp_w > 0.0 && vp_h > 0.0 {
            let x = video_rect.x;
            let y = video_rect.y;
            let right = x + video_rect.w;
            let bottom = y + video_rect.h;

            if y > 0.0 {
                bars[bar_count] = DisplayRect {
                    x: 0.0,
                    y: 0.0,
                    w: vp_w,
                    h: y.min(vp_h),
                };
                bar_count += 1;
            }
            if bottom < vp_h {
                let by = bottom.max(0.0);
                let bh = (vp_h - by).max(0.0);
                if bh > 0.0 {
                    bars[bar_count] = DisplayRect {
                        x: 0.0,
                        y: by,
                        w: vp_w,
                        h: bh,
                    };
                    bar_count += 1;
                }
            }

            let inner_top = y.clamp(0.0, vp_h);
            let inner_bot = bottom.clamp(0.0, vp_h);
            let inner_h = (inner_bot - inner_top).max(0.0);
            if inner_h > 0.0 {
                if x > 0.0 {
                    bars[bar_count] = DisplayRect {
                        x: 0.0,
                        y: inner_top,
                        w: x.min(vp_w),
                        h: inner_h,
                    };
                    bar_count += 1;
                }
                if right < vp_w {
                    let rx = right.max(0.0);
                    let rw = (vp_w - rx).max(0.0);
                    if rw > 0.0 {
                        bars[bar_count] = DisplayRect {
                            x: rx,
                            y: inner_top,
                            w: rw,
                            h: inner_h,
                        };
                        bar_count += 1;
                    }
                }
            }
        }

        VideoLayout {
            video_rect,
            letterbox_bars: bars,
            letterbox_bar_count: bar_count,
        }
    }

    #[cold]
    #[inline(never)]
    fn zoom_around_point_slow(&mut self, clamped: f64, anchor_screen: Vec2) {
        let old_rect = self.video_rect();
        if old_rect.w <= 1e-6 || old_rect.h <= 1e-6 {
            self.zoom = clamped;
            return;
        }
        let u = (anchor_screen.x - old_rect.x) / old_rect.w;
        let v = (anchor_screen.y - old_rect.y) / old_rect.h;
        self.zoom = clamped;
        let new_rect = self.video_rect();
        let target_x = anchor_screen.x - u * new_rect.w;
        let target_y = anchor_screen.y - v * new_rect.h;
        self.pan.x += target_x - new_rect.x;
        self.pan.y += target_y - new_rect.y;
    }

    /// Zooms to `new_zoom` while keeping `anchor_screen` stationary (Aegisub 3.4+ mouse-wheel
    /// zoom around cursor).
    #[inline]
    #[allow(clippy::needless_bitwise_bool)]
    pub fn zoom_around_point(&mut self, new_zoom: f64, anchor_screen: Vec2) {
        if !((new_zoom > 0.0) & (new_zoom + anchor_screen.x + anchor_screen.y).is_finite()) {
            return;
        }
        let clamped = new_zoom.clamp(MIN_ZOOM_FACTOR, MAX_ZOOM_FACTOR);
        let old_zoom = self.zoom;
        // Fast algebraic path: when display dimensions are finite and in normal bounds,
        // `new_rect.w / old_rect.w == clamped / old_zoom` cancels `base_w` symbolically:
        //   pan' = pan * ratio + (anchor - viewport * 0.5) * (1.0 - ratio)
        // reducing 4 FP divisions and 2 `video_rect_fast()` calls to a single division and
        // breaking any branch dependency on `self.pan`.
        let fast_ok = (1e-3..=1e6).contains(&old_zoom)
            & (self.video_w >= 1.0)
            & (self.video_h >= 1.0)
            & (self.viewport_w >= 0.0)
            & (self.viewport_h >= 0.0)
            & ((self.video_w + self.video_h) + (self.viewport_w + self.viewport_h)).is_finite();
        if fast_ok {
            let ratio = clamped / old_zoom;
            let one_minus_ratio = 1.0 - ratio;
            self.pan.x =
                self.pan.x * ratio + (anchor_screen.x - self.viewport_w * 0.5) * one_minus_ratio;
            self.pan.y =
                self.pan.y * ratio + (anchor_screen.y - self.viewport_h * 0.5) * one_minus_ratio;
            self.zoom = clamped;
            return;
        }
        self.zoom_around_point_slow(clamped, anchor_screen);
    }

    /// Pans the video by `delta` logical pixels.
    #[inline]
    pub fn pan_by(&mut self, delta: Vec2) {
        if delta.x.is_finite() {
            self.pan.x += delta.x;
        }
        if delta.y.is_finite() {
            self.pan.y += delta.y;
        }
    }

    /// Resets pan to center and fits video inside the viewport.
    pub fn fit_to_viewport(&mut self) {
        self.pan = Vec2::new(0.0, 0.0);
        let (base_w, base_h) = self.base_dimensions();
        let vp_w = Self::sanitize_viewport(self.viewport_w);
        let vp_h = Self::sanitize_viewport(self.viewport_h);
        let zx = vp_w / base_w.max(1e-6);
        let zy = vp_h / base_h.max(1e-6);
        self.zoom = zx.min(zy).clamp(MIN_ZOOM_FACTOR, MAX_ZOOM_FACTOR);
    }

    /// Converts a screen-space coordinate to normalized video UV `(0..1, 0..1)` accounting for
    /// rotation and horizontal/vertical flip, then into video pixel coordinates.
    #[inline]
    #[must_use]
    pub fn screen_to_video(&self, screen: Vec2) -> Vec2 {
        let (rect, _, _, vw, vh, _) = self.video_rect_fast();
        let mut u = (screen.x - rect.x) / rect.w.max(1e-6);
        let mut v = (screen.y - rect.y) / rect.h.max(1e-6);
        if self.flip_h {
            u = 1.0 - u;
        }
        if self.flip_v {
            v = 1.0 - v;
        }
        let (vu, vv) = match self.rotation {
            Rotation::Deg0 => (u, v),
            Rotation::Deg90 => (v, 1.0 - u),
            Rotation::Deg180 => (1.0 - u, 1.0 - v),
            Rotation::Deg270 => (1.0 - v, u),
        };
        Vec2::new(vu * vw, vv * vh)
    }

    /// Converts a video pixel coordinate to logical screen-space coordinates (inverse of
    /// [`Self::screen_to_video`], used for rotated/flipped visual overlay rendering).
    #[inline]
    #[must_use]
    pub fn video_to_screen(&self, video: Vec2) -> Vec2 {
        let (rect, _, _, vw, vh, _) = self.video_rect_fast();
        let vu = video.x / vw;
        let vv = video.y / vh;
        let (mut u, mut v) = match self.rotation {
            Rotation::Deg0 => (vu, vv),
            Rotation::Deg90 => (1.0 - vv, vu),
            Rotation::Deg180 => (1.0 - vu, 1.0 - vv),
            Rotation::Deg270 => (vv, 1.0 - vu),
        };
        if self.flip_h {
            u = 1.0 - u;
        }
        if self.flip_v {
            v = 1.0 - v;
        }
        Vec2::new(rect.x + u * rect.w, rect.y + v * rect.h)
    }

    #[cold]
    #[inline(never)]
    fn visual_coord_transform_non_default(
        &self,
        rect_w: f64,
        rect_h: f64,
        vw: f64,
        vh: f64,
        scale: f64,
    ) -> (f64, f64, f64, f64) {
        match (self.aspect_mode, self.rotation) {
            (AspectRatioMode::Default, Rotation::Deg0 | Rotation::Deg180) => {
                (vw, vh, self.sar * scale, scale)
            }
            (AspectRatioMode::Default, Rotation::Deg90 | Rotation::Deg270) => {
                (vh, vw, scale, self.sar * scale)
            }
            (_, Rotation::Deg0 | Rotation::Deg180) => (vw, vh, rect_w / vw, rect_h / vh),
            (_, Rotation::Deg90 | Rotation::Deg270) => (vh, vw, rect_w / vh, rect_h / vw),
        }
    }

    /// Builds a [`visual_tools::CoordTransform`] directly usable by all `visual-tools` handles.
    #[inline]
    #[must_use]
    pub fn to_visual_coord_transform(&self, play_res_x: f64, play_res_y: f64) -> CoordTransform {
        let (rect, _, _, vw, vh, scale) = self.video_rect_fast();
        let (video_w, video_h, zoom, zoom_y) =
            if matches!(self.aspect_mode, AspectRatioMode::Default)
                && matches!(self.rotation, Rotation::Deg0 | Rotation::Deg180)
            {
                (vw, vh, self.sar * scale, scale)
            } else {
                self.visual_coord_transform_non_default(rect.w, rect.h, vw, vh, scale)
            };
        CoordTransform {
            play_res_x,
            play_res_y,
            video_w,
            video_h,
            viewport_offset: Vec2::new(rect.x, rect.y),
            zoom,
            zoom_y,
            flip_h: self.flip_h,
            flip_v: self.flip_v,
        }
    }
}

/// Computed video rectangle and letterbox/pillarbox bars for one frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VideoLayout {
    pub video_rect: DisplayRect,
    pub letterbox_bars: [DisplayRect; 4],
    pub letterbox_bar_count: usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aspect_zoom_pan_rotation_and_visual_transform() {
        let mut st = VideoDisplayState::new(1920.0, 1080.0, 1280.0, 800.0);
        st.fit_to_viewport();
        let lay = st.layout();
        // 16:9 inside 1280x800 -> width=1280, height=720, top/bottom letterbox bars of 40 px each
        assert!((lay.video_rect.w - 1280.0).abs() < 1e-4);
        assert!((lay.video_rect.h - 720.0).abs() < 1e-4);
        assert_eq!(lay.letterbox_bar_count, 2);

        // Zoom around cursor keeps cursor's video pixel fixed
        let anchor = Vec2::new(320.0, 220.0);
        let before = st.screen_to_video(anchor);
        st.zoom_around_point(st.zoom * 2.0, anchor);
        let after = st.screen_to_video(anchor);
        assert!((before.x - after.x).abs() < 1e-4);
        assert!((before.y - after.y).abs() < 1e-4);

        let tf = st.to_visual_coord_transform(1920.0, 1080.0);
        let sc = tf.screen_to_script(anchor);
        assert!((sc.x - before.x).abs() < 1e-3);
    }

    #[test]
    fn zoom_around_point_fast_path_matches_slow_reference_and_guards_non_finite_anchor() {
        // Regression: non-finite anchor_screen must be ignored without poisoning pan.
        let mut guard = VideoDisplayState::new(1920.0, 1080.0, 1280.0, 800.0);
        guard.pan = Vec2::new(12.0, -8.0);
        let orig = guard;
        for bad in [
            Vec2::new(f64::NAN, 400.0),
            Vec2::new(640.0, f64::INFINITY),
            Vec2::new(f64::NEG_INFINITY, 0.0),
        ] {
            guard.zoom_around_point(2.0, bad);
            assert_eq!(guard, orig, "non-finite anchor {bad:?} mutated state");
        }

        // Equivalence across aspect modes, rotations, SAR, DPI scales, and pan offsets.
        let modes = [
            AspectRatioMode::Default,
            AspectRatioMode::Fullscreen4x3,
            AspectRatioMode::Widescreen16x9,
            AspectRatioMode::Cinematic235,
            AspectRatioMode::Custom(1.85),
        ];
        let rots = [
            Rotation::Deg0,
            Rotation::Deg90,
            Rotation::Deg180,
            Rotation::Deg270,
        ];
        let anchor = Vec2::new(317.5, 511.25);
        for mode in modes {
            for rot in rots {
                let mut fast =
                    VideoDisplayState::new(1920.0, 1080.0, 1280.0, 800.0).with_sar(4.0, 3.0);
                fast.aspect_mode = mode;
                fast.rotation = rot;
                fast.dpi_scale = 1.5;
                fast.zoom = 0.75;
                fast.pan = Vec2::new(-43.25, 29.5);
                let mut slow = fast;

                fast.zoom_around_point(2.25, anchor);
                slow.zoom_around_point_slow(
                    2.25f64.clamp(MIN_ZOOM_FACTOR, MAX_ZOOM_FACTOR),
                    anchor,
                );

                assert_eq!(fast.zoom, slow.zoom);
                assert!(
                    (fast.pan.x - slow.pan.x).abs() < 1e-9,
                    "pan.x mismatch for {mode:?}/{rot:?}: {} vs {}",
                    fast.pan.x,
                    slow.pan.x
                );
                assert!(
                    (fast.pan.y - slow.pan.y).abs() < 1e-9,
                    "pan.y mismatch for {mode:?}/{rot:?}: {} vs {}",
                    fast.pan.y,
                    slow.pan.y
                );
            }
        }
    }

    #[test]
    fn rotated_ar_override_and_sar_match_effective_aspect() {
        let mut st = VideoDisplayState::new(1920.0, 1080.0, 1280.0, 800.0);
        st.aspect_mode = AspectRatioMode::Fullscreen4x3;
        st.rotation = Rotation::Deg90;
        let rect = st.video_rect();
        // Unrotated 4:3 on 1080p is 1440x1080; rotated 90° is 1080x1440.
        assert!((rect.w - 1080.0).abs() < 1e-6);
        assert!((rect.h - 1440.0).abs() < 1e-6);
        assert!((rect.w / rect.h - st.effective_aspect()).abs() < 1e-6);

        st.fit_to_viewport();
        let fit = st.video_rect();
        assert!(fit.w <= 1280.0 + 1e-6);
        assert!(fit.h <= 800.0 + 1e-6);
        assert!((fit.w / fit.h - 0.75).abs() < 1e-6);

        // Stream SAR 4:3 on 720x480 -> 960x480
        let sar_st = VideoDisplayState::new(720.0, 480.0, 1280.0, 720.0).with_sar(4.0, 3.0);
        let sar_rect = sar_st.video_rect();
        assert!((sar_rect.w - 960.0).abs() < 1e-6);
        assert!((sar_rect.h - 480.0).abs() < 1e-6);
    }

    #[test]
    fn guards_non_finite_and_zero_inputs_and_four_bars() {
        let mut st = VideoDisplayState::new(0.0, f64::NAN, 800.0, 600.0);
        st.dpi_scale = f64::INFINITY;
        st.zoom = f64::NEG_INFINITY;
        st.aspect_mode = AspectRatioMode::Custom(f64::NAN);
        let lay = st.layout();
        assert!(lay.video_rect.w.is_finite() && lay.video_rect.w > 0.0);
        assert!(lay.video_rect.h.is_finite() && lay.video_rect.h > 0.0);

        // Margins on all 4 sides when zoomed out
        let mut small = VideoDisplayState::new(400.0, 200.0, 800.0, 600.0);
        small.zoom = 1.0;
        let lay4 = small.layout();
        assert_eq!(lay4.letterbox_bar_count, 4);
    }

    #[test]
    fn video_rect_fast_matches_sanitized_for_nan_dpi_and_inf_video_w() {
        // NaN dpi_scale must fall back to dpi = 1.0, not 0.25 from f64::max.
        let mut nan_dpi = VideoDisplayState::new(1920.0, 1080.0, 1280.0, 800.0);
        nan_dpi.dpi_scale = f64::NAN;
        assert_eq!(nan_dpi.video_rect_fast(), nan_dpi.video_rect_sanitized());

        // Infinite video_w under a non-Default aspect ratio must fall back and sanitize vw to 1.0.
        let mut inf_vw = VideoDisplayState::new(f64::INFINITY, 1080.0, 1280.0, 800.0);
        inf_vw.aspect_mode = AspectRatioMode::Widescreen16x9;
        assert_eq!(inf_vw.video_rect_fast(), inf_vw.video_rect_sanitized());
        assert!(
            inf_vw
                .screen_to_video(Vec2::new(640.0, 400.0))
                .x
                .is_finite()
        );
    }

    #[test]
    fn screen_video_roundtrip() {
        let mut st = VideoDisplayState::new(1920.0, 1080.0, 1280.0, 800.0);
        st.rotation = Rotation::Deg270;
        st.flip_h = true;
        st.flip_v = true;
        st.pan = Vec2::new(25.0, -15.0);
        let pt = Vec2::new(500.0, 310.0);
        let vid = st.screen_to_video(pt);
        let back = st.video_to_screen(vid);
        assert!((back.x - pt.x).abs() < 1e-6);
        assert!((back.y - pt.y).abs() < 1e-6);
    }

    #[test]
    fn dummy_uri_roundtrip_validation_and_checkerboard_hsl() {
        let uri = "?dummy:23.976000:40000:64:32:47:163:254:c";
        let cfg = DummyVideoConfig::parse_uri(uri).expect("parse");
        assert_eq!(cfg.to_uri(), uri);
        let mut buf = vec![0u8; cfg.rgba_byte_len()];
        render_dummy_frame_rgba(&cfg, 0, &mut buf).expect("render");
        // (0,0) has base colour, (8,0) has HSL-lightness-shifted colour
        assert_eq!(&buf[0..4], &[47, 163, 254, 255]);
        assert_ne!(&buf[8 * 4..8 * 4 + 4], &[47, 163, 254, 255]);

        // Grayscale (0,0,0) shifts lightness up by 24 -> (24,24,24)
        let dark = DummyVideoConfig::parse_uri("?dummy:24:10:16:16:0:0:0:c").expect("parse dark");
        let mut dark_buf = vec![0u8; dark.rgba_byte_len()];
        render_dummy_frame_rgba(&dark, 0, &mut dark_buf).expect("render dark");
        assert_eq!(&dark_buf[8 * 4..8 * 4 + 4], &[24, 24, 24, 255]);

        // Reject invalid 8th token, frames == 0, subnormal fps, and overflow
        assert!(DummyVideoConfig::parse_uri("?dummy:24:10:64:32:0:0:0:bogus").is_err());
        assert!(DummyVideoConfig::parse_uri("?dummy:24:0:64:32:0:0:0:").is_err());
        assert!(DummyVideoConfig::parse_uri("?dummy:1e-320:10:64:32:0:0:0:").is_err());
        let big = DummyVideoConfig {
            fps: 24.0,
            frames: 1,
            width: u32::MAX,
            height: u32::MAX,
            red: 0,
            green: 0,
            blue: 0,
            checkerboard: false,
        };
        assert_eq!(
            render_dummy_frame_rgba(&big, 0, &mut []),
            Err(DummyVideoError::DimensionsOverflow)
        );
    }

    #[test]
    fn dummy_checkerboard_fast_and_ultrawide_paths_match_reference() {
        for (w, h) in [(37u32, 19u32), (2050, 19)] {
            let cfg = DummyVideoConfig {
                fps: 24.0,
                frames: 1,
                width: w,
                height: h,
                red: 47,
                green: 163,
                blue: 254,
                checkerboard: true,
            };
            let mut got = vec![0u8; cfg.rgba_byte_len()];
            render_dummy_frame_rgba(&cfg, 0, &mut got).expect("render");
            let c1 = [got[0], got[1], got[2], got[3]];
            let c2 = [got[8 * 4], got[8 * 4 + 1], got[8 * 4 + 2], got[8 * 4 + 3]];
            assert_ne!(c1, c2);
            for y in 0..h as usize {
                for x in 0..w as usize {
                    let want = if ((x / 8) + (y / 8)) % 2 == 0 { c1 } else { c2 };
                    let off = (y * (w as usize) + x) * 4;
                    assert_eq!(
                        &got[off..off + 4],
                        &want,
                        "mismatch at ({x},{y}) for {w}x{h}"
                    );
                }
            }
        }
    }

    #[test]
    fn cursor_anchored_zoom_to_100pct_and_preset_stepping() {
        assert_eq!(step_zoom_tenths(750, true), 1000);
        assert_eq!(step_zoom_tenths(1000, true), 1000);
        assert_eq!(step_zoom_tenths(1000, false), 750);
        assert_eq!(step_zoom_tenths(250, false), 250);
        assert_eq!(step_zoom_tenths(125, false), 250);
        assert!((tenths_to_zoom_factor(1000) - 1.0).abs() < 1e-12);
        assert!((tenths_to_zoom_factor(125) - 0.25).abs() < 1e-12);
        assert_eq!(zoom_factor_to_tenths(12.0), 1000);
        assert_eq!(zoom_factor_to_tenths(0.01), 250);

        let mut st = VideoDisplayState::new(1920.0, 1080.0, 1280.0, 720.0);
        st.fit_to_viewport();
        let anchor = Vec2::new(913.0, 412.0);
        let initial_vid = st.screen_to_video(anchor);
        for &tenths in AEGISUB_ZOOM_TENTHS {
            st.zoom_around_point(tenths_to_zoom_factor(tenths), anchor);
            let cur_vid = st.screen_to_video(anchor);
            assert!(
                (cur_vid.x - initial_vid.x).abs() < 1e-6
                    && (cur_vid.y - initial_vid.y).abs() < 1e-6,
                "anchor drifted at {tenths} tenths: {initial_vid:?} -> {cur_vid:?}"
            );
        }
        assert!((st.zoom - 1.0).abs() < 1e-12);
    }

    #[test]
    fn w16_min_zoom_is_25_percent_and_excludes_12_5() {
        assert!((MIN_ZOOM_FACTOR - 0.25).abs() < f64::EPSILON);
        assert_eq!(MIN_ZOOM_TENTHS, 250);
        assert_eq!(
            AEGISUB_ZOOM_PERCENTAGES,
            &[25.0, 37.5, 50.0, 62.5, 75.0, 87.5, 100.0]
        );
        assert_eq!(AEGISUB_ZOOM_TENTHS, &[250, 375, 500, 750, 1000]);
        assert!(!AEGISUB_ZOOM_TENTHS.contains(&125));
        assert_eq!(step_zoom_tenths(250, false), 250);
        assert_eq!(zoom_factor_to_tenths(0.125), 250);

        let mut st = VideoDisplayState::new(1920.0, 1080.0, 1280.0, 720.0);
        st.zoom_around_point(0.125, Vec2::new(640.0, 360.0));
        assert!((st.zoom - 0.25).abs() < f64::EPSILON);
    }

    #[test]
    fn w14_to_visual_coord_transform_handles_sar_override_and_90deg_rotation() {
        // 1) Non-1:1 SAR (1.5): rendered rect is wider in X than raw video pixels.
        let mut st_sar = VideoDisplayState::new(1920.0, 1080.0, 1920.0, 1080.0);
        st_sar.sar = 1.5;
        st_sar.zoom = 1.0;
        let ct_sar = st_sar.to_visual_coord_transform(1920.0, 1080.0);
        let rect_sar = st_sar.video_rect();
        assert!(
            (ct_sar.script_to_screen(Vec2::new(1920.0, 1080.0)).x - (rect_sar.x + rect_sar.w))
                .abs()
                < 1e-6
        );
        assert!(
            (ct_sar.script_to_screen(Vec2::new(1920.0, 1080.0)).y - (rect_sar.y + rect_sar.h))
                .abs()
                < 1e-6
        );

        // 2) Forced 4:3 aspect override on 16:9 storage resolution.
        let mut st_43 = VideoDisplayState::new(1920.0, 1080.0, 1920.0, 1080.0);
        st_43.aspect_mode = AspectRatioMode::Fullscreen4x3;
        st_43.zoom = 1.0;
        let ct_43 = st_43.to_visual_coord_transform(1920.0, 1080.0);
        let rect_43 = st_43.video_rect();
        assert!(
            (ct_43.script_to_screen(Vec2::new(1920.0, 1080.0)).x - (rect_43.x + rect_43.w)).abs()
                < 1e-6
        );
        assert!(
            (ct_43.script_to_screen(Vec2::new(1920.0, 1080.0)).y - (rect_43.y + rect_43.h)).abs()
                < 1e-6
        );

        // 3) 90-degree rotation swaps display width/height while script PlayRes maps onto rotated rect.
        let mut st_rot = VideoDisplayState::new(1920.0, 1080.0, 1080.0, 1920.0);
        st_rot.rotation = Rotation::Deg90;
        st_rot.zoom = 1.0;
        let ct_rot = st_rot.to_visual_coord_transform(1080.0, 1920.0);
        let rect_rot = st_rot.video_rect();
        assert!(
            (ct_rot.script_to_screen(Vec2::new(1080.0, 1920.0)).x - (rect_rot.x + rect_rot.w))
                .abs()
                < 1e-6
        );
        assert!(
            (ct_rot.script_to_screen(Vec2::new(1080.0, 1920.0)).y - (rect_rot.y + rect_rot.h))
                .abs()
                < 1e-6
        );
    }

    #[test]
    fn w17_fixed_zoom_logical_dips_match_across_dpi_scales() {
        for dpi in [1.0_f64, 1.5, 2.0] {
            let mut st_375 = VideoDisplayState::new(1920.0, 1080.0, 1280.0, 800.0);
            st_375.dpi_scale = dpi;
            st_375.zoom = 0.375;
            let r_375 = st_375.video_rect();
            assert!(
                (r_375.w - 720.0).abs() < 1e-6 && (r_375.h - 405.0).abs() < 1e-6,
                "dpi={dpi}: 37.5% of 1920x1080 must be 720x405 logical DIPs, got {}x{}",
                r_375.w,
                r_375.h
            );

            let mut st_100 = VideoDisplayState::new(1920.0, 1080.0, 1280.0, 800.0);
            st_100.dpi_scale = dpi;
            st_100.zoom = MAX_ZOOM_FACTOR;
            let r_100 = st_100.video_rect();
            assert!(
                (r_100.w - 1920.0).abs() < 1e-6 && (r_100.h - 1080.0).abs() < 1e-6,
                "dpi={dpi}: 100% must stay 1920x1080 logical DIPs, got {}x{}",
                r_100.w,
                r_100.h
            );

            let mut st_fit = VideoDisplayState::new(1920.0, 1080.0, 960.0, 600.0);
            st_fit.dpi_scale = dpi;
            st_fit.fit_to_viewport();
            let r_fit = st_fit.video_rect();
            assert!(
                (r_fit.w - 960.0).abs() < 1e-6 && (r_fit.h - 540.0).abs() < 1e-6,
                "dpi={dpi}: fit must stay 960x540 logical DIPs, got {}x{}",
                r_fit.w,
                r_fit.h
            );
        }
    }
}
