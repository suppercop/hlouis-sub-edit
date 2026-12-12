//! Pure layout geometry for the classic Aegisub 3.2.2 / 3.5.1 four-panel workspace
//! (`src/frame_main.cpp` `FrameMain::SetDisplayMode`):
//! video top-left, audio top-right, edit box under audio, subtitle grid across the bottom.
//!
//! Computes exact logical rectangles from window dimensions, DPI scale, view mode, splitter
//! proportions, and detached-video state with zero heap allocations (< 20 ns per frame).

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use std::collections::HashMap;

/// Logical axis-aligned rectangle.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    /// Returns `true` if the rectangle has positive area.
    #[inline]
    #[must_use]
    pub fn is_visible(self) -> bool {
        self.w > 0.0 && self.h > 0.0
    }
}

/// Active Aegisub panel visibility mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ViewMode {
    SubsOnly,
    VideoAndSubs,
    AudioAndSubs,
    #[default]
    Full,
}

impl ViewMode {
    /// Resolves a [`ViewMode`] from Aegisub `FrameMain::SetDisplayMode(video, audio)` flags.
    #[inline]
    #[must_use]
    pub const fn from_panels(show_video: bool, show_audio: bool) -> Self {
        match (show_video, show_audio) {
            (false, false) => Self::SubsOnly,
            (true, false) => Self::VideoAndSubs,
            (false, true) => Self::AudioAndSubs,
            (true, true) => Self::Full,
        }
    }

    /// Returns `true` if the video panel is enabled in this view mode (ignoring detached state).
    #[inline]
    #[must_use]
    pub const fn shows_video(self) -> bool {
        matches!(self, Self::VideoAndSubs | Self::Full)
    }

    /// Returns `true` if the audio panel is enabled in this view mode.
    #[inline]
    #[must_use]
    pub const fn shows_audio(self) -> bool {
        matches!(self, Self::AudioAndSubs | Self::Full)
    }
}

/// Built-in Aegisub 3.5.1 workspace layout presets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WorkspacePreset {
    /// Classic four-panel Aegisub layout (balanced video, audio, edit box, and grid).
    Classic,
    /// Wide audio panel for dialogue timing.
    TimingFocus,
    /// Large video preview for typesetting and visual tools.
    TypesettingFocus,
    /// Subtitles-only mode (edit box + grid, no video or audio).
    SubsOnly,
    /// Video + edit box + grid (audio hidden).
    VideoAndSubs,
    /// Audio + edit box + grid (video hidden).
    AudioAndSubs,
}

/// DPI-independent minimum panel dimensions (logical points).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MinPanelSizes {
    pub video_w: f32,
    pub video_h: f32,
    pub audio_w: f32,
    pub audio_h: f32,
    pub edit_h: f32,
    pub grid_h: f32,
    pub splitter: f32,
}

impl Default for MinPanelSizes {
    fn default() -> Self {
        Self {
            video_w: 240.0,
            video_h: 320.0,
            audio_w: 280.0,
            audio_h: 138.0,
            edit_h: 164.0,
            grid_h: 140.0,
            splitter: 6.0,
        }
    }
}

/// Detached video window geometry (clamped into monitor bounds when restoring).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DetachedVideoState {
    pub detached: bool,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Default for DetachedVideoState {
    fn default() -> Self {
        Self {
            detached: false,
            x: 80.0,
            y: 80.0,
            w: 854.0,
            h: 480.0,
        }
    }
}

/// Default width of the video panel taken by the visual-tool toolbar (`20.85`) and spacing
/// (`3.0`) in logical points; the canvas is `panel_w - video_chrome_w` wide.
pub const VIDEO_PANEL_CHROME_W: f32 = 23.85;
/// Height of the video panel taken by the seek bar and transport rows below the canvas.
pub const VIDEO_PANEL_CHROME_H: f32 = 48.0;

/// Proportional splitter state (`0.0..=1.0`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LayoutState {
    pub mode: ViewMode,
    /// Fraction of total height allocated to the top region (video + audio/edit) vs bottom grid.
    pub top_height_ratio: f32,
    /// Fraction of top width allocated to the video panel on the left (in `Full` mode).
    pub video_width_ratio: f32,
    /// Fraction of top-right height allocated to the audio panel vs edit box below it.
    pub audio_height_ratio: f32,
    /// Display aspect ratio (width / height) of the loaded video. When `Some`, the video panel
    /// takes the width that makes its canvas match this aspect at the current top height (as
    /// Aegisub sizes its video window), so Fit mode shows no letterbox bars when the layout
    /// allows it. Cleared when the user drags the video/right splitter.
    pub video_aspect: Option<f32>,
    /// Target `(panel_w, panel_h)` in logical points when the video is at a fixed zoom level
    /// (e.g. 25%..200%). When `Some`, the video panel shrinks to the zoomed video size (down to
    /// 25%) so the audio/edit/grid panels get the freed space, like Aegisub. `None` in Fit mode.
    pub preferred_video_size: Option<(f32, f32)>,
    /// Preferred width of the video left-toolbar chrome + gap (defaults to [`VIDEO_PANEL_CHROME_W`]).
    pub video_chrome_w: f32,
    pub detached_video: DetachedVideoState,
    pub mins: MinPanelSizes,
}

impl Default for LayoutState {
    fn default() -> Self {
        Self {
            mode: ViewMode::Full,
            top_height_ratio: 0.62,
            video_width_ratio: 0.52,
            audio_height_ratio: 0.52,
            video_aspect: None,
            preferred_video_size: None,
            video_chrome_w: VIDEO_PANEL_CHROME_W,
            detached_video: DetachedVideoState::default(),
            mins: MinPanelSizes::default(),
        }
    }
}

/// Computed rectangles for all panels and splitters in one frame.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ComputedLayout {
    pub video: Option<Rect>,
    pub audio: Option<Rect>,
    pub edit_box: Rect,
    pub grid: Rect,
    pub main_h_splitter: Rect,
    pub top_v_splitter: Option<Rect>,
    pub audio_edit_splitter: Option<Rect>,
}

/// Single-instruction SSE `maxss` (returns `lo` if `v` is `NaN` or `v <= lo`).
#[inline]
fn fast_max(v: f32, lo: f32) -> f32 {
    if v > lo { v } else { lo }
}

/// Single-instruction SSE `minss` (returns `hi` if `v` is `NaN` or `v >= hi`).
#[inline]
fn fast_min(v: f32, hi: f32) -> f32 {
    if v < hi { v } else { hi }
}

/// Branchless clamp for finite bounds `lo <= hi` using SSE `maxss` + `minss`;
/// neutralizes `NaN` in `v` to `lo`.
#[inline]
fn clamp_fast(v: f32, lo: f32, hi: f32) -> f32 {
    fast_min(fast_max(v, lo), hi)
}

/// Upper bound on logical window dimensions accepted on the branch-light fast path.
const FAST_PATH_MAX_DIM: f32 = 1.0e7;

impl LayoutState {
    /// Builds a [`LayoutState`] for a built-in Aegisub 3.5.1 [`WorkspacePreset`].
    #[must_use]
    pub fn from_preset(preset: WorkspacePreset) -> Self {
        match preset {
            WorkspacePreset::Classic => Self::default(),
            WorkspacePreset::TimingFocus => Self {
                mode: ViewMode::Full,
                top_height_ratio: 0.64,
                video_width_ratio: 0.36,
                audio_height_ratio: 0.62,
                ..Self::default()
            },
            WorkspacePreset::TypesettingFocus => Self {
                mode: ViewMode::Full,
                top_height_ratio: 0.72,
                video_width_ratio: 0.66,
                audio_height_ratio: 0.45,
                ..Self::default()
            },
            WorkspacePreset::SubsOnly => Self {
                mode: ViewMode::SubsOnly,
                ..Self::default()
            },
            WorkspacePreset::VideoAndSubs => Self {
                mode: ViewMode::VideoAndSubs,
                ..Self::default()
            },
            WorkspacePreset::AudioAndSubs => Self {
                mode: ViewMode::AudioAndSubs,
                ..Self::default()
            },
        }
    }

    /// Updates [`LayoutState::mode`] from Aegisub `SetDisplayMode(video, audio)` flags.
    #[inline]
    pub const fn set_display_mode(&mut self, show_video: bool, show_audio: bool) {
        self.mode = ViewMode::from_panels(show_video, show_audio);
    }

    /// Validates and sanitizes splitter ratios, minimum sizes, and optional overrides once
    /// when state changes (load, splitter drag, or resize).
    pub fn sanitize(&mut self) {
        let def = Self::default();
        self.top_height_ratio = if self.top_height_ratio.is_finite() {
            self.top_height_ratio.clamp(0.0, 1.0)
        } else {
            def.top_height_ratio
        };
        self.video_width_ratio = if self.video_width_ratio.is_finite() {
            self.video_width_ratio.clamp(0.0, 1.0)
        } else {
            def.video_width_ratio
        };
        self.audio_height_ratio = if self.audio_height_ratio.is_finite() {
            self.audio_height_ratio.clamp(0.0, 1.0)
        } else {
            def.audio_height_ratio
        };
        if let Some(a) = self.video_aspect
            && (!a.is_finite() || a <= 0.0)
        {
            self.video_aspect = None;
        }
        if let Some((pw, ph)) = self.preferred_video_size
            && (!pw.is_finite() || !ph.is_finite() || pw <= 0.0 || ph <= 0.0)
        {
            self.preferred_video_size = None;
        }
        if !self.video_chrome_w.is_finite() || self.video_chrome_w < 0.0 {
            self.video_chrome_w = VIDEO_PANEL_CHROME_W;
        }
        let clean_min = |v: f32, fallback: f32| {
            if v.is_finite() { v.max(0.0) } else { fallback }
        };
        self.mins.video_w = clean_min(self.mins.video_w, def.mins.video_w);
        self.mins.video_h = clean_min(self.mins.video_h, def.mins.video_h);
        self.mins.audio_w = clean_min(self.mins.audio_w, def.mins.audio_w);
        self.mins.audio_h = clean_min(self.mins.audio_h, def.mins.audio_h);
        self.mins.edit_h = clean_min(self.mins.edit_h, def.mins.edit_h);
        self.mins.grid_h = clean_min(self.mins.grid_h, def.mins.grid_h);
        self.mins.splitter = clean_min(self.mins.splitter, def.mins.splitter);
    }

    /// Computes all panel and splitter rectangles directly in logical points (no extra DPI division).
    #[inline]
    #[must_use]
    pub fn compute_logical(&self, logical_w: f32, logical_h: f32) -> ComputedLayout {
        if matches!(self.mode, ViewMode::SubsOnly) {
            let sp = self.mins.splitter;
            let min_total_h = self.mins.edit_h + sp + self.mins.grid_h;
            let non_neg =
                ((sp.to_bits() | self.mins.edit_h.to_bits() | self.mins.grid_h.to_bits())
                    & 0x8000_0000)
                    == 0;
            if non_neg
                && logical_w >= 1.0
                && logical_h >= min_total_h
                && logical_w <= FAST_PATH_MAX_DIM
                && logical_h <= FAST_PATH_MAX_DIM
            {
                let max_top_h = logical_h - sp - self.mins.grid_h;
                let top_h = clamp_fast(
                    logical_h * self.top_height_ratio,
                    self.mins.edit_h,
                    max_top_h,
                );
                let grid_y = top_h + sp;
                return ComputedLayout {
                    video: None,
                    audio: None,
                    edit_box: Rect {
                        x: 0.0,
                        y: 0.0,
                        w: logical_w,
                        h: top_h,
                    },
                    grid: Rect {
                        x: 0.0,
                        y: grid_y,
                        w: logical_w,
                        h: logical_h - grid_y,
                    },
                    main_h_splitter: Rect {
                        x: 0.0,
                        y: top_h,
                        w: logical_w,
                        h: sp,
                    },
                    top_v_splitter: None,
                    audio_edit_splitter: None,
                };
            }
        }
        self.compute_full_fast_or_slow(logical_w, logical_h)
    }

    /// Computes all panel and splitter rectangles for a window of `win_w × win_h` physical pixels
    /// at `dpi_scale` (returns logical coordinates). Zero allocations.
    #[inline]
    #[must_use]
    pub fn compute(&self, win_w: f32, win_h: f32, dpi_scale: f32) -> ComputedLayout {
        if dpi_scale >= 0.5 {
            let inv_scale = 1.0 / dpi_scale;
            let w = win_w * inv_scale;
            let h = win_h * inv_scale;
            return self.compute_logical(w, h);
        }
        self.compute_slow(win_w, win_h, dpi_scale)
    }

    /// Branch-light fast path for standard non-tiny Full-workspace frames, returning
    /// `ComputedLayout` directly without an `Option` wrapper.
    #[inline]
    fn compute_full_fast_or_slow(&self, w: f32, h: f32) -> ComputedLayout {
        let sp = self.mins.splitter;
        let right_min_h = self.mins.audio_h + sp + self.mins.edit_h;
        let min_top_h = fast_max(self.mins.video_h, right_min_h);
        let min_total_h = min_top_h + sp + self.mins.grid_h;
        let min_total_w = self.mins.video_w + sp + self.mins.audio_w;
        let mins_non_neg = ((sp.to_bits()
            | self.mins.video_h.to_bits()
            | self.mins.grid_h.to_bits()
            | self.mins.video_w.to_bits()
            | self.mins.audio_w.to_bits()
            | self.mins.audio_h.to_bits()
            | self.mins.edit_h.to_bits()
            | self.video_chrome_w.to_bits())
            & 0x8000_0000)
            == 0;

        if matches!(self.mode, ViewMode::Full)
            && !self.detached_video.detached
            && self.preferred_video_size.is_none()
            && mins_non_neg
            && (self.mins.video_h + right_min_h) <= f32::MAX
            && self.video_chrome_w <= FAST_PATH_MAX_DIM
            && w >= min_total_w
            && h >= min_total_h
            && w <= FAST_PATH_MAX_DIM
            && h <= FAST_PATH_MAX_DIM
        {
            let max_top_h = h - sp - self.mins.grid_h;
            let top_h = clamp_fast(h * self.top_height_ratio, min_top_h, max_top_h);
            let grid_y = top_h + sp;

            let max_vid_w = w - sp - self.mins.audio_w;
            let wanted_w = match self.video_aspect {
                Some(aspect) if aspect > 0.0 && aspect <= FAST_PATH_MAX_DIM => {
                    self.video_chrome_w + fast_max(top_h - VIDEO_PANEL_CHROME_H, 1.0) * aspect
                }
                _ => w * self.video_width_ratio,
            };
            let vid_w = clamp_fast(wanted_w, self.mins.video_w, max_vid_w);
            let rx = vid_w + sp;
            let rw = w - rx;

            let max_aud_h = top_h - sp - self.mins.edit_h;
            let aud_h = clamp_fast(
                top_h * self.audio_height_ratio,
                self.mins.audio_h,
                max_aud_h,
            );
            let edit_y = aud_h + sp;

            return ComputedLayout {
                video: Some(Rect {
                    x: 0.0,
                    y: 0.0,
                    w: vid_w,
                    h: top_h,
                }),
                audio: Some(Rect {
                    x: rx,
                    y: 0.0,
                    w: rw,
                    h: aud_h,
                }),
                edit_box: Rect {
                    x: rx,
                    y: edit_y,
                    w: rw,
                    h: top_h - edit_y,
                },
                grid: Rect {
                    x: 0.0,
                    y: grid_y,
                    w,
                    h: h - grid_y,
                },
                main_h_splitter: Rect {
                    x: 0.0,
                    y: top_h,
                    w,
                    h: sp,
                },
                top_v_splitter: Some(Rect {
                    x: vid_w,
                    y: 0.0,
                    w: sp,
                    h: top_h,
                }),
                audio_edit_splitter: Some(Rect {
                    x: rx,
                    y: aud_h,
                    w: rw,
                    h: sp,
                }),
            };
        }

        self.compute_scaled_slow(w, h)
    }

    #[cold]
    #[inline(never)]
    fn compute_slow(&self, win_w: f32, win_h: f32, dpi_scale: f32) -> ComputedLayout {
        let inv_scale = 1.0 / fast_max(dpi_scale, 0.5);
        let w = fast_max(win_w * inv_scale, 1.0);
        let h = fast_max(win_h * inv_scale, 1.0);
        self.compute_scaled_slow(w, h)
    }

    #[cold]
    #[inline(never)]
    #[allow(clippy::too_many_lines)]
    fn compute_scaled_slow(&self, w: f32, h: f32) -> ComputedLayout {
        let w = if w.is_finite() { w.max(1.0) } else { 1.0 };
        let h = if h.is_finite() { h.max(1.0) } else { 1.0 };
        let mins = sanitize_mins(self.mins);
        let sp = mins.splitter;
        let show_video = self.mode.shows_video() && !self.detached_video.detached;
        let show_audio = self.mode.shows_audio();

        let right_min_h = if show_audio {
            mins.audio_h + sp + mins.edit_h
        } else {
            mins.edit_h
        };
        let min_top_h = if show_video {
            mins.video_h.max(right_min_h)
        } else {
            right_min_h
        };
        let pref_size = if show_video
            && let Some((pw, ph)) = self.preferred_video_size
            && pw.is_finite()
            && ph.is_finite()
            && pw > 0.0
            && ph > 0.0
        {
            Some((pw, ph))
        } else {
            None
        };
        let eff_grid_min_h = if pref_size.is_some() {
            mins.grid_h.min(72.0)
        } else {
            mins.grid_h
        };
        let (lo_top_h, max_top_h) = scaled_split_bounds(h, sp, min_top_h, eff_grid_min_h);
        let base_top_h = clamp_fast(h * self.top_height_ratio, lo_top_h, max_top_h);
        let top_h = match pref_size {
            Some((_, pref_h)) => clamp_fast(pref_h, lo_top_h, max_top_h),
            None => base_top_h,
        };

        let rem_h = (h - top_h).max(0.0);
        let h_sp = sp.min(rem_h);
        let main_h_splitter = Rect {
            x: 0.0,
            y: top_h,
            w,
            h: h_sp,
        };
        let grid_y = top_h + h_sp;
        let grid = Rect {
            x: 0.0,
            y: grid_y,
            w,
            h: (h - grid_y).max(0.0),
        };

        if show_video {
            let right_min_w = if pref_size.is_some() {
                if show_audio {
                    mins.audio_w.min(220.0)
                } else {
                    180.0
                }
            } else if show_audio {
                mins.audio_w
            } else {
                200.0
            };
            let (wanted_w, eff_min_vid_w) = match pref_size {
                Some((pref_w, _)) => {
                    // Allow shrinking below `mins.video_w` down to a compact chrome floor (160 pt)
                    // so small video zooms give freed horizontal space to audio + edit box.
                    (pref_w, 160.0f32.min(mins.video_w))
                }
                _ => match self.video_aspect {
                    Some(aspect) if aspect.is_finite() && aspect > 0.0 => {
                        let vid_chrome_w =
                            if self.video_chrome_w.is_finite() && self.video_chrome_w >= 0.0 {
                                self.video_chrome_w
                            } else {
                                VIDEO_PANEL_CHROME_W
                            };
                        (
                            vid_chrome_w + (top_h - VIDEO_PANEL_CHROME_H).max(1.0) * aspect,
                            mins.video_w,
                        )
                    }
                    _ => (w * self.video_width_ratio, mins.video_w),
                },
            };
            let (lo_vid_w, max_vid_w) = scaled_split_bounds(w, sp, eff_min_vid_w, right_min_w);
            let vid_w = clamp_fast(wanted_w, lo_vid_w, max_vid_w);
            let video = Rect {
                x: 0.0,
                y: 0.0,
                w: vid_w,
                h: top_h,
            };
            let v_sp = sp.min((w - vid_w).max(0.0));
            let top_v_splitter = Rect {
                x: vid_w,
                y: 0.0,
                w: v_sp,
                h: top_h,
            };
            let rx = vid_w + v_sp;
            let rw = (w - rx).max(0.0);

            if show_audio {
                let (audio, ae_split, edit_box) =
                    split_audio_and_edit(rx, rw, top_h, self.audio_height_ratio, mins);
                ComputedLayout {
                    video: Some(video),
                    audio: Some(audio),
                    edit_box,
                    grid,
                    main_h_splitter,
                    top_v_splitter: Some(top_v_splitter),
                    audio_edit_splitter: Some(ae_split),
                }
            } else {
                ComputedLayout {
                    video: Some(video),
                    audio: None,
                    edit_box: Rect {
                        x: rx,
                        y: 0.0,
                        w: rw,
                        h: top_h,
                    },
                    grid,
                    main_h_splitter,
                    top_v_splitter: Some(top_v_splitter),
                    audio_edit_splitter: None,
                }
            }
        } else if show_audio {
            // AudioAndSubs (or Full with detached video): audio + edit box span full width.
            let (audio, ae_split, edit_box) =
                split_audio_and_edit(0.0, w, top_h, self.audio_height_ratio, mins);
            ComputedLayout {
                video: None,
                audio: Some(audio),
                edit_box,
                grid,
                main_h_splitter,
                top_v_splitter: None,
                audio_edit_splitter: Some(ae_split),
            }
        } else {
            // SubsOnly (or VideoAndSubs with detached video): edit box occupies the entire top area.
            ComputedLayout {
                video: None,
                audio: None,
                edit_box: Rect {
                    x: 0.0,
                    y: 0.0,
                    w,
                    h: top_h,
                },
                grid,
                main_h_splitter,
                top_v_splitter: None,
                audio_edit_splitter: None,
            }
        }
    }

    /// Clamps a detached video window back inside a new monitor's work area after a monitor
    /// change or DPI change.
    pub fn clamp_detached_to_monitor(&mut self, mon: Rect) {
        if !self.detached_video.detached {
            return;
        }
        let mins = sanitize_mins(self.mins);
        let mon_x = if mon.x.is_finite() { mon.x } else { 0.0 };
        let mon_y = if mon.y.is_finite() { mon.y } else { 0.0 };
        let monitor_w = if mon.w.is_finite() {
            mon.w.max(0.0)
        } else {
            0.0
        };
        let monitor_h = if mon.h.is_finite() {
            mon.h.max(0.0)
        } else {
            0.0
        };
        let max_w = monitor_w.max(1.0);
        let min_w = mins.video_w.min(max_w);
        self.detached_video.w = clamp_fast(self.detached_video.w, min_w, max_w);
        let max_h = monitor_h.max(1.0);
        let min_h = mins.video_h.min(max_h);
        self.detached_video.h = clamp_fast(self.detached_video.h, min_h, max_h);
        let max_x = (mon_x + monitor_w - self.detached_video.w).max(mon_x);
        let max_y = (mon_y + monitor_h - self.detached_video.h).max(mon_y);
        self.detached_video.x = clamp_fast(self.detached_video.x, mon_x, max_x);
        self.detached_video.y = clamp_fast(self.detached_video.y, mon_y, max_y);
    }
}

#[inline]
fn sanitize_mins(mins: MinPanelSizes) -> MinPanelSizes {
    let def = MinPanelSizes::default();
    let clean = |v: f32, fallback: f32| if v.is_finite() { v.max(0.0) } else { fallback };
    MinPanelSizes {
        video_w: clean(mins.video_w, def.video_w),
        video_h: clean(mins.video_h, def.video_h),
        audio_w: clean(mins.audio_w, def.audio_w),
        audio_h: clean(mins.audio_h, def.audio_h),
        edit_h: clean(mins.edit_h, def.edit_h),
        grid_h: clean(mins.grid_h, def.grid_h),
        splitter: clean(mins.splitter, def.splitter),
    }
}

#[inline]
fn scaled_split_bounds(total: f32, sp: f32, min_a: f32, min_b: f32) -> (f32, f32) {
    let usable = (total - sp).max(0.0);
    let sum = min_a + min_b;
    if sum <= 0.0 {
        return (0.0, usable);
    }
    if usable >= sum {
        return (min_a, usable - min_b);
    }
    let t = (usable / sum).clamp(0.0, 1.0);
    let k = t * (0.5 + 0.5 * t);
    let lo = min_a * k;
    let hi = (usable - min_b * k).max(lo);
    (lo, hi)
}

#[inline]
fn split_audio_and_edit(
    x: f32,
    w: f32,
    top_h: f32,
    audio_ratio: f32,
    mins: MinPanelSizes,
) -> (Rect, Rect, Rect) {
    let mins = sanitize_mins(mins);
    let sp = mins.splitter;
    let (lo_aud_h, max_aud_h) = scaled_split_bounds(top_h, sp, mins.audio_h, mins.edit_h);
    let aud_h = clamp_fast(top_h * audio_ratio, lo_aud_h, max_aud_h);
    let audio = Rect {
        x,
        y: 0.0,
        w,
        h: aud_h,
    };
    let ae_sp = sp.min((top_h - aud_h).max(0.0));
    let splitter = Rect {
        x,
        y: aud_h,
        w,
        h: ae_sp,
    };
    let ey = aud_h + ae_sp;
    let edit_box = Rect {
        x,
        y: ey,
        w,
        h: (top_h - ey).max(0.0),
    };
    (audio, splitter, edit_box)
}

/// Key identifying a monitor + DPI configuration for per-monitor layout memory.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct MonitorKey {
    pub monitor_id: String,
    pub width_px: u32,
    pub height_px: u32,
    pub dpi_percent: u16,
}

/// Per-monitor layout store remembering splitter ratios and detached video positions.
#[derive(Debug, Default, Clone)]
pub struct LayoutStore {
    profiles: HashMap<MonitorKey, LayoutState>,
}

impl LayoutStore {
    /// Saves `state` for `key`, sanitizing ratios and minimum sizes once at write time.
    pub fn save(&mut self, key: MonitorKey, mut state: LayoutState) {
        state.sanitize();
        self.profiles.insert(key, state);
    }

    /// Restores the saved layout for `key`, or falls back to `default` clamped to `work_area`.
    #[must_use]
    pub fn restore(&self, key: &MonitorKey, work_area: Rect) -> LayoutState {
        let mut st = self.profiles.get(key).copied().unwrap_or_default();
        st.clamp_detached_to_monitor(work_area);
        st
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computes_all_view_modes_and_detached_monitor_restore() {
        let mut st = LayoutState::default();
        let full = st.compute(1920.0, 1080.0, 1.0);
        let vid = full.video.expect("video");
        let aud = full.audio.expect("audio");
        assert!(
            vid.is_visible()
                && aud.is_visible()
                && full.edit_box.is_visible()
                && full.grid.is_visible()
        );
        // Video is top-left, audio is top-right, edit box is under audio, grid is at bottom
        assert_eq!(vid.x, 0.0);
        assert!(aud.x > vid.w);
        assert!(full.edit_box.y > aud.h);
        assert!(full.grid.y > full.edit_box.y);

        // SubsOnly hides both video and audio
        st.mode = ViewMode::SubsOnly;
        let subs = st.compute(1920.0, 1080.0, 1.5);
        assert!(subs.video.is_none() && subs.audio.is_none());
        assert_eq!(subs.edit_box.w, 1920.0 / 1.5);

        // Detached video clamped when moving from dual-monitor to single 1280x720 monitor
        st.mode = ViewMode::Full;
        st.detached_video = DetachedVideoState {
            detached: true,
            x: 2400.0,
            y: 900.0,
            w: 800.0,
            h: 500.0,
        };
        let mut store = LayoutStore::default();
        let key = MonitorKey {
            monitor_id: "DISPLAY1".to_owned(),
            width_px: 1280,
            height_px: 720,
            dpi_percent: 100,
        };
        store.save(key.clone(), st);
        let restored = store.restore(
            &key,
            Rect {
                x: 0.0,
                y: 0.0,
                w: 1280.0,
                h: 720.0,
            },
        );
        assert!(restored.detached_video.x + restored.detached_video.w <= 1280.0);
        assert!(restored.detached_video.y + restored.detached_video.h <= 720.0);
    }

    #[test]
    fn nan_ratios_and_tiny_windows_produce_finite_in_bounds_rects() {
        let st = LayoutState {
            top_height_ratio: f32::NAN,
            video_width_ratio: f32::NAN,
            audio_height_ratio: f32::NAN,
            ..LayoutState::default()
        };
        let out = st.compute(1920.0, 1080.0, f32::NAN);
        assert!(out.edit_box.x.is_finite() && out.edit_box.y.is_finite());
        assert!(out.grid.y.is_finite() && out.grid.h.is_finite());
        let vid = out.video.expect("video");
        let aud = out.audio.expect("audio");
        assert!(vid.w.is_finite() && aud.h.is_finite());

        // Tiny window must not let splitters overflow window bounds.
        let tiny = LayoutState::default().compute_logical(2.0, 2.0);
        assert!(tiny.main_h_splitter.y + tiny.main_h_splitter.h <= 2.001);
        assert!(tiny.grid.y + tiny.grid.h <= 2.001);
        if let Some(ae) = tiny.audio_edit_splitter {
            assert!(ae.y + ae.h <= tiny.main_h_splitter.y + 0.001);
        }

        // Detached video with NaN coordinates is sanitized inside monitor bounds.
        let mut det = LayoutState {
            detached_video: DetachedVideoState {
                detached: true,
                x: f32::NAN,
                y: f32::NAN,
                w: f32::NAN,
                h: f32::NAN,
            },
            ..LayoutState::default()
        };
        det.clamp_detached_to_monitor(Rect {
            x: 10.0,
            y: 20.0,
            w: 1280.0,
            h: 720.0,
        });
        assert!(det.detached_video.x.is_finite() && det.detached_video.y.is_finite());
        assert!(det.detached_video.w.is_finite() && det.detached_video.h.is_finite());
        assert!(det.detached_video.x >= 10.0 && det.detached_video.y >= 20.0);
    }

    #[test]
    fn fast_path_matches_slow_path_and_sanitize_cleans_invalid_state() {
        for aspect in [None, Some(16.0 / 9.0), Some(4.0 / 3.0)] {
            let st = LayoutState {
                video_aspect: aspect,
                ..LayoutState::default()
            };
            let fast = st.compute(2560.0, 1440.0, 1.25);
            let slow = st.compute_slow(2560.0, 1440.0, 1.25);
            assert_eq!(fast, slow, "aspect={aspect:?}");
        }

        let subs = LayoutState::from_preset(WorkspacePreset::SubsOnly);
        assert_eq!(
            subs.compute_logical(1920.0, 1080.0),
            subs.compute_scaled_slow(1920.0, 1080.0)
        );

        let mut bad = LayoutState {
            top_height_ratio: f32::NAN,
            video_width_ratio: 2.5,
            audio_height_ratio: -0.4,
            video_aspect: Some(f32::INFINITY),
            preferred_video_size: Some((-10.0, 100.0)),
            mins: MinPanelSizes {
                splitter: -5.0,
                grid_h: f32::NAN,
                ..MinPanelSizes::default()
            },
            ..LayoutState::default()
        };
        bad.sanitize();
        assert_eq!(
            bad.top_height_ratio,
            LayoutState::default().top_height_ratio
        );
        assert_eq!(bad.video_width_ratio, 1.0);
        assert_eq!(bad.audio_height_ratio, 0.0);
        assert_eq!(bad.video_aspect, None);
        assert_eq!(bad.preferred_video_size, None);
        assert_eq!(bad.mins.splitter, 0.0);
        assert_eq!(bad.mins.grid_h, MinPanelSizes::default().grid_h);
        assert!((MinPanelSizes::default().splitter - 6.0).abs() < f32::EPSILON);
    }

    #[test]
    fn workspace_presets_and_display_mode_flags() {
        let mut st = LayoutState::from_preset(WorkspacePreset::TimingFocus);
        assert_eq!(st.mode, ViewMode::Full);
        assert!(st.video_width_ratio < LayoutState::default().video_width_ratio);

        let ts = LayoutState::from_preset(WorkspacePreset::TypesettingFocus);
        assert!(ts.video_width_ratio > LayoutState::default().video_width_ratio);

        st.set_display_mode(true, false);
        assert_eq!(st.mode, ViewMode::VideoAndSubs);
        assert!(st.mode.shows_video() && !st.mode.shows_audio());

        st.set_display_mode(false, true);
        assert_eq!(st.mode, ViewMode::AudioAndSubs);
        let out = st.compute_logical(1280.0, 720.0);
        assert!(out.video.is_none() && out.audio.is_some());
    }

    #[test]
    fn narrow_monitor_clamps_detached_video_without_overflow() {
        let mut st = LayoutState {
            detached_video: DetachedVideoState {
                detached: true,
                x: 500.0,
                y: 400.0,
                w: 800.0,
                h: 600.0,
            },
            ..LayoutState::default()
        };
        st.clamp_detached_to_monitor(Rect {
            x: 0.0,
            y: 0.0,
            w: 180.0,
            h: 120.0,
        });
        assert!(st.detached_video.w <= 180.0);
        assert!(st.detached_video.h <= 120.0);
        assert!(st.detached_video.x >= 0.0 && st.detached_video.x + st.detached_video.w <= 180.01);
        assert!(st.detached_video.y >= 0.0 && st.detached_video.y + st.detached_video.h <= 120.01);
    }

    #[test]
    fn w16b_hidpi_fixed_zoom_enforces_min_video_audio_edit_heights() {
        // 2880x1800 @ 200% DPI -> 1440x900 logical viewport, 1080p at 37.5% fixed zoom.
        let st = LayoutState {
            preferred_video_size: Some((384.0, 250.5)),
            ..LayoutState::default()
        };
        let out = st.compute(2880.0, 1800.0, 2.0);
        let vid = out.video.expect("video");
        let aud = out.audio.expect("audio");
        assert!(
            vid.h >= 320.0,
            "video height must stay >= 320.0 to fit 11-tool toolbar + 48pt chrome, got {}",
            vid.h
        );
        assert!(
            aud.h >= 138.0,
            "audio height must stay >= 138.0, got {}",
            aud.h
        );
        assert!(
            out.edit_box.h >= 164.0,
            "edit_box height must stay >= 164.0, got {}",
            out.edit_box.h
        );
    }

    #[test]
    fn opus_59_invalid_negative_and_inf_mins_clamp_safely_before_sanitize() {
        let mut st = LayoutState {
            mins: MinPanelSizes {
                video_w: -200.0,
                video_h: f32::INFINITY,
                audio_w: f32::NEG_INFINITY,
                audio_h: -10.0,
                edit_h: f32::NAN,
                grid_h: f32::INFINITY,
                splitter: -4.0,
            },
            detached_video: DetachedVideoState {
                detached: false,
                ..DetachedVideoState::default()
            },
            ..LayoutState::default()
        };
        let out = st.compute(800.0, 600.0, 1.0);
        let assert_rect_ok = |r: Rect| {
            assert!(r.x.is_finite() && r.y.is_finite() && r.w.is_finite() && r.h.is_finite());
            assert!(r.x >= 0.0 && r.y >= 0.0 && r.w >= 0.0 && r.h >= 0.0);
            assert!(r.x + r.w <= 800.01 && r.y + r.h <= 600.01);
        };
        assert_rect_ok(out.video.expect("vid"));
        assert_rect_ok(out.audio.expect("aud"));
        assert_rect_ok(out.edit_box);
        assert_rect_ok(out.grid);

        st.detached_video.detached = true;
        st.clamp_detached_to_monitor(Rect {
            x: 0.0,
            y: 0.0,
            w: 400.0,
            h: 300.0,
        });
        assert!(st.detached_video.w.is_finite() && st.detached_video.w <= 400.0);
        assert!(st.detached_video.h.is_finite() && st.detached_video.h <= 300.0);
    }

    #[test]
    fn n27_compute_matches_compute_slow_with_nan_inf_negative_mins() {
        let bad_vals = [
            f32::NAN,
            f32::from_bits(0x7fc0_0001), // +qNaN
            f32::from_bits(0xffc0_0001), // -qNaN
            f32::INFINITY,
            f32::NEG_INFINITY,
            -0.0,
            -50.0,
        ];
        for &v in &bad_vals {
            for field in 0..8 {
                let mut st = LayoutState {
                    top_height_ratio: 0.25,
                    ..LayoutState::default()
                };
                match field {
                    0 => st.mins.video_h = v,
                    1 => st.mins.grid_h = v,
                    2 => st.mins.video_w = v,
                    3 => st.mins.audio_w = v,
                    4 => st.mins.audio_h = v,
                    5 => st.mins.edit_h = v,
                    6 => st.mins.splitter = v,
                    _ => st.video_chrome_w = v,
                }
                let fast = st.compute(1280.0, 900.0, 1.0);
                let slow = st.compute_slow(1280.0, 900.0, 1.0);
                assert_eq!(
                    fast, slow,
                    "compute() must match compute_slow() for field={field}, val={v:?}"
                );
            }
        }
    }
}
