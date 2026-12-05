//! Windows display HDR detection (`IDXGIOutput6` + `DisplayConfig`) and adaptive
//! color-pipeline mode resolution.

#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use crate::ffi;
use render::HdrOutputMode;
use settings::HdrDisplayMode;
use std::time::{Duration, Instant};

const CACHE_TTL: Duration = Duration::from_millis(500);
const DEFAULT_SDR_WHITE_NITS: f32 = 203.0;
const DEFAULT_MAX_LUMINANCE_NITS: f32 = 1000.0;

/// Safe snapshot of the active monitor's HDR capability and calibrated luminance bounds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MonitorHdrInfo {
    pub monitor_key: isize,
    pub is_hdr_enabled: bool,
    pub sdr_white_nits: f32,
    pub max_luminance_nits: f32,
    pub min_luminance_nits: f32,
    pub max_full_frame_nits: f32,
    pub bits_per_color: u8,
}

impl Default for MonitorHdrInfo {
    fn default() -> Self {
        Self {
            monitor_key: 0,
            is_hdr_enabled: false,
            sdr_white_nits: DEFAULT_SDR_WHITE_NITS,
            max_luminance_nits: DEFAULT_MAX_LUMINANCE_NITS,
            min_luminance_nits: 0.0,
            max_full_frame_nits: 0.0,
            bits_per_color: 8,
        }
    }
}

impl MonitorHdrInfo {
    #[must_use]
    pub fn clamped_sdr_white_nits(self) -> f32 {
        if self.sdr_white_nits.is_finite() && self.sdr_white_nits > 0.0 {
            self.sdr_white_nits.clamp(40.0, 480.0)
        } else {
            DEFAULT_SDR_WHITE_NITS
        }
    }

    #[must_use]
    pub fn clamped_max_luminance_nits(self) -> f32 {
        if self.max_luminance_nits.is_finite() && self.max_luminance_nits >= 100.0 {
            self.max_luminance_nits.clamp(100.0, 10_000.0)
        } else {
            DEFAULT_MAX_LUMINANCE_NITS
        }
    }
}

/// Cached per-`HMONITOR` Windows HDR status that avoids redundant DXGI / `DisplayConfig`
/// queries on every frame while immediately invalidating when the window moves monitors.
#[derive(Debug, Default)]
pub struct MonitorHdrCache {
    cached: Option<(MonitorHdrInfo, Instant)>,
}

impl MonitorHdrCache {
    /// Returns cached or freshly queried [`MonitorHdrInfo`] for `parent_hwnd` (`0` = SDR default).
    pub fn get_for_window(&mut self, parent_hwnd: isize) -> MonitorHdrInfo {
        if parent_hwnd == 0 {
            return MonitorHdrInfo::default();
        }
        let now = Instant::now();
        let current_mon = ffi::monitor_handle_for_window(parent_hwnd);
        if let Some((info, refreshed_at)) = self.cached
            && current_mon.is_some_and(|m| m == info.monitor_key)
            && now.saturating_duration_since(refreshed_at) < CACHE_TTL
        {
            return info;
        }
        let fresh = ffi::query_monitor_hdr_info(parent_hwnd).map_or_else(
            || MonitorHdrInfo {
                monitor_key: current_mon.unwrap_or(0),
                ..MonitorHdrInfo::default()
            },
            |raw| MonitorHdrInfo {
                monitor_key: raw.monitor_key,
                is_hdr_enabled: raw.is_hdr_enabled,
                sdr_white_nits: raw.sdr_white_nits,
                max_luminance_nits: raw.max_luminance_nits,
                min_luminance_nits: raw.min_luminance_nits,
                max_full_frame_nits: raw.max_full_frame_nits,
                bits_per_color: raw.bits_per_color,
            },
        );
        self.cached = Some((fresh, now));
        fresh
    }

    pub fn invalidate(&mut self) {
        self.cached = None;
    }
}

/// Resolves both:
/// - `egui_canvas_mode`: how the always-warm SDR `egui` canvas underneath (`Rgba8Unorm`) is converted.
/// - `use_scrgb_overlay`: whether the Windows HDR `Rgba16Float` child `HWND` should be active when unobstructed.
#[must_use]
pub const fn resolve_hdr_output_mode(
    mode: HdrDisplayMode,
    content_is_hdr: bool,
    monitor_hdr_enabled: bool,
) -> (HdrOutputMode, bool) {
    match mode {
        HdrDisplayMode::ToneMapSdr => {
            let canvas = if content_is_hdr {
                HdrOutputMode::ToneMapSdr
            } else {
                HdrOutputMode::EncodedPassthrough
            };
            (canvas, false)
        }
        HdrDisplayMode::Auto => {
            if content_is_hdr && monitor_hdr_enabled {
                (HdrOutputMode::ToneMapSdr, true)
            } else if content_is_hdr {
                (HdrOutputMode::ToneMapSdr, false)
            } else {
                (HdrOutputMode::EncodedPassthrough, false)
            }
        }
        HdrDisplayMode::HdrPassthrough => {
            let canvas = if content_is_hdr {
                HdrOutputMode::ToneMapSdr
            } else {
                HdrOutputMode::EncodedPassthrough
            };
            (canvas, monitor_hdr_enabled)
        }
    }
}

/// Computes the worker/preview [`HdrOutputMode`] for the main `egui` SDR canvas.
/// (HDR content always gets `ToneMapSdr` on the SDR `egui` canvas unless user disabled tone-mapping;
/// HDR child `HWND` renders true `scRGB` directly from the raw YUV frame when visible).
#[must_use]
pub const fn resolve_egui_canvas_hdr_mode(
    mode: HdrDisplayMode,
    content_is_hdr: bool,
) -> HdrOutputMode {
    match mode {
        HdrDisplayMode::Auto | HdrDisplayMode::ToneMapSdr | HdrDisplayMode::HdrPassthrough => {
            if content_is_hdr {
                HdrOutputMode::ToneMapSdr
            } else {
                HdrOutputMode::EncodedPassthrough
            }
        }
    }
}

/// Computes [`HdrOutputMode::ScRgbHdr`] using clamped monitor luminance calibration.
#[must_use]
pub fn scrgb_output_mode(monitor: MonitorHdrInfo) -> HdrOutputMode {
    HdrOutputMode::ScRgbHdr {
        sdr_white_nits: monitor.clamped_sdr_white_nits(),
        max_luminance_nits: monitor.clamped_max_luminance_nits(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_hdr_matrix_all_modes() {
        // Auto adapts to monitor HDR + content HDR.
        assert_eq!(
            resolve_hdr_output_mode(HdrDisplayMode::Auto, true, true),
            (HdrOutputMode::ToneMapSdr, true)
        );
        assert_eq!(
            resolve_hdr_output_mode(HdrDisplayMode::Auto, true, false),
            (HdrOutputMode::ToneMapSdr, false)
        );
        assert_eq!(
            resolve_hdr_output_mode(HdrDisplayMode::Auto, false, true),
            (HdrOutputMode::EncodedPassthrough, false)
        );
        assert_eq!(
            resolve_hdr_output_mode(HdrDisplayMode::Auto, false, false),
            (HdrOutputMode::EncodedPassthrough, false)
        );

        // HdrPassthrough enables overlay on HDR monitors, safely stays SDR on SDR monitors.
        assert_eq!(
            resolve_hdr_output_mode(HdrDisplayMode::HdrPassthrough, false, true),
            (HdrOutputMode::EncodedPassthrough, true)
        );
        assert_eq!(
            resolve_hdr_output_mode(HdrDisplayMode::HdrPassthrough, true, false),
            (HdrOutputMode::ToneMapSdr, false)
        );

        // ToneMapSdr never enables child HDR overlay even on an HDR monitor.
        assert_eq!(
            resolve_hdr_output_mode(HdrDisplayMode::ToneMapSdr, true, true),
            (HdrOutputMode::ToneMapSdr, false)
        );
        assert_eq!(
            resolve_hdr_output_mode(HdrDisplayMode::ToneMapSdr, false, true),
            (HdrOutputMode::EncodedPassthrough, false)
        );
    }

    #[test]
    fn monitor_info_clamps_invalid_luminance_readings() {
        let bogus = MonitorHdrInfo {
            sdr_white_nits: f32::NAN,
            max_luminance_nits: 0.0,
            ..Default::default()
        };
        assert_eq!(bogus.clamped_sdr_white_nits(), 203.0);
        assert_eq!(bogus.clamped_max_luminance_nits(), 1000.0);

        let calibrated = MonitorHdrInfo {
            sdr_white_nits: 240.0,
            max_luminance_nits: 1400.0,
            ..Default::default()
        };
        assert_eq!(calibrated.clamped_sdr_white_nits(), 240.0);
        assert_eq!(calibrated.clamped_max_luminance_nits(), 1400.0);
    }
}
